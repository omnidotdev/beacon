//! Configuration management for Beacon gateway

pub mod cli;
pub mod file;
pub mod redact;
pub mod reload;
#[cfg(feature = "embedded-synapse")]
pub mod synapse_bridge;
pub mod watcher;

use std::path::PathBuf;

use crate::hooks::HooksConfig;
use crate::relay::RelayConfig;
use crate::security::DmPolicy;
use crate::{Error, Persona, Result};

/// Beacon gateway configuration
#[derive(Clone)]
pub struct Config {
    /// Active persona
    pub persona: Persona,

    /// Path to persona cache directory
    pub persona_cache_dir: PathBuf,

    /// Path to data directory (database, cache, etc)
    pub data_dir: PathBuf,

    /// Database URL (`BEACON_DATABASE_URL`). Postgres in the cloud; unset keeps
    /// the self-hosted default, a `SQLite` file at `data_dir/beacon.db`
    pub database_url: Option<String>,

    /// Path to extensions directory
    pub extension_dir: PathBuf,

    /// Voice configuration
    pub voice: VoiceConfig,

    /// API keys
    pub api_keys: ApiKeys,

    /// Default life.json path for local/voice user
    pub life_json_path: Option<PathBuf>,

    /// HTTP API server configuration
    pub api_server: ApiServerConfig,

    /// Preferred LLM provider ("anthropic" or "openai")
    /// Set via `BEACON_LLM_PROVIDER` env var
    pub llm_provider: Option<String>,

    /// iMessage channel configuration (macOS only)
    pub imessage: IMessageConfig,

    /// DM security policy
    pub dm_policy: DmPolicy,

    /// Cloud relay configuration
    pub relay: RelayConfig,

    /// Hooks configuration
    pub hooks: HooksConfig,

    /// Identity service URL for JWT validation (JWKS endpoint).
    /// Used for `JwksCache` to validate Bearer tokens.
    /// BYOK key resolution now uses `synapse_api_url` instead.
    pub auth_base_url: Option<String>,

    /// Synapse API base URL for internal endpoints (key provisioning)
    pub synapse_api_url: Option<String>,

    /// Shared secret for authenticating to Synapse API internal endpoints
    pub synapse_gateway_secret: Option<String>,

    /// Synapse AI router URL
    pub synapse_url: String,

    /// LLM model identifier for chat completions
    pub llm_model: String,

    /// OpenAI-compatible model server you run yourself, served as the
    /// `local` provider (set via `BEACON_LLM_BASE_URL` or `[llm] base_url`)
    pub llm_base_url: Option<String>,

    /// Cloud mode: requires JWT auth, enables rate limiting
    pub cloud_mode: bool,

    /// Directory for caching resolved knowledge packs
    pub knowledge_cache_dir: PathBuf,

    /// Memory sync configuration (optional, disabled by default)
    pub sync: Option<SyncConfig>,

    /// Skills system configuration
    pub skills: SkillsConfig,

    /// IRC channel configuration
    pub irc: Option<crate::channels::irc::IrcConfig>,

    /// Gmail channel configuration
    pub gmail: Option<crate::channels::gmail::GmailConfig>,

    /// Twilio SMS channel configuration
    pub twilio: Option<crate::channels::twilio::TwilioConfig>,

    /// Feishu (Lark) channel configuration
    pub feishu: Option<crate::channels::feishu::FeishuConfig>,

    /// Line channel configuration
    pub line: Option<crate::channels::line::LineConfig>,

    /// Telegram-specific configuration (populated when token is present)
    pub telegram: Option<TelegramConfig>,

    /// Gatekeeper vault URL for direct BYOK key resolution
    pub gatekeeper_url: Option<String>,

    /// Service key for authenticating with Gatekeeper vault
    pub gatekeeper_service_key: Option<String>,

    /// MCP server configurations (direct MCP client)
    pub mcp_servers: Vec<crate::mcp::McpServerConfig>,

    /// Ecosystem service URLs
    pub ecosystem: EcosystemConfig,

    /// Container sandbox configuration for shell execution isolation
    pub sandbox: Option<crate::tools::SandboxConfig>,

    /// Media processing configuration
    pub media: MediaConfig,

    /// Multi-agent configurations (empty = single default agent)
    pub agents: Vec<crate::agent::AgentConfig>,

    /// Message routing rules
    pub routing_rules: Vec<crate::routing::RoutingRule>,
}

crate::config::redact::redacted_debug!(Config {
    persona,
    persona_cache_dir,
    data_dir,
    extension_dir,
    voice,
    api_keys,
    life_json_path,
    api_server,
    llm_provider,
    imessage,
    dm_policy,
    relay,
    hooks,
    auth_base_url,
    synapse_api_url,
    synapse_url,
    llm_model,
    llm_base_url,
    cloud_mode,
    knowledge_cache_dir,
    sync,
    skills,
    irc,
    gmail,
    twilio,
    feishu,
    line,
    telegram,
    gatekeeper_url,
    ecosystem,
    sandbox,
    media,
    agents,
    routing_rules,
} secret {
    database_url,
    synapse_gateway_secret,
    gatekeeper_service_key,
    mcp_servers,
});

/// Media processing configuration
#[derive(Debug, Clone)]
pub struct MediaConfig {
    /// Maximum keyframes to extract from video
    pub max_video_frames: u32,
    /// Maximum image size in bytes (images larger than this are skipped)
    pub max_image_size_bytes: usize,
    /// Maximum size in bytes of a video, audio clip or file (larger ones are
    /// skipped)
    pub max_video_size_bytes: usize,
    /// Bytes one message's attachments may hold together (anything past
    /// this is skipped)
    pub max_message_size_bytes: usize,
    /// Longest MP3 decoded for transcription, in seconds
    pub max_audio_seconds: u32,
    /// Vision model for image/video analysis
    pub vision_model: String,
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            max_video_frames: 3,
            max_image_size_bytes: 10 * 1024 * 1024,    // 10 MB
            max_video_size_bytes: 50 * 1024 * 1024,    // 50 MB
            max_message_size_bytes: 100 * 1024 * 1024, // 100 MB
            max_audio_seconds: 10 * 60,
            vision_model: "anthropic/claude-sonnet-5-5".to_string(),
        }
    }
}

/// URLs for Omni ecosystem services (optional, graceful degradation)
#[derive(Debug, Clone, Default)]
pub struct EcosystemConfig {
    /// Trellis knowledge garden URL
    pub trellis_url: Option<String>,
    /// Heartbeat service monitoring URL
    pub heartbeat_url: Option<String>,
    /// Say Less content moderation URL
    pub say_less_url: Option<String>,
    /// Chronicle audit logging URL
    pub chronicle_url: Option<String>,
}

/// HTTP API server configuration
#[derive(Clone)]
pub struct ApiServerConfig {
    /// Port to listen on
    pub port: u16,

    /// API key for admin endpoints (from `BEACON_API_KEY` env)
    pub api_key: Option<String>,

    /// Address to listen on (`BEACON_API_HOST` env > `server.host`); `None`
    /// picks one from how the gateway is secured
    pub host: Option<String>,

    /// Browser origins allowed cross-origin (`BEACON_CORS_ORIGINS` env,
    /// comma-separated, > `server.cors_origins`); `None` is the default set
    pub cors_origins: Option<Vec<String>>,

    /// Host names a loopback gateway also answers
    ///
    /// The host of `BEACON_PUBLIC_URL` and each `BEACON_ALLOWED_HOSTS` entry,
    /// for a tunnel or proxy that forwards a public name to it
    pub allowed_hosts: Vec<String>,

    /// Public URL for webhook registration (from `BEACON_PUBLIC_URL` env)
    /// When set, Telegram uses webhook mode; otherwise falls back to polling
    pub public_url: Option<String>,

    /// Manifold registry URL for skills marketplace
    pub manifold_url: Option<String>,

    /// Vortex workflow automation URL
    pub vortex_url: Option<String>,

    /// Path to static files directory (web UI)
    pub static_dir: Option<PathBuf>,
}

crate::config::redact::redacted_debug!(ApiServerConfig {
    port,
    host,
    cors_origins,
    allowed_hosts,
    public_url,
    manifold_url,
    vortex_url,
    static_dir,
} secret {
    api_key,
});

/// Voice processing configuration
#[derive(Debug, Clone, Default)]
pub struct VoiceConfig {
    /// Enable voice input
    pub enabled: bool,

    /// STT model for Synapse (e.g. "whisper-1", "deepgram/nova-2")
    pub stt_model: String,

    /// TTS model for Synapse (e.g. "tts-1", "`elevenlabs/eleven_monolingual_v1`")
    pub tts_model: String,

    /// TTS voice identifier
    pub tts_voice: String,

    /// TTS speed multiplier (0.25 to 4.0)
    pub tts_speed: f64,
}

/// iMessage channel configuration (macOS only)
#[derive(Debug, Clone, Default)]
pub struct IMessageConfig {
    /// Enable iMessage channel
    pub enabled: bool,

    /// Path to imsg CLI (defaults to "imsg")
    pub cli_path: Option<String>,

    /// Optional database path override
    pub db_path: Option<String>,

    /// Region for phone number normalization (defaults to "US")
    pub region: Option<String>,

    /// Service preference: "iMessage", "SMS", or "auto"
    pub service: Option<String>,
}

/// API keys for external services
#[derive(Clone, Default)]
pub struct ApiKeys {
    /// `OpenAI` API key (for Whisper and TTS)
    pub openai: Option<String>,

    /// `Anthropic` API key (for agent)
    pub anthropic: Option<String>,

    /// `OpenRouter` API key (unified access to multiple LLM providers)
    /// See: <https://openrouter.ai/keys>
    pub openrouter: Option<String>,

    /// `ElevenLabs` API key (optional TTS)
    pub elevenlabs: Option<String>,

    /// `Deepgram` API key (optional STT)
    pub deepgram: Option<String>,

    /// Discord bot token
    pub discord: Option<String>,

    /// Slack bot token
    pub slack: Option<String>,

    /// Telegram bot token
    pub telegram: Option<String>,

    /// `WhatsApp` Business API access token
    pub whatsapp: Option<String>,

    /// `WhatsApp` phone number ID
    pub whatsapp_phone_id: Option<String>,

    /// Signal CLI REST API URL (e.g., `<http://localhost:8080>`)
    pub signal_api_url: Option<String>,

    /// Signal phone number (e.g., "+1234567890")
    pub signal_phone: Option<String>,

    /// Matrix homeserver URL (e.g., `<https://matrix.org>`)
    pub matrix_homeserver: Option<String>,

    /// Matrix access token
    pub matrix_access_token: Option<String>,

    /// Matrix user ID (e.g., "@bot:matrix.org")
    pub matrix_user_id: Option<String>,

    /// Microsoft Teams tenant ID (Azure AD)
    pub teams_tenant_id: Option<String>,

    /// Microsoft Teams client ID (Bot application ID)
    pub teams_client_id: Option<String>,

    /// Microsoft Teams client secret
    pub teams_client_secret: Option<String>,

    /// Microsoft Teams bot ID
    pub teams_bot_id: Option<String>,

    /// Google Chat service account JSON file path
    pub google_chat_service_account: Option<std::path::PathBuf>,

    /// The audience Google Chat signs deliveries for: the project number, or
    /// the endpoint URL when the app's authentication audience is set to it
    pub google_chat_audience: Option<String>,

    /// The project number whose Workspace add-on account may also sign
    /// Google Chat deliveries, for a Chat app built as a Workspace add-on
    /// with the endpoint URL as audience
    pub google_chat_project_number: Option<String>,
}

crate::config::redact::redacted_debug!(ApiKeys {
    whatsapp_phone_id,
    signal_api_url,
    signal_phone,
    matrix_homeserver,
    matrix_user_id,
    teams_tenant_id,
    teams_client_id,
    teams_bot_id,
    google_chat_service_account,
    google_chat_audience,
    google_chat_project_number,
} secret {
    openai,
    anthropic,
    openrouter,
    elevenlabs,
    deepgram,
    discord,
    slack,
    telegram,
    whatsapp,
    matrix_access_token,
    teams_client_secret,
});

/// Skills system configuration
#[derive(Debug, Clone)]
pub struct SkillsConfig {
    /// Directory for managed (filesystem) skills
    pub managed_dir: PathBuf,
    /// Max skills included in the system prompt
    pub max_skills_in_prompt: usize,
    /// Max total chars from skills in the system prompt
    pub max_skills_prompt_chars: usize,
    /// Max bytes per individual skill file
    pub max_skill_file_bytes: usize,
    /// Additional skill directories to scan (lowest precedence after bundled)
    pub extra_dirs: Vec<PathBuf>,
    /// Personal agent skills directory (~/.agents/skills/)
    pub personal_dir: PathBuf,
    /// Bundled skill allowlist. Empty = all allowed
    pub allow_bundled: Vec<String>,
    /// Install automation preferences
    pub install_prefs: crate::skills::SkillInstallPreferences,
    /// Max candidate directories to scan per root
    pub max_candidates_per_root: usize,
    /// Max skills to load per source directory
    pub max_skills_per_source: usize,
    /// Agent-level skill filter (include/exclude patterns)
    pub skill_filter: crate::skills::SkillFilter,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            managed_dir: default_skills_dir(),
            max_skills_in_prompt: 50,
            max_skills_prompt_chars: 30_000,
            max_skill_file_bytes: 256_000,
            extra_dirs: Vec::new(),
            personal_dir: default_personal_dir(),
            allow_bundled: Vec::new(),
            install_prefs: crate::skills::SkillInstallPreferences::default(),
            max_candidates_per_root: 1000,
            max_skills_per_source: 200,
            skill_filter: crate::skills::SkillFilter::default(),
        }
    }
}

/// Default managed skills directory: `~/.config/omni/beacon/skills/`
fn default_skills_dir() -> PathBuf {
    directories::BaseDirs::new().map_or_else(
        || PathBuf::from(".config/omni/beacon/skills"),
        |d| d.config_dir().join("omni").join("beacon").join("skills"),
    )
}

/// Default personal agent skills directory: `~/.agents/skills/`
fn default_personal_dir() -> PathBuf {
    directories::BaseDirs::new().map_or_else(
        || PathBuf::from(".agents/skills"),
        |d| d.home_dir().join(".agents").join("skills"),
    )
}

/// Telegram channel configuration
#[derive(Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct TelegramConfig {
    /// Bot token (default account)
    pub bot_token: String,
    /// Bot username (for `@bot_username` mention detection in groups)
    pub bot_username: Option<String>,
    /// Only respond in groups when `@bot_username` is mentioned or replied to
    pub require_mention_in_groups: bool,
    /// Reaction level: Off, Ack, Full
    pub reaction_level: ReactionLevel,
    /// Emoji for acknowledging receipt (default: eyes)
    pub ack_reaction: String,
    /// Emoji for marking completion (default: checkmark)
    pub done_reaction: String,
    /// Secret token for webhook request validation (`X-Telegram-Bot-Api-Secret-Token` header)
    pub webhook_secret: Option<String>,
    /// How streaming responses are delivered (Edit or Block mode)
    pub streaming_mode: StreamingMode,
    /// Text chunk limit for outgoing messages (default: 4000)
    pub text_chunk_limit: usize,
    /// Whether to show reasoning/thinking tags as separate blockquote messages
    pub show_reasoning: bool,
    /// API request timeout in seconds (default: 30)
    pub api_timeout_secs: u64,
    /// File download timeout in seconds (default: 60)
    pub download_timeout_secs: u64,
    /// HTTP proxy URL for Telegram API (HTTP or SOCKS5)
    pub proxy: Option<String>,
    /// Log raw update JSON for debugging
    pub debug_updates: bool,
    /// Log API response bodies for debugging
    pub debug_responses: bool,
    /// Additional bot accounts for multi-account mode
    pub accounts: std::collections::HashMap<String, TelegramAccountConfig>,
}

crate::config::redact::redacted_debug!(TelegramConfig {
    bot_username,
    require_mention_in_groups,
    reaction_level,
    ack_reaction,
    done_reaction,
    streaming_mode,
    text_chunk_limit,
    show_reasoning,
    api_timeout_secs,
    download_timeout_secs,
    debug_updates,
    debug_responses,
    accounts,
} secret {
    bot_token,
    webhook_secret,
    proxy,
});

impl TelegramConfig {
    /// Create from a bot token with defaults
    #[must_use]
    pub fn new(bot_token: String) -> Self {
        Self {
            bot_token,
            bot_username: None,
            require_mention_in_groups: false,
            reaction_level: ReactionLevel::Ack,
            ack_reaction: "\u{1F440}".to_string(), // 👀
            done_reaction: "\u{2705}".to_string(), // ✅
            webhook_secret: None,
            streaming_mode: StreamingMode::Edit,
            text_chunk_limit: 4000,
            show_reasoning: false,
            api_timeout_secs: 30,
            download_timeout_secs: 60,
            proxy: None,
            debug_updates: false,
            debug_responses: false,
            accounts: std::collections::HashMap::new(),
        }
    }

    /// Resolve a config value for a given account, falling back to global defaults
    #[must_use]
    pub fn resolve_for_account(&self, account_id: &str) -> ResolvedTelegramAccountConfig {
        self.accounts.get(account_id).map_or_else(
            || ResolvedTelegramAccountConfig {
                bot_token: self.bot_token.clone(),
                bot_username: self.bot_username.clone(),
                require_mention_in_groups: self.require_mention_in_groups,
                reaction_level: self.reaction_level,
                ack_reaction: self.ack_reaction.clone(),
                done_reaction: self.done_reaction.clone(),
                streaming_mode: self.streaming_mode,
                text_chunk_limit: self.text_chunk_limit,
            },
            |acct| ResolvedTelegramAccountConfig {
                bot_token: acct.bot_token.clone(),
                bot_username: acct
                    .bot_username
                    .clone()
                    .or_else(|| self.bot_username.clone()),
                require_mention_in_groups: acct
                    .require_mention_in_groups
                    .unwrap_or(self.require_mention_in_groups),
                reaction_level: acct.reaction_level.unwrap_or(self.reaction_level),
                ack_reaction: acct
                    .ack_reaction
                    .clone()
                    .unwrap_or_else(|| self.ack_reaction.clone()),
                done_reaction: acct
                    .done_reaction
                    .clone()
                    .unwrap_or_else(|| self.done_reaction.clone()),
                streaming_mode: acct.streaming_mode.unwrap_or(self.streaming_mode),
                text_chunk_limit: acct.text_chunk_limit.unwrap_or(self.text_chunk_limit),
            },
        )
    }
}

/// Per-account Telegram configuration overrides
///
/// All fields except `bot_token` are optional and fall back to the global
/// `TelegramConfig` defaults when not set.
#[derive(Clone)]
pub struct TelegramAccountConfig {
    /// Bot token (required per account)
    pub bot_token: String,
    /// Bot username (for @mentions in groups)
    pub bot_username: Option<String>,
    /// Override global `require_mention_in_groups`
    pub require_mention_in_groups: Option<bool>,
    /// Override global reaction level
    pub reaction_level: Option<ReactionLevel>,
    /// Override global ack reaction emoji
    pub ack_reaction: Option<String>,
    /// Override global done reaction emoji
    pub done_reaction: Option<String>,
    /// Override global streaming mode
    pub streaming_mode: Option<StreamingMode>,
    /// Override global text chunk limit
    pub text_chunk_limit: Option<usize>,
}

crate::config::redact::redacted_debug!(TelegramAccountConfig {
    bot_username,
    require_mention_in_groups,
    reaction_level,
    ack_reaction,
    done_reaction,
    streaming_mode,
    text_chunk_limit,
} secret {
    bot_token,
});

/// Fully resolved per-account config (no Optional fields)
#[derive(Clone)]
pub struct ResolvedTelegramAccountConfig {
    pub bot_token: String,
    pub bot_username: Option<String>,
    pub require_mention_in_groups: bool,
    pub reaction_level: ReactionLevel,
    pub ack_reaction: String,
    pub done_reaction: String,
    pub streaming_mode: StreamingMode,
    pub text_chunk_limit: usize,
}

crate::config::redact::redacted_debug!(ResolvedTelegramAccountConfig {
    bot_username,
    require_mention_in_groups,
    reaction_level,
    ack_reaction,
    done_reaction,
    streaming_mode,
    text_chunk_limit,
} secret {
    bot_token,
});

/// How the bot delivers streaming responses
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StreamingMode {
    /// Edit a single message in-place as tokens arrive (default)
    #[default]
    Edit,
    /// Send chunks as separate messages at paragraph boundaries
    Block,
}

impl StreamingMode {
    /// Parse from a string value
    #[must_use]
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "block" | "chunked" => Self::Block,
            _ => Self::Edit,
        }
    }
}

/// How aggressively the bot should react to messages
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReactionLevel {
    /// No reactions at all
    Off,
    /// Ack (eyes) on receipt and done (checkmark) on completion
    #[default]
    Ack,
    /// Future: richer per-step reactions
    Full,
}

impl ReactionLevel {
    /// Parse from a string value (env var or config)
    #[must_use]
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "off" | "none" | "false" | "0" => Self::Off,
            "full" | "extensive" => Self::Full,
            _ => Self::Ack,
        }
    }

    /// Try to parse from a string, returning None for unrecognized values
    #[must_use]
    pub fn from_str_value(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "off" | "none" => Some(Self::Off),
            "ack" => Some(Self::Ack),
            "full" => Some(Self::Full),
            _ => None,
        }
    }
}

/// Memory sync configuration
#[derive(Clone)]
pub struct SyncConfig {
    /// Cloud API URL for memory sync
    pub api_url: String,

    /// The device id this gateway syncs as, from `BEACON_DEVICE_ID`. Unset,
    /// the gateway makes one once and keeps it in its database
    pub device_id: Option<String>,

    /// Sync interval in seconds (default: 300 = 5 minutes)
    pub interval_secs: u64,

    /// The Omni sign-in token the cloud API checks on every sync request
    pub token: String,

    /// The local user whose memories sync: `BEACON_SYNC_USER_ID`, or the
    /// token's subject, the id a signed-in user has on this gateway
    pub user_id: String,
}

crate::config::redact::redacted_debug!(SyncConfig {
    api_url,
    device_id,
    interval_secs,
    user_id,
} secret {
    token,
});

impl SyncConfig {
    /// The sync settings read through `env`, or `None` (with a warning
    /// saying why) when sync is off or cannot run
    fn from_env(env: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let api_url = env("BEACON_SYNC_API_URL").and_then(|url| non_blank(&url))?;
        let Some(token) = env("BEACON_SYNC_TOKEN").and_then(|token| non_blank(&token)) else {
            tracing::warn!("BEACON_SYNC_TOKEN not set, memory sync disabled");
            return None;
        };
        let Some(user_id) = env("BEACON_SYNC_USER_ID")
            .and_then(|id| non_blank(&id))
            .or_else(|| crate::sync::token_subject(&token))
        else {
            tracing::warn!(
                "BEACON_SYNC_USER_ID not set and BEACON_SYNC_TOKEN names no user, \
                 memory sync disabled"
            );
            return None;
        };
        let device_id = env("BEACON_DEVICE_ID").and_then(|id| non_blank(&id));
        // At least a second: a zero interval would panic the sync timer
        let interval_secs = env("BEACON_SYNC_INTERVAL")
            .and_then(|secs| secs.trim().parse::<u64>().ok())
            .unwrap_or(300)
            .max(1);
        Some(Self {
            api_url,
            device_id,
            interval_secs,
            token,
            user_id,
        })
    }
}

/// `value` trimmed, `None` when blank, for secrets where a blank value
/// must count as unset rather than as an empty key
#[must_use]
pub fn non_blank(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// The first non-blank of an env value and a config file value, trimmed
///
/// A blank env var counts as unset, so it cannot hide the value in
/// `config.toml`, and a blank value in both counts as no value at all
fn env_or_file(env: Option<String>, file: Option<&String>) -> Option<String> {
    env.and_then(|value| non_blank(&value))
        .or_else(|| file.and_then(|value| non_blank(value)))
}

/// Environment variables of the retired gateway auth modes
const RETIRED_AUTH_ENV: [&str; 4] = [
    "BEACON_AUTH_MODE",
    "BEACON_AUTH_TOKEN",
    "BEACON_AUTH_PASSWORD_HASH",
    "BEACON_AUTH_ALLOW_LOCAL_BYPASS",
];

/// The retired auth settings still present: the `[auth]` table in
/// config.toml and any non-blank `BEACON_AUTH_*` variable
fn retired_auth_settings(
    file_has_auth: bool,
    env: impl Fn(&str) -> Option<String>,
) -> Vec<&'static str> {
    let mut found = Vec::new();
    if file_has_auth {
        found.push("[auth] in config.toml");
    }
    found.extend(
        RETIRED_AUTH_ENV
            .into_iter()
            .filter(|name| env(name).is_some_and(|value| !value.trim().is_empty())),
    );
    found
}

/// Warn at boot when a config still sets the retired auth modes. They were
/// never enforced, so a gateway that relied on them was open; say what does
/// protect it instead
fn warn_retired_auth_settings(file_has_auth: bool) {
    let found = retired_auth_settings(file_has_auth, |name| std::env::var(name).ok());
    if !found.is_empty() {
        tracing::warn!(
            settings = %found.join(", "),
            "these gateway auth settings were never enforced and are no longer read; \
             set BEACON_API_KEY to require a key, or keep the gateway on a loopback address"
        );
    }
}

/// [`env_or_file`] for the env var `name`
fn env_or(name: &str, file: Option<&String>) -> Option<String> {
    env_or_file(std::env::var(name).ok(), file)
}

/// The Telegram webhook secret: `TELEGRAM_WEBHOOK_SECRET` (`env`) when set,
/// else one made at boot
///
/// The gateway registers its own webhook with Telegram at boot, passing this
/// secret, so one made here works with no setup. Gateways that share a bot
/// need the same secret, so they must set it
#[must_use]
pub fn telegram_webhook_secret(env: Option<&str>) -> String {
    use rand::Rng;
    if let Some(secret) = set_telegram_webhook_secret(env) {
        return secret;
    }
    let bytes: [u8; 32] = rand::thread_rng().r#gen();
    hex::encode(bytes)
}

/// A `TELEGRAM_WEBHOOK_SECRET` value (`env`) trimmed, `None` when blank.
/// Every read of the variable goes through this, so all agree on whether
/// it is set
#[must_use]
pub fn set_telegram_webhook_secret(env: Option<&str>) -> Option<String> {
    env.map(str::trim)
        .filter(|secret| !secret.is_empty())
        .map(str::to_string)
}

/// Return the XDG cache directory for persona files, creating it if needed
///
/// Uses `~/.cache/omni/beacon/personas/` on Linux
pub fn persona_cache_dir() -> PathBuf {
    let cache_dir = directories::BaseDirs::new().map_or_else(
        || PathBuf::from(".cache/omni/beacon/personas"),
        |d| d.cache_dir().join("omni").join("beacon").join("personas"),
    );

    if let Err(e) = std::fs::create_dir_all(&cache_dir) {
        tracing::warn!(
            path = %cache_dir.display(),
            error = %e,
            "failed to create persona cache directory"
        );
    }

    cache_dir
}

impl Config {
    /// Open the gateway's database: `database_url` when set, otherwise the
    /// local `SQLite` file in `data_dir`, migrated to the current schema
    ///
    /// # Errors
    ///
    /// Returns error if the database cannot be opened or migrated
    pub async fn open_database(&self) -> Result<crate::db::DbPool> {
        match &self.database_url {
            Some(url) => crate::db::connect(url).await,
            None => crate::db::init(self.data_dir.join("beacon.db")).await,
        }
    }

    /// Load configuration for a persona
    ///
    /// Pass `None` or `Some("")` to run without a persona (uses `Persona::default()`).
    ///
    /// # Errors
    ///
    /// Returns error if persona file cannot be loaded
    pub fn load(persona_id: Option<&str>) -> Result<Self> {
        Self::load_with_options(persona_id, false)
    }

    /// Load configuration with explicit voice disable option
    ///
    /// Pass `None` or `Some("")` for `persona_id` to run without a persona.
    ///
    /// # Errors
    ///
    /// Returns error if persona file cannot be loaded
    #[allow(clippy::too_many_lines)]
    pub fn load_with_options(persona_id: Option<&str>, disable_voice: bool) -> Result<Self> {
        // Load optional TOML config file (env > toml > default)
        let fc = file::load_config_file();

        // Resolve effective persona ID: CLI arg > TOML config > None
        let effective_id = persona_id
            .filter(|s| !s.is_empty())
            .or_else(|| fc.persona.as_deref().filter(|s| !s.is_empty()));

        // Load persona (or use default for no-persona mode)
        let persona = match effective_id {
            Some(id) => Self::load_persona_with_priority(id)?,
            None => Persona::default(),
        };
        let cache_dir = persona_cache_dir();

        // Load API keys (env > toml > None)
        let api_keys = ApiKeys {
            openai: env_or("OPENAI_API_KEY", fc.api_keys.openai.as_ref()),
            anthropic: env_or("ANTHROPIC_API_KEY", fc.api_keys.anthropic.as_ref()),
            openrouter: env_or("OPENROUTER_API_KEY", fc.api_keys.openrouter.as_ref()),
            elevenlabs: env_or("ELEVENLABS_API_KEY", fc.api_keys.elevenlabs.as_ref()),
            deepgram: env_or("DEEPGRAM_API_KEY", fc.api_keys.deepgram.as_ref()),
            discord: env_or("DISCORD_TOKEN", fc.api_keys.discord.as_ref()),
            slack: env_or("SLACK_BOT_TOKEN", fc.api_keys.slack.as_ref()),
            telegram: env_or("TELEGRAM_BOT_TOKEN", fc.api_keys.telegram.as_ref()),
            whatsapp: std::env::var("WHATSAPP_TOKEN").ok(),
            whatsapp_phone_id: std::env::var("WHATSAPP_PHONE_ID").ok(),
            signal_api_url: std::env::var("SIGNAL_API_URL").ok(),
            signal_phone: std::env::var("SIGNAL_PHONE").ok(),
            matrix_homeserver: std::env::var("MATRIX_HOMESERVER").ok(),
            matrix_access_token: std::env::var("MATRIX_ACCESS_TOKEN").ok(),
            matrix_user_id: std::env::var("MATRIX_USER_ID").ok(),
            teams_tenant_id: std::env::var("TEAMS_TENANT_ID").ok(),
            teams_client_id: std::env::var("TEAMS_CLIENT_ID").ok(),
            teams_client_secret: std::env::var("TEAMS_CLIENT_SECRET").ok(),
            teams_bot_id: std::env::var("TEAMS_BOT_ID").ok(),
            google_chat_service_account: std::env::var("GOOGLE_CHAT_SERVICE_ACCOUNT")
                .ok()
                .map(std::path::PathBuf::from),
            google_chat_audience: std::env::var("GOOGLE_CHAT_AUDIENCE")
                .ok()
                .filter(|audience| !audience.trim().is_empty()),
            google_chat_project_number: std::env::var("GOOGLE_CHAT_PROJECT_NUMBER")
                .ok()
                .filter(|number| !number.trim().is_empty()),
        };

        // API server config (env > toml > default)
        let api_server = ApiServerConfig {
            port: std::env::var("BEACON_API_PORT")
                .or_else(|_| std::env::var("PORT"))
                .ok()
                .and_then(|s| s.parse().ok())
                .or(fc.server.port)
                .unwrap_or(18790),
            // A blank key counts as unset, never as a key that matches blank
            api_key: std::env::var("BEACON_API_KEY")
                .ok()
                .filter(|key| !key.trim().is_empty()),
            host: crate::api::exposure::configured_host(
                std::env::var("BEACON_API_HOST").ok(),
                fc.server.host.as_deref(),
            ),
            cors_origins: crate::api::exposure::configured_origins(
                std::env::var("BEACON_CORS_ORIGINS").ok().as_deref(),
                fc.server.cors_origins.as_deref(),
            ),
            allowed_hosts: crate::api::exposure::allowed_hosts(
                std::env::var("BEACON_ALLOWED_HOSTS").ok().as_deref(),
                std::env::var("BEACON_PUBLIC_URL").ok().as_deref(),
            ),
            public_url: std::env::var("BEACON_PUBLIC_URL").ok(),
            manifold_url: std::env::var("MANIFOLD_URL").ok(),
            vortex_url: std::env::var("VORTEX_URL").ok(),
            static_dir: std::env::var("BEACON_STATIC_DIR").ok().map(PathBuf::from),
        };

        // Voice config (env > toml > persona > default)
        let tts_voice = persona.tts_voice().unwrap_or("alloy").to_string();
        let tts_speed = f64::from(persona.tts_speed());
        let voice_enabled = if disable_voice {
            false
        } else {
            fc.voice.enabled.unwrap_or(true) && persona.is_voice_enabled()
        };
        let voice = VoiceConfig {
            enabled: voice_enabled,
            stt_model: std::env::var("BEACON_STT_MODEL")
                .ok()
                .or(fc.voice.stt_model)
                .unwrap_or_else(|| "whisper-1".to_string()),
            tts_model: std::env::var("BEACON_TTS_MODEL")
                .ok()
                .or(fc.voice.tts_model)
                .unwrap_or_else(|| "tts-1".to_string()),
            tts_voice: fc.voice.tts_voice.unwrap_or(tts_voice),
            tts_speed: fc.voice.tts_speed.unwrap_or(tts_speed),
        };

        if disable_voice {
            tracing::info!("voice explicitly disabled via --disable-voice");
        }

        // Determine data directory (~/.local/share/omni/beacon on Linux)
        let data_dir = directories::BaseDirs::new().map_or_else(
            || PathBuf::from("."),
            |d| d.data_dir().join("omni").join("beacon"),
        );

        // Ensure data dir exists
        std::fs::create_dir_all(&data_dir).ok();

        // Extension directory (~/.local/share/omni/beacon/extensions)
        let extension_dir = std::env::var("BEACON_EXTENSION_DIR").map_or_else(
            |_| {
                directories::BaseDirs::new().map_or_else(
                    || PathBuf::from(".local/share/omni/beacon/extensions"),
                    |dirs| {
                        dirs.data_dir()
                            .join("omni")
                            .join("beacon")
                            .join("extensions")
                    },
                )
            },
            PathBuf::from,
        );

        // Find life.json for local user
        let life_json_path = Self::find_life_json();

        // LLM provider preference (env > toml > None)
        let llm_provider = std::env::var("BEACON_LLM_PROVIDER")
            .ok()
            .or(fc.llm.provider);

        // iMessage config (env > toml > default)
        let imessage_toml = fc.channels.imessage.unwrap_or_default();
        let imessage = IMessageConfig {
            enabled: std::env::var("IMESSAGE_ENABLED")
                .ok()
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .or(imessage_toml.enabled)
                .unwrap_or(false),
            cli_path: std::env::var("IMESSAGE_CLI_PATH")
                .ok()
                .or(imessage_toml.cli_path),
            db_path: std::env::var("IMESSAGE_DB_PATH")
                .ok()
                .or(imessage_toml.db_path),
            region: std::env::var("IMESSAGE_REGION")
                .ok()
                .or(imessage_toml.region),
            service: std::env::var("IMESSAGE_SERVICE")
                .ok()
                .or(imessage_toml.service),
        };

        // DM security policy (open, pairing, allowlist)
        let dm_policy = std::env::var("BEACON_DM_POLICY")
            .map(|s| DmPolicy::from_str(&s))
            .unwrap_or_default();

        // Cloud relay configuration
        let relay = RelayConfig::from_env();

        // `[auth]` and BEACON_AUTH_* were never enforced and are no longer read
        warn_retired_auth_settings(fc.retired_auth.is_some());

        // Hooks configuration (from hooks.toml in data dir or defaults)
        let hooks = Self::load_hooks_config(&data_dir);

        // Gatekeeper identity service integration
        // GATEKEEPER_AUTH_URL serves as a unified alias for JWT validation
        let gatekeeper_auth_url = std::env::var("GATEKEEPER_AUTH_URL").ok();

        // Identity service URL for JWT validation (JWKS endpoint)
        // Falls back to GATEKEEPER_AUTH_URL if AUTH_BASE_URL is not set
        let auth_base_url = std::env::var("AUTH_BASE_URL")
            .ok()
            .or_else(|| gatekeeper_auth_url.clone());

        // Synapse API (internal endpoints for key provisioning)
        let synapse_api_url = std::env::var("SYNAPSE_API_URL").ok();
        let synapse_gateway_secret = std::env::var("SYNAPSE_GATEWAY_SECRET").ok();

        // Gatekeeper vault (direct BYOK key resolution, bypasses Synapse)
        let gatekeeper_url = std::env::var("GATEKEEPER_URL")
            .ok()
            .or_else(|| gatekeeper_auth_url.clone());
        let gatekeeper_service_key = std::env::var("GATEKEEPER_SERVICE_KEY").ok();

        // Synapse AI router (env > toml > default)
        let synapse_url = std::env::var("SYNAPSE_URL")
            .ok()
            .or(fc.server.synapse_url)
            .unwrap_or_else(|| "http://localhost:6000".to_string());
        let llm_model = std::env::var("BEACON_LLM_MODEL")
            .ok()
            .or(fc.llm.model)
            .unwrap_or_else(|| "anthropic/claude-sonnet-5-5".to_string());
        let llm_base_url = std::env::var("BEACON_LLM_BASE_URL")
            .ok()
            .or(fc.llm.base_url)
            .filter(|url| !url.trim().is_empty());

        let cloud_mode = std::env::var("BEACON_CLOUD_MODE")
            .ok()
            .map(|v| v == "true" || v == "1")
            .or(fc.server.cloud_mode)
            .unwrap_or(false);

        // Channel webhook servers listen where the API does
        let channel_listen = crate::api::exposure::Listen::new(
            api_server.host.as_deref(),
            cloud_mode || api_server.api_key.is_some(),
        );

        // Knowledge pack cache directory
        let knowledge_cache_dir = std::env::var("BEACON_KNOWLEDGE_CACHE_DIR").map_or_else(
            |_| {
                directories::BaseDirs::new().map_or_else(
                    || PathBuf::from(".cache/omni/beacon/knowledge"),
                    |d| d.cache_dir().join("omni").join("beacon").join("knowledge"),
                )
            },
            PathBuf::from,
        );

        // Memory sync configuration (opt-in via env vars)
        let sync = SyncConfig::from_env(|name| std::env::var(name).ok());

        // Skills configuration (env > toml > default)
        let skills = {
            let default = SkillsConfig::default();
            let toml_skills = &fc.skills;

            let extra_dirs = std::env::var("BEACON_SKILLS_EXTRA_DIRS")
                .ok()
                .map(|s| s.split(',').map(|p| PathBuf::from(p.trim())).collect())
                .or_else(|| {
                    toml_skills
                        .extra_dirs
                        .as_ref()
                        .map(|dirs| dirs.iter().map(PathBuf::from).collect())
                })
                .unwrap_or(default.extra_dirs);

            let personal_dir = std::env::var("BEACON_SKILLS_PERSONAL_DIR")
                .map(PathBuf::from)
                .or_else(|_| {
                    toml_skills
                        .personal_dir
                        .as_ref()
                        .map(PathBuf::from)
                        .ok_or(())
                })
                .unwrap_or(default.personal_dir);

            let allow_bundled = std::env::var("BEACON_ALLOW_BUNDLED")
                .ok()
                .map(|s| {
                    s.split(',')
                        .map(|n| n.trim().to_string())
                        .filter(|n| !n.is_empty())
                        .collect()
                })
                .or_else(|| toml_skills.allow_bundled.clone())
                .unwrap_or(default.allow_bundled);

            let prefer_brew = std::env::var("BEACON_SKILLS_PREFER_BREW")
                .ok()
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .or(toml_skills.prefer_brew)
                .unwrap_or(default.install_prefs.prefer_brew);

            let node_manager = std::env::var("BEACON_SKILLS_NODE_MANAGER")
                .ok()
                .or_else(|| toml_skills.node_manager.clone())
                .and_then(|s| match s.to_lowercase().as_str() {
                    "npm" => Some(crate::skills::NodeManager::Npm),
                    "pnpm" => Some(crate::skills::NodeManager::Pnpm),
                    "yarn" => Some(crate::skills::NodeManager::Yarn),
                    "bun" => Some(crate::skills::NodeManager::Bun),
                    _ => None,
                })
                .unwrap_or(default.install_prefs.node_manager);

            let max_candidates_per_root = std::env::var("BEACON_MAX_CANDIDATES_PER_ROOT")
                .ok()
                .and_then(|s| s.parse().ok())
                .or(toml_skills.max_candidates_per_root)
                .unwrap_or(default.max_candidates_per_root);

            let max_skills_per_source = std::env::var("BEACON_MAX_SKILLS_PER_SOURCE")
                .ok()
                .and_then(|s| s.parse().ok())
                .or(toml_skills.max_skills_per_source)
                .unwrap_or(default.max_skills_per_source);

            let skill_include = std::env::var("BEACON_SKILLS_INCLUDE")
                .ok()
                .map(|s| {
                    s.split(',')
                        .map(|p| p.trim().to_string())
                        .filter(|p| !p.is_empty())
                        .collect()
                })
                .or_else(|| toml_skills.skill_include.clone())
                .unwrap_or_default();

            let skill_exclude = std::env::var("BEACON_SKILLS_EXCLUDE")
                .ok()
                .map(|s| {
                    s.split(',')
                        .map(|p| p.trim().to_string())
                        .filter(|p| !p.is_empty())
                        .collect()
                })
                .or_else(|| toml_skills.skill_exclude.clone())
                .unwrap_or_default();

            SkillsConfig {
                managed_dir: std::env::var("BEACON_SKILLS_DIR")
                    .map(PathBuf::from)
                    .or_else(|_| {
                        toml_skills
                            .managed_dir
                            .as_ref()
                            .map(PathBuf::from)
                            .ok_or(())
                    })
                    .unwrap_or(default.managed_dir),
                max_skills_in_prompt: std::env::var("BEACON_MAX_SKILLS_PROMPT")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .or(toml_skills.max_skills_in_prompt)
                    .unwrap_or(default.max_skills_in_prompt),
                max_skills_prompt_chars: std::env::var("BEACON_MAX_SKILLS_CHARS")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .or(toml_skills.max_skills_prompt_chars)
                    .unwrap_or(default.max_skills_prompt_chars),
                max_skill_file_bytes: toml_skills
                    .max_skill_file_bytes
                    .unwrap_or(default.max_skill_file_bytes),
                extra_dirs,
                personal_dir,
                allow_bundled,
                install_prefs: crate::skills::SkillInstallPreferences {
                    prefer_brew,
                    node_manager,
                },
                max_candidates_per_root,
                max_skills_per_source,
                skill_filter: crate::skills::SkillFilter {
                    include: skill_include,
                    exclude: skill_exclude,
                },
            }
        };

        // IRC config (env > toml > None) — only Some if server AND nickname are set
        let irc = {
            let irc_toml = &fc.channels.irc;
            let server = env_or("IRC_SERVER", irc_toml.server.as_ref());
            let nickname = env_or("IRC_NICKNAME", irc_toml.nickname.as_ref());
            match (server, nickname) {
                (Some(server), Some(nickname)) => {
                    let port = std::env::var("IRC_PORT")
                        .ok()
                        .and_then(|s| s.parse().ok())
                        .or(irc_toml.port)
                        .unwrap_or(6697);
                    let use_tls = std::env::var("IRC_USE_TLS")
                        .ok()
                        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                        .or(irc_toml.use_tls)
                        .unwrap_or(true);
                    let channels = std::env::var("IRC_CHANNELS")
                        .ok()
                        .map(|s| s.split(',').map(|c| c.trim().to_string()).collect())
                        .or_else(|| irc_toml.channels.clone())
                        .unwrap_or_default();
                    let password = env_or("IRC_PASSWORD", irc_toml.password.as_ref());
                    Some(crate::channels::irc::IrcConfig {
                        server,
                        port,
                        nickname,
                        channels,
                        use_tls,
                        password,
                    })
                }
                _ => None,
            }
        };

        // Gmail config (env > toml > None) — only Some if credentials_path AND user_email are set
        let gmail = {
            let gmail_toml = &fc.channels.gmail;
            let credentials_path = std::env::var("GMAIL_CREDENTIALS_PATH")
                .ok()
                .or_else(|| gmail_toml.credentials_path.clone());
            let user_email = std::env::var("GMAIL_USER_EMAIL")
                .ok()
                .or_else(|| gmail_toml.user_email.clone());
            match (credentials_path, user_email) {
                (Some(creds), Some(email)) => {
                    let poll_interval_secs = std::env::var("GMAIL_POLL_INTERVAL_SECS")
                        .ok()
                        .and_then(|s| s.parse().ok())
                        .or(gmail_toml.poll_interval_secs)
                        .unwrap_or(30);
                    let labels = std::env::var("GMAIL_LABELS")
                        .ok()
                        .map(|s| s.split(',').map(|l| l.trim().to_string()).collect())
                        .or_else(|| gmail_toml.labels.clone())
                        .unwrap_or_else(|| vec!["INBOX".to_string()]);
                    Some(crate::channels::gmail::GmailConfig {
                        credentials_path: PathBuf::from(creds),
                        poll_interval_secs,
                        labels,
                        user_email: email,
                    })
                }
                _ => None,
            }
        };

        // Twilio config (env > toml > None) — only Some if account_sid AND auth_token AND phone_number are set
        let twilio = {
            let twilio_toml = &fc.channels.twilio;
            let account_sid = env_or("TWILIO_ACCOUNT_SID", twilio_toml.account_sid.as_ref());
            // A blank auth token would sign every request with an empty key,
            // so it counts as unset
            let auth_token = env_or("TWILIO_AUTH_TOKEN", twilio_toml.auth_token.as_ref());
            let phone_number = env_or("TWILIO_PHONE_NUMBER", twilio_toml.phone_number.as_ref());
            match (account_sid, auth_token, phone_number) {
                (Some(sid), Some(token), Some(phone)) => {
                    let webhook_port = std::env::var("TWILIO_WEBHOOK_PORT")
                        .ok()
                        .and_then(|s| s.parse().ok())
                        .or(twilio_toml.webhook_port)
                        .unwrap_or(8090);
                    let webhook_url =
                        env_or("TWILIO_WEBHOOK_URL", twilio_toml.webhook_url.as_ref());
                    Some(crate::channels::twilio::TwilioConfig {
                        account_sid: sid,
                        auth_token: token,
                        phone_number: phone,
                        webhook_port,
                        webhook_url,
                        listen: channel_listen.clone(),
                    })
                }
                _ => None,
            }
        };

        // Feishu config (env > toml > None) — only Some if app_id AND app_secret AND verification_token are set
        let feishu = {
            let feishu_toml = &fc.channels.feishu;
            let app_id = env_or("FEISHU_APP_ID", feishu_toml.app_id.as_ref());
            let app_secret = env_or("FEISHU_APP_SECRET", feishu_toml.app_secret.as_ref());
            let verification_token = env_or(
                "FEISHU_VERIFICATION_TOKEN",
                feishu_toml.verification_token.as_ref(),
            );
            match (app_id, app_secret, verification_token) {
                (Some(app_id), Some(app_secret), Some(verification_token)) => {
                    let webhook_port = std::env::var("FEISHU_WEBHOOK_PORT")
                        .ok()
                        .and_then(|s| s.parse().ok())
                        .or(feishu_toml.webhook_port)
                        .unwrap_or(8091);
                    let encrypt_key =
                        env_or("FEISHU_ENCRYPT_KEY", feishu_toml.encrypt_key.as_ref());
                    Some(crate::channels::feishu::FeishuConfig {
                        app_id,
                        app_secret,
                        verification_token,
                        encrypt_key,
                        webhook_port,
                        listen: channel_listen.clone(),
                    })
                }
                _ => None,
            }
        };

        // Line config (env > toml > None) — only Some if channel_access_token AND channel_secret are set
        let line = {
            let line_toml = &fc.channels.line;
            let channel_access_token = env_or(
                "LINE_CHANNEL_ACCESS_TOKEN",
                line_toml.channel_access_token.as_ref(),
            );
            let channel_secret = env_or("LINE_CHANNEL_SECRET", line_toml.channel_secret.as_ref());
            match (channel_access_token, channel_secret) {
                (Some(channel_access_token), Some(channel_secret)) => {
                    let webhook_port = std::env::var("LINE_WEBHOOK_PORT")
                        .ok()
                        .and_then(|s| s.parse().ok())
                        .or(line_toml.webhook_port)
                        .unwrap_or(8092);
                    Some(crate::channels::line::LineConfig {
                        channel_access_token,
                        channel_secret,
                        webhook_port,
                        listen: channel_listen,
                    })
                }
                _ => None,
            }
        };

        // Telegram-specific config (assembled from token + env vars)
        let telegram = api_keys.telegram.as_ref().map(|token| {
            let mut tg = TelegramConfig::new(token.clone());
            tg.bot_username = std::env::var("TELEGRAM_BOT_USERNAME").ok();
            tg.require_mention_in_groups = std::env::var("TELEGRAM_REQUIRE_MENTION").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
            tg.reaction_level = std::env::var("TELEGRAM_REACTION_LEVEL")
                .map(|s| ReactionLevel::from_str(&s))
                .unwrap_or_default();
            if let Ok(emoji) = std::env::var("TELEGRAM_ACK_REACTION") {
                tg.ack_reaction = emoji;
            }
            if let Ok(emoji) = std::env::var("TELEGRAM_DONE_REACTION") {
                tg.done_reaction = emoji;
            }
            tg.webhook_secret = Some(telegram_webhook_secret(
                std::env::var("TELEGRAM_WEBHOOK_SECRET").ok().as_deref(),
            ));
            tg.streaming_mode = std::env::var("TELEGRAM_STREAMING_MODE")
                .map(|s| StreamingMode::from_str(&s))
                .unwrap_or_default();
            tg.text_chunk_limit = std::env::var("TELEGRAM_TEXT_CHUNK_LIMIT")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(4000);
            tg.show_reasoning = std::env::var("TELEGRAM_SHOW_REASONING").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
            tg.api_timeout_secs = std::env::var("TELEGRAM_API_TIMEOUT_SECS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(30);
            tg.download_timeout_secs = std::env::var("TELEGRAM_DOWNLOAD_TIMEOUT_SECS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(60);
            tg.proxy = std::env::var("TELEGRAM_PROXY").ok();
            tg.debug_updates = std::env::var("TELEGRAM_DEBUG_UPDATES").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
            tg.debug_responses = std::env::var("TELEGRAM_DEBUG_RESPONSES").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

            // Load additional accounts from TELEGRAM_ACCOUNTS (comma-separated IDs)
            // Each account reads TELEGRAM_{ID}_BOT_TOKEN, TELEGRAM_{ID}_BOT_USERNAME, etc.
            if let Ok(account_ids) = std::env::var("TELEGRAM_ACCOUNTS") {
                for raw_id in account_ids.split(',') {
                    let id = raw_id.trim().to_string();
                    if id.is_empty() {
                        continue;
                    }
                    let prefix = format!("TELEGRAM_{}", id.to_uppercase());
                    let Some(bot_token) = std::env::var(format!("{prefix}_BOT_TOKEN")).ok() else {
                        tracing::warn!(account = %id, "skipping Telegram account: no {prefix}_BOT_TOKEN");
                        continue;
                    };
                    let acct = TelegramAccountConfig {
                        bot_token,
                        bot_username: std::env::var(format!("{prefix}_BOT_USERNAME")).ok(),
                        require_mention_in_groups: std::env::var(format!("{prefix}_REQUIRE_MENTION"))
                            .ok()
                            .map(|v| v == "1" || v.eq_ignore_ascii_case("true")),
                        reaction_level: std::env::var(format!("{prefix}_REACTION_LEVEL"))
                            .ok()
                            .map(|s| ReactionLevel::from_str(&s)),
                        ack_reaction: std::env::var(format!("{prefix}_ACK_REACTION")).ok(),
                        done_reaction: std::env::var(format!("{prefix}_DONE_REACTION")).ok(),
                        streaming_mode: std::env::var(format!("{prefix}_STREAMING_MODE"))
                            .ok()
                            .map(|s| StreamingMode::from_str(&s)),
                        text_chunk_limit: std::env::var(format!("{prefix}_TEXT_CHUNK_LIMIT"))
                            .ok()
                            .and_then(|s| s.parse().ok()),
                    };
                    tg.accounts.insert(id, acct);
                }
            }

            tg
        });

        Ok(Self {
            persona,
            persona_cache_dir: cache_dir,
            data_dir: data_dir.clone(),
            database_url: std::env::var("BEACON_DATABASE_URL")
                .ok()
                .filter(|url| !url.is_empty()),
            extension_dir,
            voice,
            api_keys,
            life_json_path,
            api_server,
            llm_provider,
            imessage,
            dm_policy,
            relay,
            hooks,
            auth_base_url,
            synapse_api_url,
            synapse_gateway_secret,
            synapse_url,
            llm_model,
            llm_base_url,
            cloud_mode,
            knowledge_cache_dir,
            sync,
            skills,
            irc,
            gmail,
            twilio,
            feishu,
            line,
            telegram,
            gatekeeper_url,
            gatekeeper_service_key,
            mcp_servers: fc.mcp_servers,
            ecosystem: EcosystemConfig {
                trellis_url: std::env::var("TRELLIS_URL")
                    .ok()
                    .or(fc.ecosystem.trellis_url),
                heartbeat_url: std::env::var("HEARTBEAT_URL")
                    .ok()
                    .or(fc.ecosystem.heartbeat_url),
                say_less_url: std::env::var("SAY_LESS_URL")
                    .ok()
                    .or(fc.ecosystem.say_less_url),
                chronicle_url: std::env::var("CHRONICLE_URL")
                    .ok()
                    .or(fc.ecosystem.chronicle_url),
            },
            sandbox: fc.sandbox.map(|s| {
                let mut config = crate::tools::SandboxConfig::default();
                if let Some(engine) = s.engine {
                    config.engine = engine;
                }
                if let Some(image) = s.image {
                    config.image = image;
                }
                if let Some(memory_limit) = s.memory_limit {
                    config.memory_limit = memory_limit;
                }
                if let Some(cpu_limit) = s.cpu_limit {
                    config.cpu_limit = cpu_limit;
                }
                if let Some(network) = s.network {
                    config.network = network;
                }
                if let Some(timeout_secs) = s.timeout_secs {
                    config.timeout_secs = timeout_secs;
                }
                config
            }),
            media: {
                let mut media = MediaConfig::default();
                if let Some(v) = fc.media.max_video_frames {
                    media.max_video_frames = v;
                }
                if let Some(v) = fc.media.max_image_size_bytes {
                    media.max_image_size_bytes = v;
                }
                if let Some(v) = fc.media.max_video_size_bytes {
                    media.max_video_size_bytes = v;
                }
                if let Some(v) = fc.media.max_message_size_bytes {
                    media.max_message_size_bytes = v;
                }
                if let Some(v) = fc.media.max_audio_seconds {
                    media.max_audio_seconds = v;
                }
                if let Some(v) = fc.media.vision_model {
                    media.vision_model = v;
                }
                media
            },
            agents: fc
                .agents
                .into_iter()
                .map(|a| {
                    let agent_data_dir = data_dir.join("agents").join(&a.id);
                    // An agent's own persona is loaded now, so a missing one
                    // stops the boot instead of quietly running the agent as
                    // the default persona
                    let persona = a
                        .persona_id
                        .as_deref()
                        .filter(|id| !id.is_empty())
                        .map(|id| {
                            Self::load_persona_with_priority(id).map_err(|e| {
                                Error::Config(format!(
                                    "agent '{}': persona '{id}' could not be loaded: {e}",
                                    a.id
                                ))
                            })
                        })
                        .transpose()?;
                    Ok(crate::agent::AgentConfig {
                        id: crate::agent::AgentId::new(&a.id),
                        persona,
                        persona_id: a.persona_id,
                        model_override: a.model_override,
                        skill_filter: a.skill_filter,
                        mcp_servers: a.mcp_servers,
                        workspace_dir: agent_data_dir,
                        dm_policy_override: a.dm_policy_override.map(|s| DmPolicy::from_str(&s)),
                        enabled_channels: a.enabled_channels,
                        execution: a.harness.map_or_else(
                            crate::agent::Execution::default,
                            crate::agent::Execution::Harness,
                        ),
                    })
                })
                .collect::<Result<Vec<_>>>()?,
            routing_rules: fc.routing,
        })
    }

    /// Find life.json in standard locations
    fn find_life_json() -> Option<PathBuf> {
        // 1. Environment variable
        if let Ok(path) = std::env::var("LIFE_JSON_PATH") {
            let p = PathBuf::from(path);
            if p.exists() {
                return Some(p);
            }
        }

        // 2. Home directory ~/.life.json
        if let Some(home) = directories::UserDirs::new() {
            let home_path = home.home_dir().join(".life.json");
            if home_path.exists() {
                return Some(home_path);
            }
        }

        // 3. XDG config ~/.config/life.json
        if let Some(dirs) = directories::BaseDirs::new() {
            let xdg_path = dirs.config_dir().join("life.json");
            if xdg_path.exists() {
                return Some(xdg_path);
            }
        }

        None
    }

    /// Load hooks configuration from file or defaults
    fn load_hooks_config(data_dir: &std::path::Path) -> HooksConfig {
        // Check for hooks.toml in ~/.beacon or data_dir
        let config_paths = [
            directories::BaseDirs::new().map(|d| d.home_dir().join(".beacon/hooks.toml")),
            Some(data_dir.join("hooks.toml")),
        ];

        for path in config_paths.into_iter().flatten() {
            if path.exists() {
                match std::fs::read_to_string(&path) {
                    Ok(content) => match toml::from_str(&content) {
                        Ok(config) => {
                            tracing::info!(path = %path.display(), "loaded hooks config");
                            return config;
                        }
                        Err(e) => {
                            tracing::warn!(
                                path = %path.display(),
                                error = %e,
                                "failed to parse hooks config, using defaults"
                            );
                        }
                    },
                    Err(e) => {
                        tracing::warn!(
                            path = %path.display(),
                            error = %e,
                            "failed to read hooks config"
                        );
                    }
                }
            }
        }

        // Check env var for enabled state
        let enabled = std::env::var("BEACON_HOOKS_ENABLED")
            .map_or(true, |v| v == "1" || v.eq_ignore_ascii_case("true"));

        HooksConfig {
            enabled,
            path: None,
            auto_reply: vec![],
        }
    }

    /// Load a persona with priority: env override, Manifold, cache, embedded
    ///
    /// # Errors
    ///
    /// Returns error if persona cannot be loaded from any source
    fn load_persona_with_priority(persona_id: &str) -> Result<Persona> {
        // 1. BEACON_PERSONAS_DIR env var (dev override)
        if let Ok(dir) = std::env::var("BEACON_PERSONAS_DIR") {
            let path = PathBuf::from(&dir);
            if path.exists() {
                match Self::load_persona(&path, persona_id) {
                    Ok(persona) => {
                        tracing::info!(
                            persona_id,
                            path = %path.display(),
                            "loaded persona from BEACON_PERSONAS_DIR"
                        );
                        return Ok(persona);
                    }
                    Err(e) => {
                        tracing::warn!(
                            persona_id,
                            error = %e,
                            "BEACON_PERSONAS_DIR set but persona not found, continuing"
                        );
                    }
                }
            } else {
                tracing::warn!(
                    path = %dir,
                    "BEACON_PERSONAS_DIR set but directory does not exist"
                );
            }
        }

        // 2. Manifold fetch (cache on success)
        let manifold_url = std::env::var("MANIFOLD_URL")
            .unwrap_or_else(|_| "https://api.manifold.omni.dev".to_string());
        let manifold_namespace =
            std::env::var("MANIFOLD_NAMESPACE").unwrap_or_else(|_| "community".to_string());

        match Self::fetch_persona_from_manifold(&manifold_url, &manifold_namespace, persona_id) {
            Ok(persona) => {
                Self::cache_persona(persona_id, &persona);
                return Ok(persona);
            }
            Err(e) => {
                tracing::warn!(
                    persona_id,
                    error = %e,
                    "Manifold fetch failed, trying cache"
                );
            }
        }

        // 3. Local cache
        match Self::load_cached_persona(persona_id) {
            Ok(persona) => {
                tracing::info!(persona_id, "loaded persona from cache");
                return Ok(persona);
            }
            Err(e) => {
                tracing::debug!(
                    persona_id,
                    error = %e,
                    "no cached persona, trying embedded"
                );
            }
        }

        // 4. Embedded fallback
        Self::load_embedded_persona(persona_id)
    }

    /// Load a persona from file (JSON preferred, TOML fallback)
    fn load_persona(personas_dir: &std::path::Path, persona_id: &str) -> Result<Persona> {
        // Try JSON first (persona.json spec)
        let json_path = personas_dir.join(format!("{persona_id}.json"));
        if json_path.exists() {
            let content = std::fs::read_to_string(&json_path)?;
            let persona: Persona = serde_json::from_str(&content)
                .map_err(|e| Error::Config(format!("failed to parse {persona_id}.json: {e}")))?;
            tracing::debug!(path = %json_path.display(), "loaded persona from JSON");
            return Ok(persona);
        }

        // Fall back to TOML (legacy format)
        let toml_path = personas_dir.join(format!("{persona_id}.toml"));
        if toml_path.exists() {
            let content = std::fs::read_to_string(&toml_path)?;
            let persona: Persona = toml::from_str(&content)
                .map_err(|e| Error::Config(format!("failed to parse {persona_id}.toml: {e}")))?;
            tracing::warn!(
                path = %toml_path.display(),
                "loaded persona from legacy TOML format, consider migrating to JSON"
            );
            return Ok(persona);
        }

        Err(Error::PersonaNotFound(persona_id.to_string()))
    }

    /// Embedded default persona data for when no local files or Manifold are available
    const EMBEDDED_PERSONAS: &[(&str, &str)] = &[
        ("orin", include_str!("../../personas/orin.json")),
        ("microcap", include_str!("../../personas/microcap.json")),
    ];

    /// Load an embedded persona compiled into the binary
    ///
    /// # Errors
    ///
    /// Returns error if persona ID is not found in embedded data
    pub fn load_embedded_persona(persona_id: &str) -> Result<Persona> {
        Self::EMBEDDED_PERSONAS
            .iter()
            .find(|(id, _)| *id == persona_id)
            .and_then(|(_, json)| {
                let persona: Persona = serde_json::from_str(json).ok()?;
                tracing::info!(persona_id, "loaded persona from embedded data");
                Some(persona)
            })
            .ok_or_else(|| Error::PersonaNotFound(persona_id.to_string()))
    }

    /// Return the embedded persona array for enumeration
    #[must_use]
    pub const fn embedded_personas() -> &'static [(&'static str, &'static str)] {
        Self::EMBEDDED_PERSONAS
    }

    /// Write persona JSON to the cache directory
    fn cache_persona(persona_id: &str, persona: &Persona) {
        let cache_dir = persona_cache_dir();
        let path = cache_dir.join(format!("{persona_id}.json"));

        match serde_json::to_string_pretty(persona) {
            Ok(json) => {
                if let Err(e) = std::fs::write(&path, json) {
                    tracing::warn!(
                        path = %path.display(),
                        error = %e,
                        "failed to cache persona"
                    );
                } else {
                    tracing::debug!(path = %path.display(), "cached persona");
                }
            }
            Err(e) => {
                tracing::warn!(
                    persona_id,
                    error = %e,
                    "failed to serialize persona for cache"
                );
            }
        }
    }

    /// Load a persona from the cache directory
    fn load_cached_persona(persona_id: &str) -> Result<Persona> {
        let cache_dir = persona_cache_dir();
        Self::load_persona(&cache_dir, persona_id)
    }

    /// Fetch a persona from Manifold registry via web router
    ///
    /// Uses `spawn_blocking` to avoid dropping a `reqwest::blocking::Client`
    /// inside the async runtime, which causes a panic on shutdown
    fn fetch_persona_from_manifold(
        base_url: &str,
        namespace: &str,
        persona_id: &str,
    ) -> Result<Persona> {
        let url = format!(
            "{}/@{}/personas/{}",
            base_url.trim_end_matches('/'),
            namespace,
            persona_id
        );

        let persona_id_owned = persona_id.to_string();
        let namespace_owned = namespace.to_string();

        // Run on a dedicated OS thread so the blocking client's internal
        // runtime is created and dropped outside the async context
        std::thread::spawn(move || {
            let client = reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .map_err(|e| Error::Config(format!("failed to create HTTP client: {e}")))?;

            let response = client.get(&url).send().map_err(|e| {
                Error::Config(format!("failed to fetch persona from Manifold: {e}"))
            })?;

            if !response.status().is_success() {
                return Err(Error::Config(format!(
                    "persona '{}' not found in namespace '{}' ({})",
                    persona_id_owned,
                    namespace_owned,
                    response.status()
                )));
            }

            let content = response
                .text()
                .map_err(|e| Error::Config(format!("failed to read Manifold response: {e}")))?;

            let persona: Persona = serde_json::from_str(&content)
                .map_err(|e| Error::Config(format!("failed to parse persona JSON: {e}")))?;

            tracing::info!(
                persona_id = persona_id_owned,
                namespace = namespace_owned,
                "loaded persona from Manifold"
            );

            Ok(persona)
        })
        .join()
        .map_err(|_| Error::Config("persona fetch thread panicked".to_string()))?
    }
}

#[cfg(test)]
mod secret_value_tests {
    use super::{
        SyncConfig, env_or_file, file, non_blank, retired_auth_settings,
        set_telegram_webhook_secret, telegram_webhook_secret,
    };

    /// An env reader that knows only `vars`
    fn env_of(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect();
        move |name| {
            vars.iter()
                .find(|(var, _)| var == name)
                .map(|(_, value)| value.clone())
        }
    }

    /// A sign-in token whose subject is `sub` (unsigned: only the gateway
    /// reads it, to name its sync user, and the cloud checks the real one)
    fn token_for(sub: &str) -> String {
        use base64::Engine;
        let part = |json: String| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json);
        format!(
            "{}.{}.sig",
            part(r#"{"alg":"RS256"}"#.to_string()),
            part(format!(r#"{{"sub":"{sub}"}}"#))
        )
    }

    #[test]
    fn memory_sync_needs_a_token() {
        let off = SyncConfig::from_env(env_of(&[("BEACON_SYNC_API_URL", "https://api.example")]));
        assert!(off.is_none());
        let blank = SyncConfig::from_env(env_of(&[
            ("BEACON_SYNC_API_URL", "https://api.example"),
            ("BEACON_SYNC_TOKEN", "  "),
        ]));
        assert!(blank.is_none());
        assert!(SyncConfig::from_env(env_of(&[])).is_none());
    }

    #[test]
    fn the_sync_interval_is_at_least_a_second() {
        let token = token_for("user-7");
        let interval = |value: Option<&str>| {
            let mut vars = vec![
                ("BEACON_SYNC_API_URL", "https://api.example"),
                ("BEACON_SYNC_TOKEN", token.as_str()),
            ];
            if let Some(value) = value {
                vars.push(("BEACON_SYNC_INTERVAL", value));
            }
            SyncConfig::from_env(env_of(&vars)).unwrap().interval_secs
        };
        assert_eq!(interval(Some("0")), 1);
        assert_eq!(interval(Some(" 60 ")), 60);
        assert_eq!(interval(Some("soon")), 300);
        assert_eq!(interval(None), 300);
    }

    #[test]
    fn memory_sync_belongs_to_the_tokens_user_unless_one_is_named() {
        let token = token_for("user-7");
        let from_token = SyncConfig::from_env(env_of(&[
            ("BEACON_SYNC_API_URL", "https://api.example"),
            ("BEACON_SYNC_TOKEN", &token),
        ]))
        .unwrap();
        assert_eq!(from_token.user_id, "user-7");

        let named = SyncConfig::from_env(env_of(&[
            ("BEACON_SYNC_API_URL", "https://api.example"),
            ("BEACON_SYNC_TOKEN", &token),
            ("BEACON_SYNC_USER_ID", "telegram-42"),
        ]))
        .unwrap();
        assert_eq!(named.user_id, "telegram-42");

        // A token that names nobody, with no user given, leaves sync off
        let opaque = SyncConfig::from_env(env_of(&[
            ("BEACON_SYNC_API_URL", "https://api.example"),
            ("BEACON_SYNC_TOKEN", "not-a-jwt"),
        ]));
        assert!(opaque.is_none());
    }

    #[test]
    fn the_sync_token_never_shows_in_debug_output() {
        let token = token_for("user-7");
        let config = SyncConfig::from_env(env_of(&[
            ("BEACON_SYNC_API_URL", "https://api.example"),
            ("BEACON_SYNC_TOKEN", &token),
        ]))
        .unwrap();
        let shown = format!("{config:?}");
        assert!(!shown.contains(&token), "{shown}");
        assert!(shown.contains("<redacted>"), "{shown}");
    }

    #[test]
    fn retired_auth_settings_are_named_when_still_set() {
        let env = |name: &str| match name {
            "BEACON_AUTH_MODE" => Some("token".to_string()),
            "BEACON_AUTH_TOKEN" => Some("  ".to_string()),
            _ => None,
        };
        assert_eq!(
            retired_auth_settings(true, env),
            vec!["[auth] in config.toml", "BEACON_AUTH_MODE"]
        );
        assert!(retired_auth_settings(false, |_| None).is_empty());
    }

    #[test]
    fn a_config_file_auth_table_is_recognized_not_rejected() {
        let parsed: file::BeaconConfigFile =
            toml::from_str("[auth]\nmode = \"device_only\"\n").unwrap();
        assert!(parsed.retired_auth.is_some());
        let parsed: file::BeaconConfigFile = toml::from_str("").unwrap();
        assert!(parsed.retired_auth.is_none());
    }

    #[test]
    fn a_set_secret_is_kept_and_a_missing_one_is_made() {
        assert_eq!(telegram_webhook_secret(Some(" s3cret ")), "s3cret");
        let made = telegram_webhook_secret(None);
        assert_eq!(made.len(), 64);
        assert_ne!(made, telegram_webhook_secret(Some("")));
        assert_eq!(set_telegram_webhook_secret(Some("   ")), None);
        // A blank Twilio auth token or Feishu encrypt key counts as unset
        assert_eq!(non_blank(" \t"), None);
        assert_eq!(non_blank(" key ").as_deref(), Some("key"));
        assert_eq!(
            set_telegram_webhook_secret(Some(" s3cret\n")).as_deref(),
            Some("s3cret")
        );
    }

    #[test]
    fn a_blank_env_value_does_not_hide_the_config_file() {
        let file = Some("file-key".to_string());
        assert_eq!(
            env_or_file(Some("  ".to_string()), file.as_ref()).as_deref(),
            Some("file-key")
        );
        assert_eq!(
            env_or_file(Some(" env-key ".to_string()), file.as_ref()).as_deref(),
            Some("env-key")
        );
        assert_eq!(
            env_or_file(None, file.as_ref()).as_deref(),
            Some("file-key")
        );
        let blank = Some("\t".to_string());
        assert_eq!(env_or_file(Some(String::new()), blank.as_ref()), None);
        assert_eq!(env_or_file(None, None), None);
    }
}
