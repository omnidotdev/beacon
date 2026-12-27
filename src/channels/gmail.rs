//! Gmail channel adapter
//!
//! Connects to Gmail via the Google API with `OAuth2` service account authentication.
//! Uses polling (not push) to check for new emails.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use google_gmail1::Gmail;
use google_gmail1::api::{Message, MessagePartHeader, ModifyMessageRequest};
use google_gmail1::hyper_rustls::HttpsConnector;
use google_gmail1::hyper_util::client::legacy::connect::HttpConnector;
use tokio::sync::mpsc;

use super::{Attachment, Channel, IncomingMessage, OutgoingMessage, mime_from_name};
use crate::attachments::download::{self, Budget};
use crate::{Error, Result};

/// Gmail connection configuration
#[derive(Debug, Clone)]
pub struct GmailConfig {
    /// Path to Google service account credentials JSON
    pub credentials_path: PathBuf,
    /// Seconds between polling for new messages
    pub poll_interval_secs: u64,
    /// Gmail labels to watch (e.g. `["INBOX"]`)
    pub labels: Vec<String>,
    /// User email address to act as
    pub user_email: String,
}

/// Gmail channel adapter
pub struct GmailChannel {
    config: GmailConfig,
    message_tx: Option<mpsc::Sender<IncomingMessage>>,
    connected: Arc<AtomicBool>,
}

impl GmailChannel {
    /// Create a new Gmail channel adapter
    #[must_use]
    pub fn new(config: GmailConfig) -> Self {
        Self {
            config,
            message_tx: None,
            connected: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Create with a message receiver
    ///
    /// Returns the channel and a receiver for incoming messages
    #[must_use]
    pub fn with_receiver(config: GmailConfig) -> (Self, mpsc::Receiver<IncomingMessage>) {
        let (tx, rx) = mpsc::channel(100);
        let channel = Self {
            config,
            message_tx: Some(tx),
            connected: Arc::new(AtomicBool::new(false)),
        };
        (channel, rx)
    }
}

impl GmailChannel {
    /// One attachment's bytes
    async fn attachment_data(&self, message_id: &str, id: &str) -> Result<Vec<u8>> {
        let hub = build_hub(&self.config.credentials_path, &self.config.user_email).await?;
        let (_, body) = hub
            .users()
            .messages_attachments_get("me", message_id, id)
            .doit()
            .await
            .map_err(|e| Error::Channel(format!("Gmail get attachment failed: {e}")))?;
        body.data
            .ok_or_else(|| Error::Attachment("Gmail sent no data".to_string()))
    }
}

/// Build an authenticated Gmail hub from a service account credentials file
async fn build_hub(
    credentials_path: &std::path::Path,
    user_email: &str,
) -> Result<Gmail<HttpsConnector<HttpConnector>>> {
    let secret = yup_oauth2::read_service_account_key(credentials_path)
        .await
        .map_err(|e| Error::Channel(format!("failed to read Gmail credentials: {e}")))?;

    let auth = yup_oauth2::ServiceAccountAuthenticator::builder(secret)
        .subject(user_email.to_string())
        .build()
        .await
        .map_err(|e| Error::Channel(format!("Gmail OAuth2 authentication failed: {e}")))?;

    let client = google_gmail1::hyper_rustls::HttpsConnectorBuilder::new()
        .with_native_roots()
        .map_err(|e| Error::Channel(format!("TLS setup failed: {e}")))?
        .https_or_http()
        .enable_http2()
        .build();

    let hub = Gmail::new(
        google_gmail1::hyper_util::client::legacy::Client::builder(
            google_gmail1::hyper_util::rt::TokioExecutor::new(),
        )
        .build(client),
        auth,
    );

    Ok(hub)
}

/// Extract a header value by name from a list of message part headers
#[must_use]
pub fn extract_header(headers: &[MessagePartHeader], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|h| {
            h.name
                .as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
        })
        .and_then(|h| h.value.clone())
}

/// Recursively extract the text/plain body from a MIME message payload
#[must_use]
pub fn extract_text_body(payload: &google_gmail1::api::MessagePart) -> String {
    // Check if this part itself is text/plain
    if payload
        .mime_type
        .as_deref()
        .is_some_and(|m| m.eq_ignore_ascii_case("text/plain"))
        && payload.filename.as_deref().unwrap_or_default().is_empty()
        && let Some(body) = &payload.body
        && let Some(data) = &body.data
    {
        // The Gmail library has already undone the base64
        return String::from_utf8_lossy(data).into_owned();
    }

    // Recurse into child parts
    if let Some(parts) = &payload.parts {
        for part in parts {
            let text = extract_text_body(part);
            if !text.is_empty() {
                return text;
            }
        }
    }

    String::new()
}

/// How an attachment names the Gmail message and attachment holding its file
const ATTACHMENT_SCHEME: &str = "gmail://attachment/";

/// Most files taken from one email, so a newsletter's images do not each
/// cost a model call
const MAX_FILES: usize = 10;

/// Largest inline image left out as decoration, such as a signature's logo,
/// in bytes
const DECORATION_BYTES: usize = 16 * 1024;

/// The files on an email, at most [`MAX_FILES`]
///
/// Small files come inside the message; bigger ones are named by an ID to
/// fetch them with
#[must_use]
pub fn extract_attachments(
    message_id: &str,
    payload: &google_gmail1::api::MessagePart,
) -> Vec<Attachment> {
    let mut found = Vec::new();
    collect_attachments(message_id, payload, &mut found);
    found
}

fn collect_attachments(
    message_id: &str,
    part: &google_gmail1::api::MessagePart,
    found: &mut Vec<Attachment>,
) {
    if found.len() >= MAX_FILES {
        return;
    }
    if let Some(attachment) = attachment_from(message_id, part) {
        found.push(attachment);
    }
    for child in part.parts.iter().flatten() {
        collect_attachments(message_id, child, found);
    }
}

/// The file a part holds, if it is one
fn attachment_from(message_id: &str, part: &google_gmail1::api::MessagePart) -> Option<Attachment> {
    let filename = part.filename.clone().filter(|name| !name.is_empty())?;
    let body = part.body.as_ref()?;
    let size = body
        .size
        .and_then(|size| usize::try_from(size).ok())
        .unwrap_or_default();
    let mime_type = part
        .mime_type
        .clone()
        .filter(|mime| !mime.is_empty() && !mime.eq_ignore_ascii_case("application/octet-stream"))
        .unwrap_or_else(|| mime_from_name(&filename).to_string());

    let inline = extract_header(
        part.headers.as_deref().unwrap_or_default(),
        "Content-Disposition",
    )
    .is_some_and(|value| value.trim_start().to_lowercase().starts_with("inline"));
    if inline && size <= DECORATION_BYTES && mime_type.starts_with("image/") {
        return None;
    }

    if let Some(id) = &body.attachment_id {
        return Some(Attachment::from_url(
            format!("{ATTACHMENT_SCHEME}{size}/{message_id}/{id}"),
            mime_type,
            Some(filename),
        ));
    }
    let data = body.data.clone().filter(|data| !data.is_empty())?;
    Some(Attachment::from_data(data, mime_type, Some(filename)))
}

/// Compose an RFC 2822 email message
fn compose_email(
    to: &str,
    from: &str,
    subject: &str,
    body: &str,
    in_reply_to: Option<&str>,
) -> String {
    use std::fmt::Write as _;

    let mut msg = String::new();
    let _ = write!(msg, "To: {to}\r\n");
    let _ = write!(msg, "From: {from}\r\n");
    let _ = write!(msg, "Subject: {subject}\r\n");
    msg.push_str("MIME-Version: 1.0\r\n");
    msg.push_str("Content-Type: text/plain; charset=utf-8\r\n");

    if let Some(ref_id) = in_reply_to {
        let _ = write!(msg, "In-Reply-To: {ref_id}\r\n");
        let _ = write!(msg, "References: {ref_id}\r\n");
    }

    msg.push_str("\r\n");
    msg.push_str(body);
    msg
}

#[async_trait]
impl Channel for GmailChannel {
    fn name(&self) -> &'static str {
        "gmail"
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
        let mut parts = attachment
            .url
            .as_deref()?
            .strip_prefix(ATTACHMENT_SCHEME)?
            .splitn(3, '/');
        let (size, message_id, id) = (parts.next()?, parts.next()?, parts.next()?);
        // Gmail said how big it is, so one too big is never fetched
        if size
            .parse::<usize>()
            .map_or(true, |size| size > cap.min(budget.remaining()))
        {
            return Some(Err(Error::Attachment(
                "larger than the attachment limits".to_string(),
            )));
        }
        Some(
            match tokio::time::timeout(
                download::DOWNLOAD_TIMEOUT,
                self.attachment_data(message_id, id),
            )
            .await
            {
                Ok(Ok(data)) => download::take_capped(&data, cap, budget),
                Ok(Err(e)) => Err(e),
                Err(_) => Err(Error::Attachment("Gmail download timed out".to_string())),
            },
        )
    }

    async fn connect(&mut self) -> Result<()> {
        let hub = build_hub(&self.config.credentials_path, &self.config.user_email).await?;

        self.connected.store(true, Ordering::Release);

        // Spawn polling loop for incoming messages
        if let Some(tx) = &self.message_tx {
            let tx = tx.clone();
            let connected = Arc::clone(&self.connected);
            let poll_interval = self.config.poll_interval_secs;
            let labels = self.config.labels.clone();

            tokio::spawn(async move {
                poll_loop(hub, tx, connected, poll_interval, &labels).await;
            });
        }

        tracing::info!(
            user = %self.config.user_email,
            poll_interval = self.config.poll_interval_secs,
            "Gmail channel connected"
        );
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<()> {
        self.connected.store(false, Ordering::Release);
        tracing::info!("Gmail channel disconnected");
        Ok(())
    }

    async fn send(&self, message: OutgoingMessage) -> Result<()> {
        let hub = build_hub(&self.config.credentials_path, &self.config.user_email).await?;

        let subject = message.reply_to.as_ref().map_or_else(
            || String::from("Message from Beacon"),
            |_| String::from("Re: "),
        );

        let raw_email = compose_email(
            &message.channel_id,
            &self.config.user_email,
            &subject,
            &message.content,
            message.reply_to.as_deref(),
        );

        let msg = Message {
            thread_id: message.thread_id.clone(),
            ..Message::default()
        };

        hub.users()
            .messages_send(msg, "me")
            .upload(
                std::io::Cursor::new(raw_email.into_bytes()),
                "message/rfc822".parse().expect("valid MIME type literal"),
            )
            .await
            .map_err(|e| Error::Channel(format!("Gmail send failed: {e}")))?;

        tracing::debug!(to = %message.channel_id, "Gmail message sent");
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }
}

/// Poll Gmail for unread messages
async fn poll_loop(
    hub: Gmail<HttpsConnector<HttpConnector>>,
    tx: mpsc::Sender<IncomingMessage>,
    connected: Arc<AtomicBool>,
    poll_interval_secs: u64,
    labels: &[String],
) {
    let interval = tokio::time::Duration::from_secs(poll_interval_secs);

    while connected.load(Ordering::Acquire) {
        if let Err(e) = poll_once(&hub, &tx, labels).await {
            tracing::warn!(error = %e, "Gmail poll error");
        }

        tokio::time::sleep(interval).await;
    }

    tracing::info!("Gmail polling loop ended");
}

/// Execute a single poll cycle: fetch unread messages, forward them, mark as read
async fn poll_once(
    hub: &Gmail<HttpsConnector<HttpConnector>>,
    tx: &mpsc::Sender<IncomingMessage>,
    labels: &[String],
) -> Result<()> {
    let mut req = hub
        .users()
        .messages_list("me")
        .q("is:unread")
        .max_results(20);

    for label in labels {
        req = req.add_label_ids(label);
    }

    let (_, list) = req
        .doit()
        .await
        .map_err(|e| Error::Channel(format!("Gmail list failed: {e}")))?;

    let Some(messages) = list.messages else {
        return Ok(());
    };

    for msg_stub in &messages {
        let Some(msg_id) = &msg_stub.id else {
            continue;
        };

        // Fetch the full message
        let (_, full_msg) = hub
            .users()
            .messages_get("me", msg_id)
            .format("full")
            .doit()
            .await
            .map_err(|e| Error::Channel(format!("Gmail get message failed: {e}")))?;

        let Some(payload) = &full_msg.payload else {
            continue;
        };

        let headers = payload.headers.as_deref().unwrap_or_default();
        let from = extract_header(headers, "From").unwrap_or_default();
        let subject = extract_header(headers, "Subject").unwrap_or_default();
        let message_id_header = extract_header(headers, "Message-ID");
        let body = extract_text_body(payload);

        let content = if subject.is_empty() {
            body
        } else {
            format!("[{subject}] {body}")
        };

        let incoming = IncomingMessage {
            id: msg_id.clone(),
            channel_id: from.clone(),
            sender_id: from.clone(),
            sender_name: from,
            content,
            is_dm: true,
            reply_to: message_id_header,
            attachments: extract_attachments(msg_id, payload),
            thread_id: full_msg.thread_id.clone(),
            callback_data: None,
        };

        if let Err(e) = tx.send(incoming).await {
            tracing::warn!(error = %e, "failed to forward Gmail message");
            break;
        }

        // Mark as read (remove UNREAD label)
        let modify = ModifyMessageRequest {
            remove_label_ids: Some(vec!["UNREAD".to_string()]),
            ..ModifyMessageRequest::default()
        };

        if let Err(e) = hub
            .users()
            .messages_modify(modify, "me", msg_id)
            .doit()
            .await
        {
            tracing::warn!(message_id = %msg_id, error = %e, "failed to mark Gmail message as read");
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gmail_channel_name() {
        let config = GmailConfig {
            credentials_path: PathBuf::from("/tmp/credentials.json"),
            poll_interval_secs: 30,
            labels: vec!["INBOX".to_string()],
            user_email: "test@example.com".to_string(),
        };

        let channel = GmailChannel::new(config);
        assert_eq!(channel.name(), "gmail");
        assert!(!channel.is_connected());
    }

    #[test]
    fn extract_header_finds_subject() {
        let headers = vec![
            MessagePartHeader {
                name: Some("From".to_string()),
                value: Some("alice@example.com".to_string()),
            },
            MessagePartHeader {
                name: Some("Subject".to_string()),
                value: Some("Hello world".to_string()),
            },
            MessagePartHeader {
                name: Some("Date".to_string()),
                value: Some("Mon, 1 Jan 2024 00:00:00 +0000".to_string()),
            },
        ];

        assert_eq!(
            extract_header(&headers, "Subject"),
            Some("Hello world".to_string())
        );
        assert_eq!(
            extract_header(&headers, "From"),
            Some("alice@example.com".to_string())
        );
        assert_eq!(extract_header(&headers, "X-Missing"), None);
    }

    #[test]
    fn extract_header_case_insensitive() {
        let headers = vec![MessagePartHeader {
            name: Some("Content-Type".to_string()),
            value: Some("text/plain".to_string()),
        }];

        assert_eq!(
            extract_header(&headers, "content-type"),
            Some("text/plain".to_string())
        );
    }

    #[test]
    fn compose_email_basic() {
        let email = compose_email(
            "bob@example.com",
            "alice@example.com",
            "Test Subject",
            "Hello Bob",
            None,
        );

        assert!(email.contains("To: bob@example.com"));
        assert!(email.contains("From: alice@example.com"));
        assert!(email.contains("Subject: Test Subject"));
        assert!(email.contains("Hello Bob"));
        assert!(!email.contains("In-Reply-To"));
    }

    #[test]
    fn compose_email_with_reply() {
        let email = compose_email(
            "bob@example.com",
            "alice@example.com",
            "Re: Test",
            "Reply body",
            Some("<msg123@example.com>"),
        );

        assert!(email.contains("In-Reply-To: <msg123@example.com>"));
        assert!(email.contains("References: <msg123@example.com>"));
    }

    /// A payload as Gmail's API sends it, read by its library
    fn payload(json: serde_json::Value) -> google_gmail1::api::MessagePart {
        serde_json::from_value(json).unwrap()
    }

    fn encoded(text: &str) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::URL_SAFE.encode(text)
    }

    #[test]
    fn an_email_is_read_with_its_files() {
        let email = payload(serde_json::json!({
            "mimeType": "multipart/mixed",
            "filename": "",
            "parts": [
                {"mimeType": "multipart/alternative", "filename": "", "parts": [
                    {"mimeType": "text/plain", "filename": "",
                     "body": {"size": 12, "data": encoded("See attached")}},
                ]},
                {"mimeType": "application/octet-stream", "filename": "plan.pdf",
                 "body": {"size": 50000, "attachmentId": "ANG/x"}},
                {"mimeType": "text/plain", "filename": "notes.txt",
                 "body": {"size": 5, "data": encoded("notes")}},
                {"mimeType": "image/png", "filename": "logo.png",
                 "headers": [{"name": "Content-Disposition", "value": "inline; filename=logo.png"}],
                 "body": {"size": 900, "attachmentId": "L"}},
                {"mimeType": "image/png", "filename": "photo.png",
                 "headers": [{"name": "Content-Disposition", "value": "inline"}],
                 "body": {"size": 90000, "attachmentId": "P"}},
            ],
        }));

        assert_eq!(extract_text_body(&email), "See attached");
        let files = extract_attachments("m1", &email);
        let names: Vec<_> = files.iter().filter_map(|f| f.filename.as_deref()).collect();
        assert_eq!(names, ["plan.pdf", "notes.txt", "photo.png"]);
        assert_eq!(files[0].mime_type, "application/pdf");
        assert_eq!(
            files[0].url.as_deref(),
            Some("gmail://attachment/50000/m1/ANG/x")
        );
        assert_eq!(files[1].data.as_deref(), Some(b"notes".as_slice()));
    }

    #[test]
    fn an_email_gives_ten_files_at_most() {
        let parts: Vec<_> = (0..30)
            .map(|i| {
                serde_json::json!({"mimeType": "image/png", "filename": format!("{i}.png"),
                    "body": {"size": 90000, "attachmentId": "x"}})
            })
            .collect();
        let email = payload(serde_json::json!({"mimeType": "multipart/mixed", "parts": parts}));
        assert_eq!(extract_attachments("m1", &email).len(), MAX_FILES);
    }

    #[tokio::test]
    async fn a_file_over_the_limits_is_never_fetched() {
        // The credentials do not exist, so trying to fetch would say so
        let channel = GmailChannel::new(GmailConfig {
            credentials_path: PathBuf::from("/nonexistent/credentials.json"),
            poll_interval_secs: 30,
            labels: Vec::new(),
            user_email: "test@example.com".to_string(),
        });
        let file = |size: usize| {
            Attachment::from_url(
                format!("gmail://attachment/{size}/m1/a1"),
                "application/pdf".to_string(),
                None,
            )
        };
        let error = async |size: usize, cap: usize, budget: usize| {
            channel
                .fetch_attachment(&file(size), cap, &Budget::new(budget))
                .await
                .unwrap()
                .unwrap_err()
                .to_string()
        };
        assert!(error(100, 99, 1000).await.contains("larger"));
        assert!(error(100, 1000, 99).await.contains("larger"));
        assert!(error(100, 1000, 1000).await.contains("credentials"));
    }
}
