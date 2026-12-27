//! Feishu (Lark) channel adapter
//!
//! Receives messages via HTTP webhook callbacks and sends replies via the
//! Feishu REST API. Each callback must carry the app's verification token,
//! and with event encryption on, it is also signed and encrypted with the
//! encrypt key

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::extract::State;
use axum::routing::post;
use serde::{Deserialize, Serialize};
use tokio::sync::{RwLock, mpsc};

use super::{Attachment, Channel, IncomingMessage, OutgoingMessage, mime_from_name};
use crate::attachments::download::{self, Budget};
use crate::{Error, Result};

/// Feishu bot connection configuration
#[derive(Clone)]
pub struct FeishuConfig {
    /// Feishu app ID
    pub app_id: String,
    /// Feishu app secret
    pub app_secret: String,
    /// Verification token for webhook validation
    pub verification_token: String,
    /// Encrypt key, when event encryption is on
    pub encrypt_key: Option<String>,
    /// Port for the inbound webhook HTTP server
    pub webhook_port: u16,
    /// Where the inbound webhook server listens: the API's host
    pub listen: crate::api::exposure::Listen,
}

crate::config::redact::redacted_debug!(FeishuConfig {
    app_id,
    webhook_port,
    listen,
} secret {
    app_secret,
    verification_token,
    encrypt_key,
});

/// Feishu's API
const API_BASE: &str = "https://open.feishu.cn/open-apis";

/// How an attachment names the Feishu message and key holding its file
const RESOURCE_SCHEME: &str = "feishu://resource/";

/// How long before a token ends it is replaced
const TOKEN_MARGIN: Duration = Duration::from_secs(300);

/// A tenant access token and when to replace it
struct Token {
    value: String,
    replace_at: Instant,
}

/// Feishu channel adapter
pub struct FeishuChannel {
    config: FeishuConfig,
    client: reqwest::Client,
    access_token: Arc<RwLock<Option<Token>>>,
    message_tx: Option<mpsc::Sender<IncomingMessage>>,
    connected: Arc<AtomicBool>,
    api_base: String,
}

impl FeishuChannel {
    /// Create a new Feishu channel adapter
    #[must_use]
    pub fn new(config: FeishuConfig) -> Self {
        Self {
            config,
            client: reqwest::Client::new(),
            access_token: Arc::new(RwLock::new(None)),
            message_tx: None,
            connected: Arc::new(AtomicBool::new(false)),
            api_base: API_BASE.to_string(),
        }
    }

    /// Create with a message receiver
    ///
    /// Returns the channel and a receiver for incoming messages
    #[must_use]
    pub fn with_receiver(config: FeishuConfig) -> (Self, mpsc::Receiver<IncomingMessage>) {
        let (tx, rx) = mpsc::channel(100);
        let channel = Self {
            config,
            client: reqwest::Client::new(),
            access_token: Arc::new(RwLock::new(None)),
            message_tx: Some(tx),
            connected: Arc::new(AtomicBool::new(false)),
            api_base: API_BASE.to_string(),
        };
        (channel, rx)
    }
}

/// Tenant access token request body
#[derive(Serialize)]
struct TenantTokenRequest {
    app_id: String,
    app_secret: String,
}

/// Tenant access token response
#[derive(Deserialize)]
struct TenantTokenResponse {
    code: i32,
    tenant_access_token: Option<String>,
    /// Seconds the token lasts
    #[serde(default)]
    expire: u64,
}

/// Feishu webhook event envelope
#[derive(Debug, Deserialize)]
struct FeishuWebhookPayload {
    /// URL verification challenge (present during setup)
    challenge: Option<String>,
    /// Event header
    header: Option<FeishuEventHeader>,
    /// Event body
    event: Option<serde_json::Value>,
}

/// Event header with type info
#[derive(Debug, Deserialize)]
struct FeishuEventHeader {
    event_type: String,
}

/// Feishu message content (nested JSON)
#[derive(Debug, Deserialize)]
pub struct FeishuTextContent {
    /// Message text
    pub text: String,
}

/// Parse Feishu's nested JSON message content string
///
/// Feishu sends message content as a JSON-encoded string inside the event payload
#[must_use]
pub fn parse_feishu_text_content(content_json: &str) -> Option<String> {
    serde_json::from_str::<FeishuTextContent>(content_json)
        .ok()
        .map(|c| c.text)
}

/// The file a message of `message_type` holds, if it is one
fn attachment_from(message_id: &str, message_type: &str, content_json: &str) -> Option<Attachment> {
    let content: serde_json::Value = serde_json::from_str(content_json).ok()?;
    let text = |name: &str| content.get(name).and_then(serde_json::Value::as_str);
    let filename = text("file_name").map(String::from);
    let (key, resource, mime_type) = match message_type {
        "image" => (text("image_key")?, "image", "image/jpeg"),
        "file" => (
            text("file_key")?,
            "file",
            filename
                .as_deref()
                .map_or("application/octet-stream", mime_from_name),
        ),
        "audio" => (text("file_key")?, "file", "audio/ogg"),
        "media" => (text("file_key")?, "file", "video/mp4"),
        _ => return None,
    };
    Some(Attachment::from_url(
        format!(
            "{RESOURCE_SCHEME}{}/{}/{resource}",
            urlencoding::encode(message_id),
            urlencoding::encode(key)
        ),
        mime_type.to_string(),
        filename,
    ))
}

/// Shared state for the webhook axum server
#[derive(Clone)]
struct WebhookState {
    tx: mpsc::Sender<IncomingMessage>,
    verification_token: String,
    encrypt_key: Option<String>,
}

/// An encrypted callback body
#[derive(Deserialize)]
struct EncryptedPayload {
    encrypt: String,
}

/// A callback that is not signed, not carrying the verification token, or
/// not readable. Every such failure answers the same way, so a caller
/// cannot tell a bad decryption from a bad token
#[derive(Debug, PartialEq, Eq)]
struct Refused;

/// Feishu's signature over a callback: hex SHA-256 of the timestamp, nonce
/// and encrypt key followed by the raw body
#[must_use]
pub fn feishu_signature(timestamp: &str, nonce: &str, encrypt_key: &str, body: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(timestamp.as_bytes());
    hasher.update(nonce.as_bytes());
    hasher.update(encrypt_key.as_bytes());
    hasher.update(body);
    hex::encode(hasher.finalize())
}

/// Decrypt an `encrypt` field: base64 of a 16-byte IV followed by
/// AES-256-CBC ciphertext, keyed with the SHA-256 of the encrypt key
fn decrypt(encrypt_key: &str, encrypted: &str) -> Option<Vec<u8>> {
    use aws_lc_rs::cipher::{
        AES_256, DecryptionContext, PaddedBlockDecryptingKey, UnboundCipherKey,
    };
    use base64::Engine;
    use sha2::{Digest, Sha256};

    let data = base64::engine::general_purpose::STANDARD
        .decode(encrypted.trim())
        .ok()?;
    if data.len() <= 16 {
        return None;
    }
    let (iv, ciphertext) = data.split_at(16);
    let iv: [u8; 16] = iv.try_into().ok()?;
    let key = UnboundCipherKey::new(&AES_256, &Sha256::digest(encrypt_key.as_bytes())).ok()?;
    let key = PaddedBlockDecryptingKey::cbc_pkcs7(key).ok()?;
    let mut buffer = ciphertext.to_vec();
    let plaintext = key
        .decrypt(&mut buffer, DecryptionContext::Iv128(iv.into()))
        .ok()?;
    Some(plaintext.to_vec())
}

/// The verification token a callback carries: in the header of a v2 event,
/// at the top of a v1 event or a URL verification
fn callback_token(payload: &serde_json::Value) -> Option<&str> {
    payload
        .pointer("/header/token")
        .or_else(|| payload.get("token"))
        .and_then(serde_json::Value::as_str)
}

/// Check a callback and return its plain payload
///
/// The verification token is always checked. With an encrypt key, a
/// callback that carries Feishu's signature headers must have a good
/// signature over the raw body before it is decrypted, so tampered
/// ciphertext never reaches the decryption. Only the URL verification, which
/// Feishu sends unsigned, may come without them
fn open_callback(
    state: &WebhookState,
    headers: &axum::http::HeaderMap,
    body: &[u8],
) -> std::result::Result<serde_json::Value, Refused> {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let payload: serde_json::Value = match &state.encrypt_key {
        Some(key) => {
            let signature = (
                header("x-lark-request-timestamp"),
                header("x-lark-request-nonce"),
                header("x-lark-signature"),
            );
            let signed = match signature {
                (Some(timestamp), Some(nonce), Some(signature)) => {
                    if !crate::security::secret_matches(
                        signature,
                        &feishu_signature(timestamp, nonce, key, body),
                    ) {
                        return Err(Refused);
                    }
                    true
                }
                (None, None, None) => false,
                _ => return Err(Refused),
            };
            let envelope: EncryptedPayload = serde_json::from_slice(body).map_err(|_| Refused)?;
            let plain = decrypt(key, &envelope.encrypt).ok_or(Refused)?;
            let payload: serde_json::Value = serde_json::from_slice(&plain).map_err(|_| Refused)?;
            let verifying_url =
                payload.get("type").and_then(serde_json::Value::as_str) == Some("url_verification");
            if !signed && !verifying_url {
                return Err(Refused);
            }
            payload
        }
        None => serde_json::from_slice(body).map_err(|_| Refused)?,
    };
    let token = callback_token(&payload)
        .is_some_and(|token| crate::security::secret_matches(token, &state.verification_token));
    if token { Ok(payload) } else { Err(Refused) }
}

/// Build the challenge response JSON for URL verification
#[must_use]
pub fn build_challenge_response(challenge: &str) -> serde_json::Value {
    serde_json::json!({ "challenge": challenge })
}

/// Handle incoming Feishu webhook POST, refusing any not from Feishu
async fn handle_webhook(
    State(state): State<WebhookState>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    let Ok(payload) = open_callback(&state, &headers, &body) else {
        tracing::warn!("Feishu callback refused: unsigned, unreadable, or without the token");
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Ok(payload) = serde_json::from_value::<FeishuWebhookPayload>(payload) else {
        return StatusCode::BAD_REQUEST.into_response();
    };

    // URL verification challenge
    if let Some(challenge) = &payload.challenge {
        let resp = build_challenge_response(challenge);
        return axum::Json(resp).into_response();
    }

    // Only process message events
    let Some(header) = &payload.header else {
        return StatusCode::OK.into_response();
    };

    if header.event_type != "im.message.receive_v1" {
        return StatusCode::OK.into_response();
    }

    let Some(event) = &payload.event else {
        return StatusCode::OK.into_response();
    };

    // Extract sender open_id
    let sender_id = event
        .pointer("/sender/sender_id/open_id")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();

    // Extract message fields
    let message = event.get("message");
    let content_str = message
        .and_then(|m| m.get("content"))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let message_type = message
        .and_then(|m| m.get("message_type"))
        .and_then(|v| v.as_str())
        .unwrap_or("text");

    let text = parse_feishu_text_content(content_str).unwrap_or_default();

    let chat_id = message
        .and_then(|m| m.get("chat_id"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let message_id = message
        .and_then(|m| m.get("message_id"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let attachment = attachment_from(&message_id, message_type, content_str);

    let incoming = IncomingMessage {
        id: message_id,
        channel_id: chat_id,
        sender_id: sender_id.clone(),
        sender_name: sender_id,
        content: text,
        is_dm: false,
        reply_to: None,
        attachments: attachment.into_iter().collect(),
        thread_id: None,
        callback_data: None,
    };

    if let Err(e) = state.tx.send(incoming).await {
        tracing::warn!(error = %e, "failed to forward Feishu message");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    StatusCode::OK.into_response()
}

impl FeishuChannel {
    /// A tenant access token, replaced shortly before it ends
    async fn token(&self) -> Result<String> {
        if let Some(token) = self.access_token.read().await.as_ref()
            && Instant::now() < token.replace_at
        {
            return Ok(token.value.clone());
        }

        let resp = self
            .client
            .post(format!(
                "{}/auth/v3/tenant_access_token/internal/",
                self.api_base
            ))
            .json(&TenantTokenRequest {
                app_id: self.config.app_id.clone(),
                app_secret: self.config.app_secret.clone(),
            })
            .send()
            .await
            .map_err(|e| Error::Channel(format!("Feishu token request failed: {e}")))?;

        let token_resp: TenantTokenResponse = resp
            .json()
            .await
            .map_err(|e| Error::Channel(format!("Feishu token response parse failed: {e}")))?;

        if token_resp.code != 0 {
            return Err(Error::Channel(format!(
                "Feishu token request returned code {}",
                token_resp.code
            )));
        }

        let value = token_resp
            .tenant_access_token
            .ok_or_else(|| Error::Channel("Feishu token response missing token".to_string()))?;
        let lasts = Duration::from_secs(token_resp.expire).saturating_sub(TOKEN_MARGIN);
        *self.access_token.write().await = Some(Token {
            value: value.clone(),
            replace_at: Instant::now() + lasts,
        });
        Ok(value)
    }
}

#[async_trait]
impl Channel for FeishuChannel {
    fn name(&self) -> &'static str {
        "feishu"
    }

    fn capabilities(&self) -> &'static [super::ChannelCapability] {
        &[]
    }

    async fn fetch_attachment(
        &self,
        attachment: &Attachment,
        cap: usize,
        budget: &Budget,
    ) -> Option<Result<Vec<u8>>> {
        // The ID and key are already URL-encoded
        let mut parts = attachment
            .url
            .as_deref()?
            .strip_prefix(RESOURCE_SCHEME)?
            .splitn(3, '/');
        let (message_id, key, resource) = (parts.next()?, parts.next()?, parts.next()?);
        let token = match self.token().await {
            Ok(token) => token,
            Err(e) => return Some(Err(e)),
        };
        let request = download::client()
            .get(format!(
                "{}/im/v1/messages/{message_id}/resources/{key}?type={resource}",
                self.api_base
            ))
            .bearer_auth(token);
        Some(download::fetch_capped(request, cap, budget).await)
    }

    async fn connect(&mut self) -> Result<()> {
        self.token().await?;

        // Start webhook server for inbound messages
        if let Some(tx) = &self.message_tx {
            let state = WebhookState {
                tx: tx.clone(),
                verification_token: self.config.verification_token.clone(),
                encrypt_key: self.config.encrypt_key.clone(),
            };
            let app = axum::Router::new()
                .route("/feishu/event", post(handle_webhook))
                .with_state(state);

            let port = self.config.webhook_port;
            let listen = self.config.listen.clone();
            let connected = Arc::clone(&self.connected);
            tokio::spawn(async move {
                let listener = match listen.bind("Feishu", port).await {
                    Ok(l) => l,
                    Err(e) => {
                        tracing::error!(error = %e, port, "failed to bind Feishu webhook server");
                        return;
                    }
                };

                tracing::info!(host = %listen.host, port, "Feishu webhook server listening");

                if let Err(e) = axum::serve(listener, app).await
                    && connected.load(Ordering::Relaxed)
                {
                    tracing::error!(error = %e, "Feishu webhook server error");
                }
            });
        }

        self.connected.store(true, Ordering::Relaxed);
        tracing::info!(
            webhook_port = self.config.webhook_port,
            "Feishu channel connected"
        );
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<()> {
        self.connected.store(false, Ordering::Relaxed);
        *self.access_token.write().await = None;
        tracing::info!("Feishu channel disconnected");
        Ok(())
    }

    async fn send(&self, message: OutgoingMessage) -> Result<()> {
        if !self.is_connected() {
            return Err(Error::Channel("Feishu not connected".to_string()));
        }
        let token = self.token().await?;

        let content = serde_json::json!({ "text": message.content }).to_string();

        let resp = self
            .client
            .post(format!(
                "{}/im/v1/messages?receive_id_type=chat_id",
                self.api_base
            ))
            .bearer_auth(&token)
            .json(&serde_json::json!({
                "receive_id": message.channel_id,
                "msg_type": "text",
                "content": content,
            }))
            .send()
            .await
            .map_err(|e| Error::Channel(format!("Feishu message send failed: {e}")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(Error::Channel(format!(
                "Feishu message send returned {status}: {body}"
            )));
        }

        tracing::debug!(chat_id = %message.channel_id, "Feishu message sent");
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> FeishuConfig {
        FeishuConfig {
            app_id: "cli_test123".to_string(),
            app_secret: "secret_test".to_string(),
            verification_token: "verify_test".to_string(),
            encrypt_key: None,
            webhook_port: 8091,
            listen: crate::api::exposure::Listen::default(),
        }
    }

    #[test]
    fn feishu_channel_name() {
        let channel = FeishuChannel::new(test_config());
        assert_eq!(channel.name(), "feishu");
        assert!(!channel.is_connected());
    }

    #[test]
    fn parse_feishu_text_content_valid() {
        let content = r#"{"text":"Hello from Feishu"}"#;
        let result = parse_feishu_text_content(content);
        assert_eq!(result, Some("Hello from Feishu".to_string()));
    }

    #[test]
    fn parse_feishu_text_content_invalid() {
        let result = parse_feishu_text_content("not json");
        assert_eq!(result, None);
    }

    #[test]
    fn parse_feishu_text_content_missing_field() {
        let result = parse_feishu_text_content(r#"{"other":"value"}"#);
        assert_eq!(result, None);
    }

    #[test]
    fn feishu_challenge_response() {
        let resp = build_challenge_response("test_challenge_abc");
        assert_eq!(resp["challenge"], "test_challenge_abc");
    }

    fn state(encrypt_key: Option<&str>) -> (WebhookState, mpsc::Receiver<IncomingMessage>) {
        let (tx, rx) = mpsc::channel(1);
        let state = WebhookState {
            tx,
            verification_token: "verify_test".to_string(),
            encrypt_key: encrypt_key.map(str::to_string),
        };
        (state, rx)
    }

    fn message_event(token: &str) -> serde_json::Value {
        serde_json::json!({
            "schema": "2.0",
            "header": { "event_type": "im.message.receive_v1", "token": token },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_1" } },
                "message": { "chat_id": "oc_1", "message_id": "om_1", "content": "{\"text\":\"hi\"}" },
            },
        })
    }

    /// `plain` encrypted the way Feishu does, under `key`
    fn encrypt(key: &str, plain: &[u8]) -> String {
        use aws_lc_rs::cipher::{
            AES_256, EncryptionContext, PaddedBlockEncryptingKey, UnboundCipherKey,
        };
        use base64::Engine;
        use sha2::{Digest, Sha256};
        let iv = [7u8; 16];
        let key = UnboundCipherKey::new(&AES_256, &Sha256::digest(key.as_bytes())).unwrap();
        let key = PaddedBlockEncryptingKey::cbc_pkcs7(key).unwrap();
        let mut buffer = plain.to_vec();
        key.less_safe_encrypt(&mut buffer, EncryptionContext::Iv128(iv.into()))
            .unwrap();
        let mut data = iv.to_vec();
        data.extend_from_slice(&buffer);
        base64::engine::general_purpose::STANDARD.encode(data)
    }

    fn signed_headers(key: &str, body: &[u8]) -> axum::http::HeaderMap {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("x-lark-request-timestamp", "1700000000".parse().unwrap());
        headers.insert("x-lark-request-nonce", "nonce".parse().unwrap());
        headers.insert(
            "x-lark-signature",
            feishu_signature("1700000000", "nonce", key, body)
                .parse()
                .unwrap(),
        );
        headers
    }

    #[test]
    fn a_plain_callback_needs_the_verification_token() {
        let (state, _rx) = state(None);
        let headers = axum::http::HeaderMap::new();
        let good = message_event("verify_test").to_string();
        assert!(open_callback(&state, &headers, good.as_bytes()).is_ok());
        let wrong = message_event("guess").to_string();
        assert_eq!(
            open_callback(&state, &headers, wrong.as_bytes()).unwrap_err(),
            Refused
        );
        let none = serde_json::json!({ "header": { "event_type": "im.message.receive_v1" } });
        assert_eq!(
            open_callback(&state, &headers, none.to_string().as_bytes()).unwrap_err(),
            Refused
        );
        let challenge = serde_json::json!({ "type": "url_verification", "challenge": "c", "token": "verify_test" });
        assert!(open_callback(&state, &headers, challenge.to_string().as_bytes()).is_ok());
    }

    #[test]
    fn an_encrypted_callback_needs_its_signature_and_token() {
        let key = "encrypt-key";
        let (state, _rx) = state(Some(key));
        let body = serde_json::json!({
            "encrypt": encrypt(key, message_event("verify_test").to_string().as_bytes()),
        })
        .to_string();
        let opened = open_callback(
            &state,
            &signed_headers(key, body.as_bytes()),
            body.as_bytes(),
        );
        assert_eq!(opened.unwrap()["header"]["token"], "verify_test");

        // No signature, a signature with another key, or a plain body
        let unsigned = axum::http::HeaderMap::new();
        assert!(open_callback(&state, &unsigned, body.as_bytes()).is_err());
        let forged = signed_headers("other-key", body.as_bytes());
        assert!(open_callback(&state, &forged, body.as_bytes()).is_err());
        let plain = message_event("verify_test").to_string();
        assert!(
            open_callback(
                &state,
                &signed_headers(key, plain.as_bytes()),
                plain.as_bytes()
            )
            .is_err()
        );

        // Encrypted with another key
        let other = serde_json::json!({
            "encrypt": encrypt("other-key", message_event("verify_test").to_string().as_bytes()),
        })
        .to_string();
        assert!(
            open_callback(
                &state,
                &signed_headers(key, other.as_bytes()),
                other.as_bytes()
            )
            .is_err()
        );

        // The URL verification is unsigned, but still needs the token
        let challenge = |token: &str| {
            serde_json::json!({
                "encrypt": encrypt(key, serde_json::json!({
                    "type": "url_verification", "challenge": "c", "token": token,
                }).to_string().as_bytes()),
            })
            .to_string()
        };
        assert!(open_callback(&state, &unsigned, challenge("verify_test").as_bytes()).is_ok());
        assert!(open_callback(&state, &unsigned, challenge("guess").as_bytes()).is_err());

        // Only some of the signature headers
        let mut partial = signed_headers(key, body.as_bytes());
        partial.remove("x-lark-signature");
        assert!(open_callback(&state, &partial, body.as_bytes()).is_err());
    }

    #[test]
    fn tampered_ciphertext_is_refused_like_any_other_failure() {
        let key = "encrypt-key";
        let (state, _rx) = state(Some(key));
        let body = serde_json::json!({
            "encrypt": encrypt(key, message_event("verify_test").to_string().as_bytes()),
        })
        .to_string();
        let headers = signed_headers(key, body.as_bytes());

        // A flipped byte breaks the signature before anything is decrypted
        let mut tampered = body.into_bytes();
        let at = tampered.len() - 4;
        tampered[at] ^= 1;
        assert_eq!(
            open_callback(&state, &headers, &tampered).unwrap_err(),
            Refused
        );

        // Signed but unreadable bodies are refused the same way
        for unreadable in [
            "not json".to_owned(),
            serde_json::json!({ "encrypt": "%%%" }).to_string(),
            serde_json::json!({ "encrypt": encrypt(key, b"not json") }).to_string(),
        ] {
            assert_eq!(
                open_callback(
                    &state,
                    &signed_headers(key, unreadable.as_bytes()),
                    unreadable.as_bytes()
                )
                .unwrap_err(),
                Refused
            );
        }
    }

    #[tokio::test]
    async fn the_webhook_forwards_only_verified_messages() {
        use tower::ServiceExt;
        let post_event = |token: &str| {
            let (state, rx) = state(None);
            let app = axum::Router::new()
                .route("/feishu/event", post(handle_webhook))
                .with_state(state);
            let body = message_event(token).to_string();
            async move {
                let status = app
                    .oneshot(
                        axum::http::Request::builder()
                            .method("POST")
                            .uri("/feishu/event")
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(body))
                            .unwrap(),
                    )
                    .await
                    .unwrap()
                    .status();
                (status, rx)
            }
        };
        let (status, mut rx) = post_event("verify_test").await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(rx.try_recv().unwrap().content, "hi");
        let (status, mut rx) = post_event("guess").await;
        assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED);
        assert!(rx.try_recv().is_err());

        // An unreadable body gets the same answer as a wrong token
        let (state, _rx) = state(None);
        let app = axum::Router::new()
            .route("/feishu/event", post(handle_webhook))
            .with_state(state);
        let status = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/feishu/event")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from("not json"))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status();
        assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn files_are_named_by_message_and_key() {
        let file = attachment_from(
            "om_1",
            "file",
            r#"{"file_key":"file_1","file_name":"notes.md"}"#,
        )
        .unwrap();
        assert_eq!(
            file.url.as_deref(),
            Some("feishu://resource/om_1/file_1/file")
        );
        assert_eq!(file.mime_type, "text/markdown");

        let image = attachment_from("om_1", "image", r#"{"image_key":"img/../1"}"#).unwrap();
        assert_eq!(
            image.url.as_deref(),
            Some("feishu://resource/om_1/img%2F..%2F1/image")
        );
        assert!(attachment_from("om_1", "text", r#"{"text":"hi"}"#).is_none());
    }

    /// A stand-in API whose tokens last `expire` seconds, counting them
    async fn api(expire: u64) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let issued = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&issued);
        let app = axum::Router::new()
            .route(
                "/auth/v3/tenant_access_token/internal/",
                post(move || async move {
                    let n = count.fetch_add(1, Ordering::SeqCst) + 1;
                    axum::Json(serde_json::json!({
                        "code": 0, "tenant_access_token": format!("t{n}"), "expire": expire
                    }))
                }),
            )
            .route(
                "/im/v1/messages/om_1/resources/file_1",
                axum::routing::get(
                    |axum::extract::RawQuery(query): axum::extract::RawQuery,
                     headers: axum::http::HeaderMap| async move {
                        let login = headers["authorization"].to_str().unwrap().to_string();
                        format!("{login} {}", query.unwrap_or_default())
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, issued)
    }

    #[tokio::test]
    async fn files_are_fetched_with_a_token_replaced_before_it_ends() {
        let file = Attachment::from_url(
            "feishu://resource/om_1/file_1/file".to_string(),
            "application/pdf".to_string(),
            None,
        );
        // Lasting two hours, one token serves both; a spent one is replaced
        for (expire, tokens, last) in [
            (7200, 1, "Bearer t1 type=file"),
            (60, 2, "Bearer t2 type=file"),
        ] {
            let (base, issued) = api(expire).await;
            let mut channel = FeishuChannel::new(test_config());
            channel.api_base = base;
            let budget = Budget::new(1000);
            let _ = channel.fetch_attachment(&file, 100, &budget).await;
            let fetched = channel.fetch_attachment(&file, 100, &budget).await;
            assert_eq!(String::from_utf8(fetched.unwrap().unwrap()).unwrap(), last);
            assert_eq!(issued.load(Ordering::SeqCst), tokens);
        }
    }
}
