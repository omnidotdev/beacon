//! Twilio SMS channel adapter
//!
//! Sends SMS via the Twilio REST API and receives inbound SMS via an axum
//! webhook server. Each inbound request must carry Twilio's signature, made
//! with the account's auth token over the webhook URL and the form fields

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use axum::extract::State;
use axum::routing::post;
use tokio::sync::mpsc;

use super::{Attachment, Channel, IncomingMessage, OutgoingMessage};
use crate::attachments::download::{self, Budget};
use crate::error::without_url;
use crate::{Error, Result};

/// Twilio connection configuration
#[derive(Clone)]
pub struct TwilioConfig {
    /// Twilio Account SID
    pub account_sid: String,
    /// Twilio Auth Token
    pub auth_token: String,
    /// Phone number to send from (E.164 format, e.g. "+1234567890")
    pub phone_number: String,
    /// Port for the inbound webhook HTTP server
    pub webhook_port: u16,
    /// Where the inbound webhook server listens: the API's host
    pub listen: crate::api::exposure::Listen,
    /// The inbound webhook URL exactly as set in Twilio, which Twilio signs
    /// over; without it inbound SMS are refused
    pub webhook_url: Option<String>,
}

crate::config::redact::redacted_debug!(TwilioConfig {
    account_sid,
    phone_number,
    webhook_port,
    listen,
    webhook_url,
} secret {
    auth_token,
});

/// Where Twilio serves the files of MMS messages
const MEDIA_BASE: &str = "https://api.twilio.com/";

/// Most files taken from one MMS, the most Twilio puts on one
const MAX_MEDIA: usize = 10;

/// Twilio SMS channel adapter
pub struct TwilioChannel {
    config: TwilioConfig,
    client: reqwest::Client,
    message_tx: Option<mpsc::Sender<IncomingMessage>>,
    connected: Arc<AtomicBool>,
}

impl TwilioChannel {
    /// Create a new Twilio channel adapter
    #[must_use]
    pub fn new(config: TwilioConfig) -> Self {
        Self {
            config,
            client: reqwest::Client::new(),
            message_tx: None,
            connected: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Create with a message receiver
    ///
    /// Returns the channel and a receiver for incoming messages
    #[must_use]
    pub fn with_receiver(config: TwilioConfig) -> (Self, mpsc::Receiver<IncomingMessage>) {
        let (tx, rx) = mpsc::channel(100);
        let channel = Self {
            config,
            client: reqwest::Client::new(),
            message_tx: Some(tx),
            connected: Arc::new(AtomicBool::new(false)),
        };
        (channel, rx)
    }
}

/// Shared state for the webhook axum server
#[derive(Clone)]
struct WebhookState {
    tx: mpsc::Sender<IncomingMessage>,
    auth_token: String,
    webhook_url: Option<String>,
}

/// The header Twilio signs requests in
const SIGNATURE_HEADER: &str = "x-twilio-signature";

/// Twilio's signature over a request: the base64 HMAC-SHA1, keyed with the
/// auth token, of the URL Twilio called followed by each form field's name
/// and value, sorted by name
#[must_use]
pub fn twilio_signature(auth_token: &str, url: &str, params: &[(String, String)]) -> String {
    use base64::Engine;
    use hmac::{Hmac, Mac};

    let mut sorted: Vec<&(String, String)> = params.iter().collect();
    sorted.sort();
    let Ok(mut mac) = Hmac::<sha1::Sha1>::new_from_slice(auth_token.as_bytes()) else {
        return String::new();
    };
    mac.update(url.as_bytes());
    for (name, value) in sorted {
        mac.update(name.as_bytes());
        mac.update(value.as_bytes());
    }
    base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes())
}

/// Whether a request with form fields `params` carries Twilio's signature
fn signed_by_twilio(
    state: &WebhookState,
    url: &str,
    headers: &axum::http::HeaderMap,
    params: &[(String, String)],
) -> bool {
    // A blank token is no key at all: anyone could sign with it
    if state.auth_token.trim().is_empty() {
        return false;
    }
    let expected = twilio_signature(&state.auth_token, url, params);
    !expected.is_empty()
        && headers
            .get(SIGNATURE_HEADER)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|provided| crate::security::secret_matches(provided, &expected))
}

/// The SMS in a webhook's form fields, `None` when one is missing
fn sms_from(params: &[(String, String)]) -> Option<TwilioIncomingSms> {
    let field = |name: &str| {
        params
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    Some(TwilioIncomingSms {
        from: field("From")?,
        to: field("To")?,
        // An MMS may carry only files
        body: field("Body").unwrap_or_default(),
        media: (0..MAX_MEDIA)
            .map_while(|i| {
                let url = field(&format!("MediaUrl{i}"))?;
                let mime_type = field(&format!("MediaContentType{i}"))
                    .unwrap_or_else(|| "application/octet-stream".to_string());
                Some((url, mime_type))
            })
            .collect(),
        message_sid: field("MessageSid")?,
    })
}

/// Form data Twilio sends to the webhook endpoint
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct TwilioIncomingSms {
    /// Sender phone number
    pub from: String,
    /// Recipient phone number
    pub to: String,
    /// Message body
    pub body: String,
    /// The URL and MIME type of each file on an MMS
    #[serde(skip)]
    pub media: Vec<(String, String)>,
    /// Twilio message SID
    pub message_sid: String,
}

impl TwilioIncomingSms {
    /// Convert to an `IncomingMessage`
    #[must_use]
    pub fn into_incoming_message(self) -> IncomingMessage {
        IncomingMessage {
            id: self.message_sid,
            channel_id: self.from.clone(),
            sender_id: self.from.clone(),
            sender_name: self.from,
            content: self.body,
            is_dm: true,
            reply_to: None,
            attachments: self
                .media
                .into_iter()
                .map(|(url, mime_type)| Attachment::from_url(url, mime_type, None))
                .collect(),
            thread_id: None,
            callback_data: None,
        }
    }
}

/// Build the form body for sending an SMS via the Twilio REST API
#[must_use]
pub fn build_sms_form_body(to: &str, from: &str, body: &str) -> Vec<(String, String)> {
    vec![
        ("To".to_string(), to.to_string()),
        ("From".to_string(), from.to_string()),
        ("Body".to_string(), body.to_string()),
    ]
}

/// Handle incoming SMS webhook POST, refusing any Twilio did not sign
async fn handle_webhook(
    State(state): State<WebhookState>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> axum::http::StatusCode {
    use axum::http::StatusCode;

    let Some(url) = state.webhook_url.as_deref() else {
        tracing::warn!("Twilio SMS refused: TWILIO_WEBHOOK_URL not set, so it cannot be verified");
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    let params: Vec<(String, String)> = url::form_urlencoded::parse(&body).into_owned().collect();
    if !signed_by_twilio(&state, url, &headers, &params) {
        tracing::warn!("Twilio SMS refused: missing or wrong signature");
        return StatusCode::FORBIDDEN;
    }
    let Some(sms) = sms_from(&params) else {
        return StatusCode::BAD_REQUEST;
    };
    let incoming = sms.into_incoming_message();

    if let Err(e) = state.tx.send(incoming).await {
        tracing::warn!(error = %e, "failed to forward Twilio SMS");
        return axum::http::StatusCode::INTERNAL_SERVER_ERROR;
    }

    // Return empty TwiML response
    axum::http::StatusCode::OK
}

#[async_trait]
impl Channel for TwilioChannel {
    fn name(&self) -> &'static str {
        "twilio"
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
        // Twilio redirects to its file store, which the login is not sent on to
        let url = attachment
            .url
            .as_deref()
            .filter(|url| url.starts_with(MEDIA_BASE))?;
        let request = download::client()
            .get(url)
            .basic_auth(&self.config.account_sid, Some(&self.config.auth_token));
        Some(download::fetch_capped(request, cap, budget).await)
    }

    async fn connect(&mut self) -> Result<()> {
        // Validate credentials by fetching account info
        let url = format!(
            "https://api.twilio.com/2010-04-01/Accounts/{}.json",
            self.config.account_sid
        );

        let resp = self
            .client
            .get(&url)
            .basic_auth(&self.config.account_sid, Some(&self.config.auth_token))
            .send()
            .await
            .map_err(|e| {
                Error::Channel(format!(
                    "Twilio credential validation failed: {}",
                    without_url(e)
                ))
            })?;

        if !resp.status().is_success() {
            return Err(Error::Channel(format!(
                "Twilio credential validation returned {}",
                resp.status()
            )));
        }

        // Start webhook server for inbound SMS
        if let Some(tx) = &self.message_tx {
            if self.config.webhook_url.is_none() {
                tracing::warn!("TWILIO_WEBHOOK_URL not set, inbound Twilio SMS refused");
            }
            let state = WebhookState {
                tx: tx.clone(),
                auth_token: self.config.auth_token.clone(),
                webhook_url: self.config.webhook_url.clone(),
            };
            let app = axum::Router::new()
                .route("/twilio/sms", post(handle_webhook))
                .with_state(state);

            let port = self.config.webhook_port;
            let listen = self.config.listen.clone();
            let connected = Arc::clone(&self.connected);
            tokio::spawn(async move {
                let listener = match listen.bind("Twilio", port).await {
                    Ok(l) => l,
                    Err(e) => {
                        tracing::error!(error = %e, port, "failed to bind Twilio webhook server");
                        return;
                    }
                };

                tracing::info!(host = %listen.host, port, "Twilio webhook server listening");

                if let Err(e) = axum::serve(listener, app).await
                    && connected.load(Ordering::Relaxed)
                {
                    tracing::error!(error = %e, "Twilio webhook server error");
                }
            });
        }

        self.connected.store(true, Ordering::Relaxed);
        tracing::info!(
            phone = %self.config.phone_number,
            webhook_port = self.config.webhook_port,
            "Twilio channel connected"
        );
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<()> {
        self.connected.store(false, Ordering::Relaxed);
        tracing::info!("Twilio channel disconnected");
        Ok(())
    }

    async fn send(&self, message: OutgoingMessage) -> Result<()> {
        let url = format!(
            "https://api.twilio.com/2010-04-01/Accounts/{}/Messages.json",
            self.config.account_sid
        );

        let form = build_sms_form_body(
            &message.channel_id,
            &self.config.phone_number,
            &message.content,
        );

        let resp = self
            .client
            .post(&url)
            .basic_auth(&self.config.account_sid, Some(&self.config.auth_token))
            .form(&form)
            .send()
            .await
            .map_err(|e| Error::Channel(format!("Twilio SMS send failed: {}", without_url(e))))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(Error::Channel(format!(
                "Twilio SMS send returned {status}: {body}"
            )));
        }

        tracing::debug!(to = %message.channel_id, "Twilio SMS sent");
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn twilio_channel_name() {
        let config = TwilioConfig {
            account_sid: "AC_test".to_string(),
            auth_token: "token_test".to_string(),
            phone_number: "+15551234567".to_string(),
            webhook_port: 8090,
            listen: crate::api::exposure::Listen::default(),
            webhook_url: None,
        };

        let channel = TwilioChannel::new(config);
        assert_eq!(channel.name(), "twilio");
        assert!(!channel.is_connected());
    }

    #[test]
    fn build_sms_form_body_correct() {
        let form = build_sms_form_body("+15559876543", "+15551234567", "Hello from Beacon");
        assert_eq!(form.len(), 3);
        assert_eq!(form[0], ("To".to_string(), "+15559876543".to_string()));
        assert_eq!(form[1], ("From".to_string(), "+15551234567".to_string()));
        assert_eq!(
            form[2],
            ("Body".to_string(), "Hello from Beacon".to_string())
        );
    }

    #[test]
    fn parse_twilio_incoming() {
        let sms = TwilioIncomingSms {
            from: "+15559876543".to_string(),
            to: "+15551234567".to_string(),
            body: "Hey there".to_string(),
            media: Vec::new(),
            message_sid: "SM_abc123".to_string(),
        };

        let msg = sms.into_incoming_message();
        assert_eq!(msg.id, "SM_abc123");
        assert_eq!(msg.channel_id, "+15559876543");
        assert_eq!(msg.sender_id, "+15559876543");
        assert_eq!(msg.sender_name, "+15559876543");
        assert_eq!(msg.content, "Hey there");
        assert!(msg.is_dm);
        assert!(msg.reply_to.is_none());
        assert!(msg.attachments.is_empty());
    }

    #[test]
    fn signs_like_twilio() {
        // Twilio's own documented example
        let params: Vec<(String, String)> = [
            ("CallSid", "CA1234567890ABCDE"),
            ("Caller", "+12349013030"),
            ("Digits", "1234"),
            ("From", "+12349013030"),
            ("To", "+18005551212"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        assert_eq!(
            twilio_signature(
                "12345",
                "https://mycompany.com/myapp.php?foo=1&bar=2",
                &params
            ),
            "0/KCTR6DLpKmkAf8muzZqo1nDgQ="
        );
    }

    const URL: &str = "https://sms.example.com/twilio/sms";
    const FORM: &str = "From=%2B15559876543&To=%2B15551234567&Body=hi&MessageSid=SM1";

    async fn deliver(
        webhook_url: Option<&str>,
        signature: Option<&str>,
    ) -> (axum::http::StatusCode, Option<IncomingMessage>) {
        deliver_with("token", webhook_url, signature).await
    }

    async fn deliver_with(
        auth_token: &str,
        webhook_url: Option<&str>,
        signature: Option<&str>,
    ) -> (axum::http::StatusCode, Option<IncomingMessage>) {
        use tower::ServiceExt;
        let (tx, mut rx) = mpsc::channel(1);
        let state = WebhookState {
            tx,
            auth_token: auth_token.to_string(),
            webhook_url: webhook_url.map(str::to_string),
        };
        let app = axum::Router::new()
            .route("/twilio/sms", post(handle_webhook))
            .with_state(state);
        let mut request = axum::http::Request::builder()
            .method("POST")
            .uri("/twilio/sms")
            .header("content-type", "application/x-www-form-urlencoded");
        if let Some(signature) = signature {
            request = request.header(SIGNATURE_HEADER, signature);
        }
        let status = app
            .oneshot(request.body(axum::body::Body::from(FORM)).unwrap())
            .await
            .unwrap()
            .status();
        (status, rx.try_recv().ok())
    }

    #[tokio::test]
    async fn takes_only_sms_twilio_signed() {
        let params: Vec<(String, String)> = url::form_urlencoded::parse(FORM.as_bytes())
            .into_owned()
            .collect();
        let good = twilio_signature("token", URL, &params);

        let (status, sms) = deliver(Some(URL), Some(&good)).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(sms.unwrap().content, "hi");

        for signature in [None, Some("bm90IGl0"), Some(good.as_str())] {
            let url = if signature == Some(good.as_str()) {
                // Signed for another URL
                "https://other.example.com/twilio/sms"
            } else {
                URL
            };
            let (status, sms) = deliver(Some(url), signature).await;
            assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
            assert!(sms.is_none());
        }

        // Without the URL Twilio signs over, nothing can be verified
        let (status, sms) = deliver(None, Some(&good)).await;
        assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert!(sms.is_none());
    }

    #[tokio::test]
    async fn a_blank_auth_token_verifies_nothing() {
        let params: Vec<(String, String)> = url::form_urlencoded::parse(FORM.as_bytes())
            .into_owned()
            .collect();
        for token in ["", "  "] {
            // Even a signature made with that same blank token
            let signature = twilio_signature(token, URL, &params);
            let (status, sms) = deliver_with(token, Some(URL), Some(&signature)).await;
            assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{token:?}");
            assert!(sms.is_none());
        }
    }

    #[test]
    fn an_mms_carries_its_files() {
        let params: Vec<(String, String)> = [
            ("From", "+15559876543"),
            ("To", "+15551234567"),
            ("MessageSid", "MM1"),
            ("NumMedia", "2"),
            ("MediaUrl0", "https://api.twilio.com/media/0"),
            ("MediaContentType0", "image/jpeg"),
            ("MediaUrl1", "https://api.twilio.com/media/1"),
            ("MediaContentType1", "application/pdf"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .to_vec();

        let msg = sms_from(&params).unwrap().into_incoming_message();
        assert_eq!(msg.content, "");
        let types: Vec<&str> = msg
            .attachments
            .iter()
            .map(|a| a.mime_type.as_str())
            .collect();
        assert_eq!(types, ["image/jpeg", "application/pdf"]);
    }

    #[tokio::test]
    async fn the_login_is_only_for_twilio() {
        let channel = TwilioChannel::new(TwilioConfig {
            account_sid: "AC_test".to_string(),
            auth_token: "token_test".to_string(),
            phone_number: "+15551234567".to_string(),
            webhook_port: 8090,
            listen: crate::api::exposure::Listen::default(),
            webhook_url: None,
        });
        for url in [
            "https://example.com/a",
            "http://api.twilio.com/a",
            "https://api.twilio.com.example.com/a",
        ] {
            let file = Attachment::from_url(url.to_string(), "image/png".to_string(), None);
            assert!(
                channel
                    .fetch_attachment(&file, 10, &Budget::new(10))
                    .await
                    .is_none(),
                "{url}"
            );
        }
    }
}
