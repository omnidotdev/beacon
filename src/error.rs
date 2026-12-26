//! Error types for Beacon gateway

use thiserror::Error;

/// Result type alias for Beacon operations
pub type Result<T> = std::result::Result<T, Error>;

/// Errors that can occur in Beacon gateway
#[derive(Debug, Error)]
pub enum Error {
    /// Configuration error
    #[error("configuration error: {0}")]
    Config(String),

    /// Persona not found
    #[error("persona not found: {0}")]
    PersonaNotFound(String),

    /// Voice processing error
    #[error("voice error: {0}")]
    Voice(String),

    /// Audio error
    #[error("audio error: {0}")]
    Audio(String),

    /// Speech-to-text error
    #[error("STT error: {0}")]
    Stt(String),

    /// Text-to-speech error
    #[error("TTS error: {0}")]
    Tts(String),

    /// Wake word detection error
    #[error("wake word error: {0}")]
    WakeWord(String),

    /// Channel error
    #[error("channel error: {0}")]
    Channel(String),

    /// Browser automation error
    #[error("browser error: {0}")]
    Browser(String),

    /// Web fetch error (SSRF protection, request failures)
    #[error("web fetch error: {0}")]
    WebFetch(String),

    /// Agent error
    #[error("agent error: {0}")]
    Agent(String),

    /// A turn ended without an answer Beacon can deliver as a reply
    #[error("unusable answer: {0}")]
    UnusableAnswer(crate::agent::answer::UnusableAnswer),

    /// Harness execution error
    #[error("harness error: {0}")]
    Harness(String),

    /// IO error
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// HTTP error, with its URL taken out (see [`without_url`])
    #[error("http error: {0}")]
    Http(reqwest::Error),

    /// Serialization error
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    /// TOML parsing error
    #[error("toml error: {0}")]
    Toml(#[from] toml::de::Error),

    /// Database error
    #[error("database error: {0}")]
    Database(String),

    /// SQL storage error (`SQLite` or Postgres)
    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),

    /// Skill error
    #[error("skill error: {0}")]
    Skill(String),

    /// Manifold error
    #[error("manifold error: {0}")]
    Manifold(String),

    /// Resource not found
    #[error("not found: {0}")]
    NotFound(String),

    /// Embedding error
    #[error("embedding error: {0}")]
    Embedding(String),

    /// Authentication/authorization error
    #[error("auth error: {0}")]
    Auth(String),

    /// Vault/BYOK error
    #[error("vault error: {0}")]
    Vault(String),

    /// Attachment processing error
    #[error("attachment error: {0}")]
    Attachment(String),

    /// Vision API error
    #[error("vision error: {0}")]
    Vision(String),

    /// Media processing error
    #[error("media error: {0}")]
    Media(String),

    /// Link processing error
    #[error("link error: {0}")]
    Link(String),

    /// Tool execution error
    #[error("tool error: {0}")]
    Tool(String),

    /// Skill install automation error
    #[error("install error: {0}")]
    Install(String),

    /// The Gatekeeper account was deleted, so the gateway keeps nothing for
    /// it and never creates its user again
    #[error("account deleted")]
    AccountDeleted,
}

impl Error {
    /// The variant's name, for logs that must not carry the error's text
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Config(_) => "Config",
            Self::PersonaNotFound(_) => "PersonaNotFound",
            Self::Voice(_) => "Voice",
            Self::Audio(_) => "Audio",
            Self::Stt(_) => "Stt",
            Self::Tts(_) => "Tts",
            Self::WakeWord(_) => "WakeWord",
            Self::Channel(_) => "Channel",
            Self::Browser(_) => "Browser",
            Self::WebFetch(_) => "WebFetch",
            Self::Agent(_) => "Agent",
            Self::UnusableAnswer(_) => "UnusableAnswer",
            Self::Harness(_) => "Harness",
            Self::Io(_) => "Io",
            Self::Http(_) => "Http",
            Self::Serialization(_) => "Serialization",
            Self::Toml(_) => "Toml",
            Self::Database(_) => "Database",
            Self::Sqlx(_) => "Sqlx",
            Self::Skill(_) => "Skill",
            Self::Manifold(_) => "Manifold",
            Self::NotFound(_) => "NotFound",
            Self::Embedding(_) => "Embedding",
            Self::Auth(_) => "Auth",
            Self::Vault(_) => "Vault",
            Self::Attachment(_) => "Attachment",
            Self::Vision(_) => "Vision",
            Self::Media(_) => "Media",
            Self::Link(_) => "Link",
            Self::Tool(_) => "Tool",
            Self::Install(_) => "Install",
            Self::AccountDeleted => "AccountDeleted",
        }
    }
}

/// `error` with its URL taken out
///
/// A reqwest error's text ends with the URL it was for, and some URLs carry a
/// secret (a Telegram bot's token is in its path), so every HTTP error that
/// may be logged or shown goes through here first
#[must_use]
pub fn without_url(error: reqwest::Error) -> reqwest::Error {
    error.without_url()
}

impl From<reqwest::Error> for Error {
    fn from(error: reqwest::Error) -> Self {
        Self::Http(without_url(error))
    }
}

impl From<agent_core::knowledge::EmbedderError> for Error {
    fn from(e: agent_core::knowledge::EmbedderError) -> Self {
        Self::Embedding(e.to_string())
    }
}

impl From<agent_core::tools::browser::BrowserError> for Error {
    fn from(e: agent_core::tools::browser::BrowserError) -> Self {
        Self::Browser(e.to_string())
    }
}
