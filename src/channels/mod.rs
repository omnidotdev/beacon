//! Messaging channel adapters
//!
//! Each channel implements the `Channel` trait to provide unified messaging.

mod discord;
pub mod feishu;
pub mod gmail;
mod google_chat;
mod imessage;
pub mod irc;
pub mod line;
mod matrix;
mod signal;
mod slack;
mod teams;
mod telegram;
pub mod twilio;
mod whatsapp;

use async_trait::async_trait;

pub use self::irc::IrcChannel;
pub use discord::DiscordChannel;
pub use feishu::FeishuChannel;
pub use gmail::GmailChannel;
pub use google_chat::{GoogleChatChannel, GoogleChatEvent};
pub use imessage::{IMessageChannel, IMessageChat, IMessageMessage};
pub use line::LineChannel;
pub use matrix::MatrixChannel;
pub use signal::{SignalChannel, SignalMessage};
pub use slack::{SlackChannel, SlackEvent};
pub use teams::{TeamsActivity, TeamsChannel};
pub use telegram::{
    BotCommand, MediaFileRef, TelegramAccount, TelegramAccountRegistry, TelegramChannel,
    TelegramRateLimiter, UpdateDedup, extract_update_media_refs, should_skip_group_message,
};
pub use twilio::TwilioChannel;
pub use whatsapp::{WhatsAppChannel, WhatsAppWebhook};

use crate::Result;
use crate::attachments::download::Budget;

/// Feature a channel adapter may support
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChannelCapability {
    /// Real-time token streaming
    Streaming,
    /// Message reactions (emoji)
    Reactions,
    /// Inline keyboard / button attachments
    InlineKeyboards,
    /// Sending media (images, audio, video, files)
    MediaSend,
    /// Editing previously sent messages
    MessageEdit,
    /// Deleting previously sent messages
    MessageDelete,
    /// Voice-to-text transcription
    VoiceTranscribe,
    /// Forum / topic threads
    ForumTopics,
    /// Sticker messages
    Stickers,
}

/// Type of attachment
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentKind {
    /// Image file (JPEG, PNG, GIF, etc.)
    Image,
    /// Audio file (MP3, WAV, OGG, etc.)
    Audio,
    /// Video file (MP4, MOV, etc.)
    Video,
    /// Generic file
    File,
}

/// An attachment on an incoming message
#[derive(Debug, Clone)]
pub struct Attachment {
    /// Type of attachment
    pub kind: AttachmentKind,

    /// URL to download the attachment (if available)
    pub url: Option<String>,

    /// Raw attachment data (if available)
    pub data: Option<Vec<u8>>,

    /// MIME type
    pub mime_type: String,

    /// Original filename
    pub filename: Option<String>,
}

impl Attachment {
    /// Create an attachment from a URL
    #[must_use]
    pub fn from_url(url: String, mime_type: String, filename: Option<String>) -> Self {
        Self {
            kind: AttachmentKind::from_mime(&mime_type),
            url: Some(url),
            data: None,
            mime_type,
            filename,
        }
    }

    /// Create an attachment from inline data
    #[must_use]
    pub fn from_data(data: Vec<u8>, mime_type: String, filename: Option<String>) -> Self {
        Self {
            kind: AttachmentKind::from_mime(&mime_type),
            url: None,
            data: Some(data),
            mime_type,
            filename,
        }
    }
}

/// A file's MIME type by its name's extension, for platforms that give none
#[must_use]
pub fn mime_from_name(name: &str) -> &'static str {
    let extension = name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_lowercase());
    match extension.as_deref() {
        Some("pdf") => "application/pdf",
        Some("txt") => "text/plain",
        Some("md" | "markdown") => "text/markdown",
        Some("csv") => "text/csv",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("ogg" | "opus") => "audio/ogg",
        Some("m4a") => "audio/mp4",
        Some("mp4") => "video/mp4",
        Some("mov") => "video/quicktime",
        _ => "application/octet-stream",
    }
}

impl AttachmentKind {
    /// Determine attachment kind from MIME type
    #[must_use]
    pub fn from_mime(mime_type: &str) -> Self {
        let lower = mime_type.to_lowercase();
        if lower.starts_with("image/") {
            Self::Image
        } else if lower.starts_with("audio/") {
            Self::Audio
        } else if lower.starts_with("video/") {
            Self::Video
        } else {
            Self::File
        }
    }
}

/// A message from a channel
#[derive(Debug, Clone)]
pub struct IncomingMessage {
    /// Message identifier (platform-specific)
    pub id: String,

    /// Channel identifier
    pub channel_id: String,

    /// Sender identifier
    pub sender_id: String,

    /// Sender display name
    pub sender_name: String,

    /// Message content
    pub content: String,

    /// Whether this is a direct message
    pub is_dm: bool,

    /// Message this is replying to (if any)
    pub reply_to: Option<String>,

    /// Attachments on the message
    pub attachments: Vec<Attachment>,

    /// Forum topic or thread ID
    pub thread_id: Option<String>,

    /// Inline keyboard callback data (when user clicks a button)
    pub callback_data: Option<String>,
}

/// Interactive inline keyboard
#[derive(Debug, Clone)]
pub struct InlineKeyboard {
    pub rows: Vec<Vec<InlineButton>>,
}

/// A button in an inline keyboard
#[derive(Debug, Clone)]
pub struct InlineButton {
    pub label: String,
    pub callback_data: String,
}

/// Media to send with a message
#[derive(Debug, Clone)]
pub struct MediaAttachment {
    pub kind: MediaKind,
    pub data: MediaData,
    pub filename: Option<String>,
    pub caption: Option<String>,
    pub mime_type: Option<String>,
}

/// Type of media being sent
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Photo,
    Document,
    Audio,
    Video,
    Voice,
}

/// Source of media data
#[derive(Debug, Clone)]
pub enum MediaData {
    Bytes(Vec<u8>),
    Url(String),
    FileId(String),
}

/// A message to send to a channel
#[derive(Debug, Clone)]
pub struct OutgoingMessage {
    /// Channel identifier
    pub channel_id: String,

    /// Message content (plain text, may contain markdown)
    pub content: String,

    /// Optional reply-to message ID
    pub reply_to: Option<String>,

    /// Forum topic or thread ID
    pub thread_id: Option<String>,

    /// Interactive inline keyboard
    pub keyboard: Option<InlineKeyboard>,

    /// Media attachments to send
    pub media: Vec<MediaAttachment>,

    /// Message ID to edit instead of sending new
    pub edit_target: Option<String>,

    /// Send as voice note (TTS output)
    pub voice_note: bool,
}

impl OutgoingMessage {
    /// Create a simple `text` message
    #[must_use]
    pub const fn text(channel_id: String, content: String) -> Self {
        Self {
            channel_id,
            content,
            reply_to: None,
            thread_id: None,
            keyboard: None,
            media: Vec::new(),
            edit_target: None,
            voice_note: false,
        }
    }

    /// Create a `reply` message
    #[must_use]
    pub const fn reply(channel_id: String, content: String, reply_to: String) -> Self {
        Self {
            channel_id,
            content,
            reply_to: Some(reply_to),
            thread_id: None,
            keyboard: None,
            media: Vec::new(),
            edit_target: None,
            voice_note: false,
        }
    }

    /// Check if content contains code blocks
    #[must_use]
    pub fn has_code_blocks(&self) -> bool {
        self.content.contains("```")
    }

    /// Check if content contains markdown formatting
    #[must_use]
    pub fn has_markdown(&self) -> bool {
        self.content.contains("**")
            || self.content.contains("__")
            || self.content.contains('`')
            || self.content.contains("- ")
            || self.content.contains("* ")
            || self.content.contains("# ")
    }

    /// Extract code blocks from content
    ///
    /// Returns vec of (language, code) tuples
    #[must_use]
    pub fn extract_code_blocks(&self) -> Vec<(String, String)> {
        let mut blocks = Vec::new();
        let mut in_block = false;
        let mut current_lang = String::new();
        let mut current_code = String::new();

        for line in self.content.lines() {
            if line.starts_with("```") {
                if in_block {
                    // End of block
                    blocks.push((current_lang.clone(), current_code.trim().to_string()));
                    current_lang.clear();
                    current_code.clear();
                    in_block = false;
                } else {
                    // Start of block
                    current_lang = line.trim_start_matches('`').to_string();
                    in_block = true;
                }
            } else if in_block {
                if !current_code.is_empty() {
                    current_code.push('\n');
                }
                current_code.push_str(line);
            }
        }

        blocks
    }
}

/// Trait for messaging channel adapters
#[async_trait]
pub trait Channel: Send + Sync {
    /// Get the channel name
    fn name(&self) -> &'static str;

    /// Declare which capabilities this channel supports
    fn capabilities(&self) -> &'static [ChannelCapability] {
        &[]
    }

    /// Connect to the channel
    async fn connect(&mut self) -> Result<()>;

    /// Disconnect from the channel
    async fn disconnect(&mut self) -> Result<()>;

    /// Send a message
    async fn send(&self, message: OutgoingMessage) -> Result<()>;

    /// Check if connected
    fn is_connected(&self) -> bool;

    /// Fetch a file someone sent here, at most `cap` bytes and within
    /// `budget`, for a platform that serves files only to the bot's own login
    ///
    /// `None` leaves the file to be fetched from its URL with no login. The
    /// login is only ever sent to the platform's own host. Called once the
    /// sender has been let in, so a stranger's files are never fetched
    async fn fetch_attachment(
        &self,
        _attachment: &Attachment,
        _cap: usize,
        _budget: &Budget,
    ) -> Option<Result<Vec<u8>>> {
        None
    }

    /// Send typing indicator to show the bot is processing
    ///
    /// Default implementation is a no-op for channels that don't support typing
    async fn send_typing(&self, _channel_id: &str) -> Result<()> {
        Ok(())
    }

    /// Add a reaction to a message
    ///
    /// Default implementation is a no-op for channels that don't support reactions
    async fn add_reaction(&self, _channel_id: &str, _message_id: &str, _emoji: &str) -> Result<()> {
        Ok(())
    }

    /// Remove a reaction from a message
    ///
    /// Default implementation is a no-op for channels that don't support reactions
    async fn remove_reaction(
        &self,
        _channel_id: &str,
        _message_id: &str,
        _emoji: &str,
    ) -> Result<()> {
        Ok(())
    }

    /// Send initial streaming message, returns the platform message ID
    async fn send_streaming_start(
        &self,
        _channel_id: &str,
        _initial_text: &str,
        _reply_to: Option<&str>,
        _thread_id: Option<&str>,
    ) -> Result<String> {
        Err(crate::Error::Channel("streaming not supported".into()))
    }

    /// Update a streaming message with accumulated text
    async fn send_streaming_update(
        &self,
        _channel_id: &str,
        _message_id: &str,
        _text: &str,
    ) -> Result<()> {
        Ok(())
    }

    /// Finalize a streaming message
    async fn send_streaming_end(
        &self,
        _channel_id: &str,
        _message_id: &str,
        _final_text: &str,
    ) -> Result<()> {
        Ok(())
    }

    /// Edit a previously sent message
    async fn edit_message(
        &self,
        _channel_id: &str,
        _message_id: &str,
        _new_content: &str,
    ) -> Result<()> {
        Ok(())
    }

    /// Delete a previously sent message
    async fn delete_message(&self, _channel_id: &str, _message_id: &str) -> Result<()> {
        Ok(())
    }
}

/// Channel registry - manages multiple channel adapters
pub struct ChannelRegistry {
    channels: Vec<Box<dyn Channel>>,
}

impl ChannelRegistry {
    /// Create a new channel registry
    #[must_use]
    pub fn new() -> Self {
        Self {
            channels: Vec::new(),
        }
    }

    /// Register a channel adapter
    pub fn register(&mut self, channel: Box<dyn Channel>) {
        self.channels.push(channel);
    }

    /// Connect all registered channels
    ///
    /// # Errors
    ///
    /// Returns error if any channel fails to connect
    pub async fn connect_all(&mut self) -> Result<()> {
        for channel in &mut self.channels {
            tracing::info!(channel = channel.name(), "connecting channel");
            channel.connect().await?;
        }
        Ok(())
    }

    /// Disconnect all channels
    pub async fn disconnect_all(&mut self) {
        for channel in &mut self.channels {
            if let Err(e) = channel.disconnect().await {
                tracing::warn!(channel = channel.name(), error = %e, "disconnect failed");
            }
        }
    }
}

impl Default for ChannelRegistry {
    fn default() -> Self {
        Self::new()
    }
}
