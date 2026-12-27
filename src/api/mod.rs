//! HTTP API server for beacon gateway

pub mod admin;
pub mod billing;
pub mod feedback;
pub use feedback::{FeedbackAnswer, FeedbackManager};
pub mod auth;
pub mod browser;
pub mod canvas;
pub mod conversations;
pub mod exposure;
pub mod health;
pub mod hooks;
pub mod jwt;
pub mod knowledge;
pub mod life_json;
pub mod managed;
pub mod nodes;
pub mod pairing;
pub mod personas;
pub mod plugins;
pub mod providers;
pub mod rate_limit;
pub mod skills;
pub mod turns;
pub mod usage;
pub mod voice;
pub mod webhooks;
pub mod websocket;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use synapse_client::SynapseClient;
use tokio::net::TcpListener;
use tokio::sync::{Mutex, RwLock, mpsc}; // Mutex still used for Canvas
use tower_http::services::{ServeDir, ServeFile};
use tower_http::trace::TraceLayer;

use crate::Result;
use crate::attachments::AttachmentProcessor;
use crate::canvas::Canvas;
use crate::channels::{TeamsChannel, TelegramAccountRegistry, TelegramChannel};
use crate::context::ContextConfig;
use crate::db::{
    DbPool, Indexer, MemoryRepo, SessionRepo, SkillRepo, TelegramGroupConfigRepo, UserRepo,
};
use crate::hooks::HookManager;
use crate::nodes::NodeRegistry;
use crate::security::PairingManager;
use crate::tools::ToolPolicy;

/// Information about the current LLM model
#[derive(Debug, Clone, serde::Serialize)]
pub struct ModelInfo {
    pub model_id: String,
    pub provider: String,
}

/// Dynamic persona state that can be updated at runtime
#[derive(Debug)]
pub struct ActivePersona {
    pub id: String,
    pub name: String,
    pub system_prompt: Option<String>,
}

/// A live web chat socket that scheduled results are pushed to
#[derive(Debug, Clone)]
pub struct PushTarget {
    /// Sends frames to the socket
    pub sender: mpsc::Sender<websocket::WsOutgoing>,
    /// The user the socket's turns run as
    pub user_id: String,
    /// The conversation the socket has open: the app's id, from its path
    pub conversation_id: String,
}

/// Shared registry of live web chat sockets, one per user (the latest)
pub type WsSenders = Arc<RwLock<HashMap<String, PushTarget>>>;

/// Shared state for API handlers
#[derive(Clone)]
pub struct ApiState {
    pub db: DbPool,
    pub api_key: Option<String>,
    pub persona_id: String,
    pub persona_name: String,
    pub persona_system_prompt: Option<String>,
    pub active_persona: Arc<RwLock<ActivePersona>>,
    pub persona_cache_dir: PathBuf,
    pub synapse: Option<Arc<SynapseClient>>,
    pub llm_model: String,
    pub llm_max_tokens: u32,
    pub system_prompt: String,
    pub telegram: Option<TelegramChannel>,
    pub teams: Option<TeamsChannel>,
    /// How the Teams and Google Chat webhooks check their senders
    pub webhook_auth: webhooks::WebhookAuth,
    pub session_repo: SessionRepo,
    pub user_repo: UserRepo,
    pub memory_repo: MemoryRepo,
    /// Conversation indexer for post-turn memory extraction. Its model calls
    /// run on the turn's memory AI client (see `api::memory`)
    pub indexer: Option<Arc<Indexer>>,
    pub skill_repo: SkillRepo,
    pub tool_policy: Arc<ToolPolicy>,
    pub manifold_url: String,
    pub stt_model: String,
    pub tts_model: String,
    pub tts_voice: String,
    pub tts_speed: f64,
    pub model_info: Option<ModelInfo>,
    pub browser: browser::SharedBrowser,
    pub canvas: Arc<Mutex<Canvas>>,
    pub node_registry: nodes::SharedNodeRegistry,
    pub plugin_manager: plugins::SharedPluginManager,
    pub key_resolver: Option<Arc<crate::providers::KeyResolver>>,
    pub key_provisioner: Option<Arc<crate::providers::KeyProvisioner>>,
    pub local_key_store: Option<crate::providers::LocalKeyStore>,
    /// LLM providers whose key the gateway's config has (env or `config.toml`)
    pub config_providers: Vec<String>,
    pub jwt_cache: Option<Arc<jwt::JwksCache>>,
    pub persona_knowledge: Vec<crate::persona::KnowledgeChunk>,
    pub max_context_tokens: usize,
    pub knowledge_cache_dir: PathBuf,
    pub cloud_mode: bool,
    /// Browser origins that may call the API and open its sockets, `None`
    /// for the defaults (see [`exposure`])
    pub cors_origins: Option<Vec<String>>,
    /// Host names a loopback gateway answers besides its loopback names,
    /// and under which a same-origin page is trusted (see [`exposure`])
    pub allowed_hosts: Vec<String>,
    pub rate_limiter: Option<rate_limit::SharedLimiter>,
    /// Active WebSocket senders keyed by user ID, for proactive `ws_push` delivery
    pub ws_senders: Option<WsSenders>,
    /// Tells every open chat socket of a deleted account to close
    pub account_closures: websocket::AccountClosures,
    /// Chat replies running or waiting to be picked up, whichever socket
    /// asked for them
    pub chat_turns: turns::ChatTurns,
    /// Aether billing state for entitlement checks and plan tier lookups
    pub billing_state: Option<crate::billing::BillingState>,
    /// Skills system configuration
    pub skills_config: crate::config::SkillsConfig,
    /// Agent-level skill filter
    pub skill_filter: crate::skills::SkillFilter,
    /// Whether voice input/output is enabled (for config-based eligibility)
    pub voice_enabled: bool,
    /// Hook manager for pre/post message processing
    pub hook_manager: Option<Arc<HookManager>>,
    /// DM security pairing manager
    pub pairing_manager: Option<Arc<PairingManager>>,
    /// Attachment processor for vision/audio analysis
    pub attachment_processor: Option<Arc<AttachmentProcessor>>,
    /// Telegram update dedup cache
    pub telegram_dedup: Arc<std::sync::Mutex<crate::channels::UpdateDedup>>,
    /// Telegram-specific configuration (mention gating, reaction config)
    pub telegram_config: Option<crate::config::TelegramConfig>,
    /// Per-group Telegram configuration overrides
    pub telegram_group_repo: TelegramGroupConfigRepo,
    /// Built-in cron tools for scheduling via Vortex
    pub cron_tools: Option<Arc<crate::tools::BuiltinCronTools>>,
    /// Session compactor for long conversations
    pub session_compactor: Option<Arc<crate::context::SessionCompactor>>,
    /// Multi-account Telegram registry
    pub telegram_registry: Option<TelegramAccountRegistry>,
    /// Optional query condenser for LLM-based retrieval query rewriting
    pub condenser: Option<Arc<dyn agent_core::knowledge::QueryCondenser>>,
    /// Optional reranker for cross-encoder reranking
    pub reranker: Option<Arc<dyn agent_core::knowledge::Reranker>>,
    /// Direct MCP server manager
    pub mcp_manager: Option<Arc<crate::mcp::McpServerManager>>,
    /// Each configured agent's persona, skills and MCP servers
    pub agent_scopes: Arc<crate::agent::AgentScopes>,
    /// Container sandbox configuration for shell execution isolation
    pub sandbox_config: Option<crate::tools::SandboxConfig>,
    /// Local usage tracking repository
    pub usage_repo: Option<crate::db::UsageRepo>,
    /// Harness adapter registry
    pub adapter_registry: Arc<crate::agent::AdapterRegistry>,
    /// Harness session persistence
    pub harness_session_repo: crate::agent::HarnessSessionRepo,
}

impl ApiState {
    /// Build the system prompt with current enabled skills loaded from the database
    ///
    /// Uses budget-aware inclusion with per-user scoping.
    /// Falls back to the static `system_prompt` when no skills are installed.
    #[must_use]
    pub async fn system_prompt_with_skills(&self, user_id: Option<&str>) -> String {
        self.system_prompt_for_persona(
            user_id,
            &self.persona_name,
            self.persona_system_prompt.as_deref(),
        )
        .await
    }

    /// Build the system prompt for a specific persona with current enabled skills
    ///
    /// Chat resolves the persona per message (the one the user picked), so the
    /// identity section must come from that persona rather than the one the
    /// gateway booted with
    #[must_use]
    pub async fn system_prompt_for_persona(
        &self,
        user_id: Option<&str>,
        persona_name: &str,
        persona_prompt: Option<&str>,
    ) -> String {
        let all_skills = self
            .skill_repo
            .list_enabled_for_user(user_id)
            .await
            .unwrap_or_default();

        // Apply agent-level skill filter
        let skills: Vec<crate::skills::InstalledSkill> = all_skills
            .into_iter()
            .filter(|s| self.skill_filter.allows(&s.skill.metadata.name))
            .collect();

        // The static boot prompt only matches the boot persona
        let is_boot_persona = persona_name == self.persona_name
            && persona_prompt == self.persona_system_prompt.as_deref();
        if skills.is_empty() && is_boot_persona {
            return self.system_prompt.clone();
        }
        let budget = crate::prompt::PromptBudget {
            max_skills: self.skills_config.max_skills_in_prompt,
            max_chars: self.skills_config.max_skills_prompt_chars,
            voice_enabled: self.voice_enabled,
        };
        crate::prompt::build_system_prompt_with_budget(
            persona_name,
            persona_prompt.unwrap_or_default(),
            &skills,
            &budget,
        )
    }
}

/// Configuration for building an API server
pub struct ApiServerBuilder {
    db: DbPool,
    api_key: Option<String>,
    persona_id: String,
    persona_name: String,
    persona_system_prompt: Option<String>,
    persona_cache_dir: PathBuf,
    port: u16,
    synapse: Option<Arc<SynapseClient>>,
    llm_model: String,
    llm_max_tokens: u32,
    system_prompt: String,
    telegram: Option<TelegramChannel>,
    teams: Option<TeamsChannel>,
    webhook_auth: webhooks::WebhookAuth,
    tool_policy: Arc<ToolPolicy>,
    manifold_url: Option<String>,
    static_dir: Option<PathBuf>,
    host: Option<String>,
    cors_origins: Option<Vec<String>>,
    allowed_hosts: Vec<String>,
    stt_model: String,
    tts_model: String,
    tts_voice: String,
    tts_speed: f64,
    model_info: Option<ModelInfo>,
    key_resolver: Option<Arc<crate::providers::KeyResolver>>,
    key_provisioner: Option<Arc<crate::providers::KeyProvisioner>>,
    local_key_store: Option<crate::providers::LocalKeyStore>,
    config_providers: Vec<String>,
    jwt_cache: Option<Arc<jwt::JwksCache>>,
    persona_knowledge: Vec<crate::persona::KnowledgeChunk>,
    max_context_tokens: usize,
    knowledge_cache_dir: Option<PathBuf>,
    plugin_manager: Option<plugins::SharedPluginManager>,
    cloud_mode: bool,
    billing_state: Option<crate::billing::BillingState>,
    skills_config: crate::config::SkillsConfig,
    voice_enabled: bool,
    hook_manager: Option<Arc<HookManager>>,
    pairing_manager: Option<Arc<PairingManager>>,
    attachment_processor: Option<Arc<AttachmentProcessor>>,
    telegram_config: Option<crate::config::TelegramConfig>,
    cron_tools: Option<Arc<crate::tools::BuiltinCronTools>>,
    session_compactor: Option<Arc<crate::context::SessionCompactor>>,
    telegram_registry: Option<TelegramAccountRegistry>,
    condenser: Option<Arc<dyn agent_core::knowledge::QueryCondenser>>,
    reranker: Option<Arc<dyn agent_core::knowledge::Reranker>>,
    mcp_manager: Option<Arc<crate::mcp::McpServerManager>>,
    agent_scopes: Option<Arc<crate::agent::AgentScopes>>,
    sandbox_config: Option<crate::tools::SandboxConfig>,
    adapter_registry: Arc<crate::agent::AdapterRegistry>,
    harness_session_repo: Option<crate::agent::HarnessSessionRepo>,
}

impl ApiServerBuilder {
    /// Create a new API server builder
    #[must_use]
    pub fn new(
        db: DbPool,
        persona_id: String,
        persona_name: String,
        persona_system_prompt: Option<String>,
        persona_cache_dir: PathBuf,
        port: u16,
        tool_policy: Arc<ToolPolicy>,
    ) -> Self {
        Self {
            db,
            api_key: None,
            persona_id,
            persona_name,
            persona_system_prompt,
            persona_cache_dir,
            port,
            synapse: None,
            llm_model: crate::daemon::DEFAULT_MODEL.to_string(),
            llm_max_tokens: 1024,
            system_prompt: String::new(),
            telegram: None,
            teams: None,
            webhook_auth: webhooks::WebhookAuth::default(),
            tool_policy,
            manifold_url: None,
            static_dir: None,
            host: None,
            cors_origins: None,
            allowed_hosts: Vec::new(),
            stt_model: "whisper-1".to_string(),
            tts_model: "tts-1".to_string(),
            tts_voice: "alloy".to_string(),
            tts_speed: 1.0,
            model_info: None,
            key_resolver: None,
            key_provisioner: None,
            local_key_store: None,
            config_providers: Vec::new(),
            jwt_cache: None,
            persona_knowledge: Vec::new(),
            max_context_tokens: 8000,
            knowledge_cache_dir: None,
            plugin_manager: None,
            cloud_mode: false,
            billing_state: None,
            skills_config: crate::config::SkillsConfig::default(),
            voice_enabled: false,
            hook_manager: None,
            pairing_manager: None,
            attachment_processor: None,
            telegram_config: None,
            cron_tools: None,
            session_compactor: None,
            telegram_registry: None,
            condenser: None,
            reranker: None,
            mcp_manager: None,
            agent_scopes: None,
            sandbox_config: None,
            adapter_registry: Arc::new(crate::agent::AdapterRegistry::new()),
            harness_session_repo: None,
        }
    }

    /// Set the container sandbox configuration
    #[must_use]
    pub fn sandbox_config(mut self, config: Option<crate::tools::SandboxConfig>) -> Self {
        self.sandbox_config = config;
        self
    }

    /// Set the harness adapter registry and session repo
    #[must_use]
    pub fn harness(
        mut self,
        adapter_registry: Arc<crate::agent::AdapterRegistry>,
        harness_session_repo: crate::agent::HarnessSessionRepo,
    ) -> Self {
        self.adapter_registry = adapter_registry;
        self.harness_session_repo = Some(harness_session_repo);
        self
    }

    /// Set the API key for admin endpoints
    #[must_use]
    pub fn api_key(mut self, key: Option<String>) -> Self {
        // A blank key counts as unset
        self.api_key = key.filter(|key| !key.trim().is_empty());
        self
    }

    /// Set the Synapse client for chat
    #[must_use]
    pub fn synapse(mut self, client: Arc<SynapseClient>) -> Self {
        self.synapse = Some(client);
        self
    }

    /// Set the LLM model identifier
    #[must_use]
    pub fn llm_model(mut self, model: String) -> Self {
        self.llm_model = model;
        self
    }

    /// Set the max tokens for LLM responses
    #[must_use]
    pub const fn llm_max_tokens(mut self, tokens: u32) -> Self {
        self.llm_max_tokens = tokens;
        self
    }

    /// Set the system prompt for chat
    #[must_use]
    pub fn system_prompt(mut self, prompt: String) -> Self {
        self.system_prompt = prompt;
        self
    }

    /// Set the Telegram channel
    #[must_use]
    pub fn telegram(mut self, channel: TelegramChannel) -> Self {
        self.telegram = Some(channel);
        self
    }

    /// Set the Teams channel
    #[must_use]
    pub fn teams(mut self, channel: TeamsChannel) -> Self {
        self.teams = Some(channel);
        self
    }

    /// Set how the Teams and Google Chat webhooks check their senders
    #[must_use]
    pub fn webhook_auth(mut self, auth: webhooks::WebhookAuth) -> Self {
        self.webhook_auth = auth;
        self
    }

    /// Set the Manifold URL
    #[must_use]
    pub fn manifold_url(mut self, url: Option<String>) -> Self {
        self.manifold_url = url;
        self
    }

    /// Set the static files directory for serving the web UI
    #[must_use]
    pub fn static_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.static_dir = dir;
        self
    }

    /// Set the address to listen on; `None` picks one from how the gateway
    /// is secured ([`exposure::listen_host`])
    #[must_use]
    pub fn host(mut self, host: Option<String>) -> Self {
        self.host = host;
        self
    }

    /// Set the browser origins allowed cross-origin; `None` is the default
    /// set ([`exposure::DEFAULT_ORIGINS`] and localhost)
    #[must_use]
    pub fn cors_origins(mut self, origins: Option<Vec<String>>) -> Self {
        self.cors_origins = origins;
        self
    }

    /// Set the host names a loopback gateway answers besides its own
    /// loopback names (see [`exposure::allowed_hosts`])
    #[must_use]
    pub fn allowed_hosts(mut self, hosts: Vec<String>) -> Self {
        self.allowed_hosts = hosts;
        self
    }

    /// Set voice configuration from `VoiceConfig`
    #[must_use]
    pub fn voice_config(mut self, config: &crate::config::VoiceConfig) -> Self {
        self.stt_model.clone_from(&config.stt_model);
        self.tts_model.clone_from(&config.tts_model);
        self.tts_voice.clone_from(&config.tts_voice);
        self.tts_speed = config.tts_speed;
        self.voice_enabled = config.enabled;
        self
    }

    /// Set the model info
    #[must_use]
    pub fn model_info(mut self, info: ModelInfo) -> Self {
        self.model_info = Some(info);
        self
    }

    /// Set the key resolver for BYOK
    #[must_use]
    pub fn key_resolver(mut self, resolver: Arc<crate::providers::KeyResolver>) -> Self {
        self.key_resolver = Some(resolver);
        self
    }

    /// Set the key provisioner for auto-provisioning managed keys
    #[must_use]
    pub fn key_provisioner(mut self, provisioner: Arc<crate::providers::KeyProvisioner>) -> Self {
        self.key_provisioner = Some(provisioner);
        self
    }

    /// Set a local key store for self-hosted deployments
    #[must_use]
    pub fn local_key_store(mut self, store: crate::providers::LocalKeyStore) -> Self {
        self.local_key_store = Some(store);
        self
    }

    /// Note which LLM providers have a key in the gateway's config, so the
    /// providers list reports them as configured
    #[must_use]
    pub fn config_provider_keys(mut self, keys: &crate::config::ApiKeys) -> Self {
        self.config_providers = providers::config_providers(keys);
        self
    }

    /// Set the JWT cache for Gatekeeper token validation
    #[must_use]
    pub fn jwt_cache(mut self, cache: Arc<jwt::JwksCache>) -> Self {
        self.jwt_cache = Some(cache);
        self
    }

    /// Set persona knowledge chunks for context injection
    #[must_use]
    pub fn persona_knowledge(mut self, chunks: Vec<crate::persona::KnowledgeChunk>) -> Self {
        self.persona_knowledge = chunks;
        self
    }

    /// Set maximum context tokens from persona config
    #[must_use]
    pub const fn max_context_tokens(mut self, tokens: usize) -> Self {
        self.max_context_tokens = tokens;
        self
    }

    /// Set the knowledge pack cache directory
    #[must_use]
    pub fn knowledge_cache_dir(mut self, dir: PathBuf) -> Self {
        self.knowledge_cache_dir = Some(dir);
        self
    }

    /// Enable cloud mode (requires JWT, enables rate limiting)
    #[must_use]
    pub const fn cloud_mode(mut self, enabled: bool) -> Self {
        self.cloud_mode = enabled;
        self
    }

    /// Set a pre-built plugin manager (shared with daemon)
    #[must_use]
    pub fn plugin_manager(mut self, pm: plugins::SharedPluginManager) -> Self {
        self.plugin_manager = Some(pm);
        self
    }

    /// Override the billing state (used in tests to inject a pre-configured state)
    #[must_use]
    pub fn billing_state(mut self, state: crate::billing::BillingState) -> Self {
        self.billing_state = Some(state);
        self
    }

    /// Set the skills configuration
    #[must_use]
    pub fn skills_config(mut self, config: crate::config::SkillsConfig) -> Self {
        self.skills_config = config;
        self
    }

    /// Set the hook manager for pre/post message processing
    #[must_use]
    pub fn hook_manager(mut self, manager: Arc<HookManager>) -> Self {
        self.hook_manager = Some(manager);
        self
    }

    /// Set the pairing manager for DM security
    #[must_use]
    pub fn pairing_manager(mut self, manager: Arc<PairingManager>) -> Self {
        self.pairing_manager = Some(manager);
        self
    }

    /// Set the attachment processor for vision/audio analysis
    #[must_use]
    pub fn attachment_processor(mut self, processor: Arc<AttachmentProcessor>) -> Self {
        self.attachment_processor = Some(processor);
        self
    }

    /// Set Telegram-specific configuration
    #[must_use]
    pub fn telegram_config(mut self, config: crate::config::TelegramConfig) -> Self {
        self.telegram_config = Some(config);
        self
    }

    /// Set built-in cron tools for scheduling via Vortex
    #[must_use]
    pub fn cron_tools(mut self, tools: Arc<crate::tools::BuiltinCronTools>) -> Self {
        self.cron_tools = Some(tools);
        self
    }

    /// Set the session compactor for long conversations
    #[must_use]
    pub fn session_compactor(mut self, compactor: Arc<crate::context::SessionCompactor>) -> Self {
        self.session_compactor = Some(compactor);
        self
    }

    /// Set the multi-account Telegram registry
    #[must_use]
    pub fn telegram_registry(mut self, registry: TelegramAccountRegistry) -> Self {
        self.telegram_registry = Some(registry);
        self
    }

    /// Set the query condenser for LLM-based retrieval query rewriting
    #[must_use]
    pub fn condenser(mut self, condenser: Arc<dyn agent_core::knowledge::QueryCondenser>) -> Self {
        self.condenser = Some(condenser);
        self
    }

    /// Set the reranker for cross-encoder reranking
    #[must_use]
    pub fn reranker(mut self, reranker: Arc<dyn agent_core::knowledge::Reranker>) -> Self {
        self.reranker = Some(reranker);
        self
    }

    /// Set the MCP server manager
    #[must_use]
    pub fn mcp_manager(mut self, manager: Arc<crate::mcp::McpServerManager>) -> Self {
        self.mcp_manager = Some(manager);
        self
    }

    /// Set each configured agent's scopes, for scheduled agent runs
    #[must_use]
    pub fn agent_scopes(mut self, scopes: Arc<crate::agent::AgentScopes>) -> Self {
        self.agent_scopes = Some(scopes);
        self
    }

    /// Build the API server
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn build(self) -> ApiServer {
        let session_repo = SessionRepo::new(self.db.clone());
        let user_repo = UserRepo::new(self.db.clone());
        let memory_repo = MemoryRepo::new(self.db.clone());
        let skill_repo = SkillRepo::new(self.db.clone());
        let telegram_group_repo = TelegramGroupConfigRepo::new(self.db.clone());
        let usage_repo = crate::db::UsageRepo::new(self.db.clone());

        // Memory AI (embeddings, fact extraction, query condensing) runs per
        // turn through the Synapse gateway on the user's client, never on a
        // provider key held by the server
        let indexer = Some(Arc::new(Indexer::new(memory_repo.clone())));
        let condenser = self.condenser;
        let manifold_url = self
            .manifold_url
            .unwrap_or_else(|| "https://api.manifold.omni.dev".to_string());

        let browser = browser::default_browser();
        let canvas = Arc::new(Mutex::new(Canvas::new()));
        let node_registry = Arc::new(Mutex::new(NodeRegistry::new()));
        let plugin_manager = self.plugin_manager.unwrap_or_else(|| {
            let mut pm = crate::plugins::PluginManager::new();
            let dirs = crate::plugins::default_plugin_dirs();
            let loaded = pm.load_all(&dirs);
            if !loaded.is_empty() {
                tracing::info!(count = loaded.len(), plugins = ?loaded, "loaded plugins");
            }
            Arc::new(Mutex::new(pm))
        });

        let active_persona = Arc::new(RwLock::new(ActivePersona {
            id: self.persona_id.clone(),
            name: self.persona_name.clone(),
            system_prompt: self.persona_system_prompt.clone(),
        }));

        let rate_limiter = if self.cloud_mode {
            Some(rate_limit::create_limiter(
                rate_limit::RateLimitConfig::from_lookup(|name| std::env::var(name).ok()),
            ))
        } else {
            None
        };

        let billing_state = if self.cloud_mode {
            crate::billing::BillingState::from_env()
                .unwrap_or_else(|e| {
                    tracing::error!(error = %e, "billing initialization failed, running without billing");
                    None
                })
                .map(|billing| {
                    billing
                        .with_workspace_store(crate::db::BillingWorkspaceRepo::new(
                            self.db.clone(),
                        ))
                        .with_refund_budget(crate::db::RefundBudgetRepo::new(self.db.clone()))
                })
        } else {
            None
        };

        // Offer the card-verified free AI credits in replies only while live
        if let Some(billing) = &billing_state {
            crate::billing::card_offer::spawn_refresh(billing.base_url());
        }

        let db_for_harness = self.db.clone();
        let state = Arc::new(ApiState {
            db: self.db,
            api_key: self.api_key,
            persona_id: self.persona_id,
            persona_name: self.persona_name,
            persona_system_prompt: self.persona_system_prompt,
            active_persona,
            persona_cache_dir: self.persona_cache_dir,
            synapse: self.synapse,
            llm_model: self.llm_model,
            llm_max_tokens: self.llm_max_tokens,
            system_prompt: self.system_prompt,
            telegram: self.telegram,
            teams: self.teams,
            webhook_auth: self.webhook_auth,
            session_repo,
            user_repo,
            memory_repo,
            indexer,
            skill_repo,
            tool_policy: self.tool_policy,
            manifold_url,
            stt_model: self.stt_model,
            tts_model: self.tts_model,
            tts_voice: self.tts_voice,
            tts_speed: self.tts_speed,
            model_info: self.model_info,
            browser,
            canvas,
            node_registry,
            plugin_manager,
            key_resolver: self.key_resolver,
            key_provisioner: self.key_provisioner,
            local_key_store: self.local_key_store,
            config_providers: self.config_providers,
            jwt_cache: self.jwt_cache,
            persona_knowledge: self.persona_knowledge,
            max_context_tokens: self.max_context_tokens,
            knowledge_cache_dir: self
                .knowledge_cache_dir
                .unwrap_or_else(|| PathBuf::from(".cache/omni/knowledge")),
            cloud_mode: self.cloud_mode,
            cors_origins: self.cors_origins,
            allowed_hosts: self.allowed_hosts,
            rate_limiter,
            ws_senders: Some(Arc::new(RwLock::new(HashMap::new()))),
            account_closures: websocket::AccountClosures::default(),
            chat_turns: turns::ChatTurns::default(),
            billing_state,
            skill_filter: self.skills_config.skill_filter.clone(),
            voice_enabled: self.voice_enabled,
            skills_config: self.skills_config,
            hook_manager: self.hook_manager,
            pairing_manager: self.pairing_manager,
            attachment_processor: self.attachment_processor,
            telegram_dedup: Arc::new(std::sync::Mutex::new(
                crate::channels::UpdateDedup::default(),
            )),
            telegram_config: self.telegram_config,
            telegram_group_repo,
            cron_tools: self.cron_tools,
            session_compactor: self.session_compactor,
            telegram_registry: self.telegram_registry,
            condenser,
            reranker: self.reranker,
            mcp_manager: self.mcp_manager,
            agent_scopes: self.agent_scopes.unwrap_or_default(),
            sandbox_config: self.sandbox_config,
            usage_repo: Some(usage_repo),
            adapter_registry: self.adapter_registry,
            harness_session_repo: self
                .harness_session_repo
                .unwrap_or_else(|| crate::agent::HarnessSessionRepo::new(db_for_harness)),
        });

        ApiServer {
            state,
            port: self.port,
            static_dir: self.static_dir,
            host: self.host,
        }
    }
}

/// API server
pub struct ApiServer {
    state: Arc<ApiState>,
    port: u16,
    static_dir: Option<PathBuf>,
    host: Option<String>,
}

impl ApiServer {
    /// The shared state the server runs on
    #[must_use]
    pub fn state(&self) -> Arc<ApiState> {
        Arc::clone(&self.state)
    }

    /// Build context configuration
    #[must_use]
    pub fn context_config(
        persona_id: &str,
        persona_system_prompt: Option<String>,
    ) -> ContextConfig {
        ContextConfig {
            max_messages: 20,
            max_tokens: 4000,
            persona_id: persona_id.to_string(),
            max_memories: 10,
            persona_system_prompt,
        }
    }

    /// Put `router` behind the operator API key in every mode: these routes
    /// control the host or see every user's data
    fn operator_only(&self, router: Router) -> Router {
        router.route_layer(axum::middleware::from_fn_with_state(
            self.state.clone(),
            auth::require_operator_key,
        ))
    }

    /// Build the router with all routes
    fn router(&self) -> Router {
        let mut router = Router::new()
            .nest("/api/admin", admin::router(self.state.clone()))
            .nest(
                "/api/canvas",
                self.operator_only(canvas::api::router(self.state.canvas.clone())),
            )
            .nest("/api/providers", providers::router(self.state.clone()))
            .nest("/api/knowledge", knowledge::router(self.state.clone()))
            .nest("/api/memories", life_json::router(self.state.clone()))
            .nest("/api/skills", skills::router(self.state.clone()))
            .nest(
                "/api/personas/marketplace",
                personas::router(self.state.clone()),
            )
            .nest("/api/voice", voice::router(self.state.clone()))
            .nest(
                "/api/hooks",
                self.operator_only(hooks::router(self.state.clone())),
            )
            .nest("/api/webhooks", webhooks::router(self.state.clone()))
            .nest(
                "/api/conversations",
                conversations::router(self.state.clone()),
            )
            .nest(
                "/api/browser",
                self.operator_only(browser::router(self.state.browser.clone())),
            )
            .nest(
                "/api/nodes",
                self.operator_only(nodes::router(self.state.node_registry.clone())),
            )
            .nest(
                "/api/plugins",
                self.operator_only(plugins::router(self.state.plugin_manager.clone())),
            )
            .nest("/api/billing", billing::router(self.state.clone()))
            .nest("/api", usage::router(self.state.clone()))
            .nest("/ws", websocket::router(self.state.clone()))
            // The app connects as a node from a browser socket, which cannot
            // send the key in a header, so a keyed gateway takes it in the
            // first frame instead
            .nest(
                "/ws",
                nodes::ws_router(
                    self.state.node_registry.clone(),
                    self.state.cors_origins.clone(),
                    self.state.allowed_hosts.clone(),
                    self.state
                        .api_key
                        .clone()
                        .filter(|_| !self.state.cloud_mode),
                ),
            )
            .nest(
                "/ws/canvas",
                self.operator_only(canvas::router(self.state.canvas.clone())),
            )
            .merge(health::router())
            .merge(health::ready_router(self.state.clone()));

        // Serve static files if configured
        if let Some(static_dir) = &self.static_dir {
            let index_file = static_dir.join("index.html");
            let serve_dir =
                ServeDir::new(static_dir).not_found_service(ServeFile::new(&index_file));

            router = router.fallback_service(serve_dir);
            tracing::info!(path = %static_dir.display(), "serving static files");
        }

        // Keyed gateway guard: a self-hosted gateway with a key needs it on
        // every route but health, webhooks and static files (no-op in cloud
        // mode and without a key)
        let router = router.layer(axum::middleware::from_fn_with_state(
            self.state.clone(),
            auth::keyed_gateway_guard,
        ));

        // Cloud route guard: fail closed on every route a multi-user gateway
        // must not expose (no-op when self-hosted)
        let router = router.layer(axum::middleware::from_fn_with_state(
            self.state.clone(),
            auth::cloud_route_guard,
        ));

        // Billing: entitlement enforcement (cloud mode only, when Aether is configured)
        let router = if let (Some(billing_state), Some(jwt_cache)) = (
            self.state.billing_state.clone(),
            self.state.jwt_cache.clone(),
        ) {
            router.layer(axum::middleware::from_fn(move |req, next| {
                let billing = billing_state.clone();
                let jc = jwt_cache.clone();
                async move {
                    crate::billing::middleware::billing_middleware(billing, jc, req, next).await
                }
            }))
        } else {
            router
        };

        // Rate limiting (cloud mode only)
        let router = router.layer(axum::middleware::from_fn_with_state(
            self.state.clone(),
            rate_limit::rate_limit_middleware,
        ));

        self.browser_guards(router)
            .layer(TraceLayer::new_for_http())
    }

    /// Wrap `router` in the checks that limit what a page in a browser can
    /// do (see [`exposure`]): origin, host name on loopback, and CORS
    fn browser_guards(&self, router: Router) -> Router {
        // A page on another site may not change anything, even with a
        // request CORS lets through unasked
        let policy = exposure::OriginPolicy {
            origins: self.state.cors_origins.clone(),
            hosts: self.state.allowed_hosts.clone(),
        };
        let router = router.layer(axum::middleware::from_fn_with_state(
            Arc::new(policy),
            exposure::origin_guard,
        ));

        // On loopback, answer only the gateway's own names, so a page cannot
        // reach it through a domain name rebound to 127.0.0.1
        let listen = self.listen_host();
        let router = if exposure::is_loopback(&listen) {
            router.layer(axum::middleware::from_fn_with_state(
                Arc::new(exposure::HostWhitelist::new(
                    &listen,
                    &self.state.allowed_hosts,
                )),
                exposure::loopback_host_guard,
            ))
        } else {
            router
        };

        // Cross-origin requests only from the app's origins, so a page on
        // another site cannot read the API's answers (the sockets check the
        // origin on upgrade)
        router.layer(exposure::cors_layer(self.state.cors_origins.clone()))
    }

    /// Whether the gateway checks who is calling
    ///
    /// It does with an API key (which the keyed gateway guard requires
    /// everywhere) or in cloud mode. Sign-in tokens are only required in
    /// cloud mode, so a JWKS cache alone guards nothing
    fn guarded(&self) -> bool {
        self.state.cloud_mode || self.state.api_key.is_some()
    }

    /// The host the API listens on (see [`exposure::listen_host`])
    #[must_use]
    pub fn listen_host(&self) -> String {
        exposure::listen_host(self.host.as_deref(), self.guarded())
    }

    /// Run the API server
    ///
    /// # Errors
    ///
    /// Returns error if server fails to bind or run
    pub async fn run(self) -> Result<()> {
        if self.state.cloud_mode {
            tracing::info!("cloud mode enabled: JWT required, rate limiting active");
            if self.state.synapse.is_none() {
                tracing::error!(
                    "cloud mode enabled but no Synapse configured - users without BYOK keys will get errors"
                );
            }
        }

        let host = self.listen_host();
        if exposure::exposed_unguarded(&host, self.guarded()) {
            tracing::warn!(
                host = %host,
                "API listens beyond this machine with no API key: anyone who can reach it \
                 can use this gateway. Only do this on a network you trust"
            );
        }
        let addr = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]:{}", self.port)
        } else {
            format!("{host}:{}", self.port)
        };
        let listener = TcpListener::bind(&addr)
            .await
            .map_err(|e| crate::Error::Config(format!("failed to bind API server: {e}")))?;

        tracing::info!(%addr, "API server listening");

        // The node socket caps connections per remote address
        let app = self
            .router()
            .into_make_service_with_connect_info::<std::net::SocketAddr>();
        axum::serve(listener, app)
            .await
            .map_err(|e| crate::Error::Config(format!("API server error: {e}")))?;

        Ok(())
    }

    /// Run the API server in a background task
    #[must_use]
    pub fn spawn(self) -> tokio::task::JoinHandle<Result<()>> {
        tokio::spawn(async move { self.run().await })
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    use super::*;

    /// Operator routes, as `(method, path)`, one per router
    const OPERATOR_ROUTES: &[(&str, &str)] = &[
        ("GET", "/api/admin/sessions"),
        ("GET", "/api/knowledge/packs"),
        ("GET", "/api/usage"),
        ("GET", "/api/plugins"),
        ("POST", "/api/hooks/emit"),
        ("GET", "/api/canvas"),
        ("POST", "/api/canvas/clear"),
        ("GET", "/api/browser/status"),
        ("GET", "/api/nodes"),
        ("GET", "/ws/canvas"),
        ("GET", "/api/skills/snapshot"),
        ("POST", "/api/skills/snapshot"),
        ("POST", "/api/skills/install/local"),
        ("POST", "/api/skills/some-skill/install-deps"),
    ];

    /// The server's own router, self-hosted, with the operator key `api_key`
    async fn server_router(api_key: Option<&str>) -> Router {
        builder(api_key).await.build().router()
    }

    /// A builder for the server, with the operator key `api_key`
    async fn builder(api_key: Option<&str>) -> ApiServerBuilder {
        let db = crate::db::init_memory().await.unwrap();
        let tool_policy = Arc::new(ToolPolicy::new(&crate::tools::ToolPolicyConfig::default()));
        ApiServerBuilder::new(
            db,
            "orin".to_string(),
            "Orin".to_string(),
            None,
            std::env::temp_dir().join("beacon-operator-route-test"),
            0,
            tool_policy,
        )
        .api_key(api_key.map(str::to_string))
        .plugin_manager(Arc::new(Mutex::new(crate::plugins::PluginManager::new())))
    }

    /// The issuer the test sign-in tokens come from
    const TEST_ISSUER: &str = "https://identity.example.com";

    /// A sign-in token for `sub` that [`jwt::JwksCache::with_test_key`] accepts
    fn signed_in_token(sub: &str) -> String {
        let exp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 600;
        jsonwebtoken::encode(
            &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
            &serde_json::json!({
                "sub": sub,
                "exp": exp,
                "iss": TEST_ISSUER,
                "aud": jwt::DEFAULT_JWT_AUDIENCE,
            }),
            &jsonwebtoken::EncodingKey::from_secret(jwt::TEST_SECRET),
        )
        .unwrap()
    }

    async fn status(router: &Router, method: &str, path: &str, key: Option<&str>) -> StatusCode {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json");
        if let Some(key) = key {
            request = request.header("authorization", format!("Bearer {key}"));
        }
        router
            .clone()
            .oneshot(request.body(Body::from("{}")).unwrap())
            .await
            .unwrap()
            .status()
    }

    fn refused(status: StatusCode) -> bool {
        matches!(status, StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED)
    }

    #[tokio::test]
    async fn operator_routes_are_refused_without_a_configured_key() {
        let router = server_router(None).await;
        for (method, path) in OPERATOR_ROUTES {
            assert_eq!(
                status(&router, method, path, None).await,
                StatusCode::FORBIDDEN,
                "{method} {path}"
            );
        }
    }

    #[tokio::test]
    async fn operator_routes_need_the_configured_key() {
        let router = server_router(Some("test-api-key")).await;
        for (method, path) in OPERATOR_ROUTES {
            for key in [None, Some("wrong")] {
                assert_eq!(
                    status(&router, method, path, key).await,
                    StatusCode::UNAUTHORIZED,
                    "{method} {path} {key:?}"
                );
            }
            let with_key = status(&router, method, path, Some("test-api-key")).await;
            assert!(!refused(with_key), "{method} {path}: {with_key}");
        }
    }

    #[tokio::test]
    async fn pairing_and_the_node_socket_are_open_on_a_keyless_gateway() {
        let router = server_router(None).await;
        for (method, path) in [("GET", "/api/pair/gateway"), ("GET", "/ws/node")] {
            let open = status(&router, method, path, None).await;
            assert!(!refused(open), "{method} {path}: {open}");
        }
    }

    /// Routes a keyed self-hosted gateway refuses without its key, one per
    /// kind (none of them is an operator route on a keyless gateway)
    const KEYED_ROUTES: &[(&str, &str)] = &[
        ("POST", "/api/voice/transcribe"),
        ("POST", "/api/voice/synthesize"),
        ("GET", "/api/voice/capabilities"),
        ("POST", "/api/personas/orin/activate"),
        ("GET", "/api/personas"),
        ("GET", "/api/persona"),
        ("GET", "/api/status"),
        ("GET", "/api/pair/gateway"),
        ("GET", "/api/providers"),
        ("GET", "/api/conversations"),
        ("GET", "/api/skills"),
        ("GET", "/api/personas/marketplace"),
        ("GET", "/api/not-a-route"),
    ];

    #[tokio::test]
    async fn a_keyed_gateway_needs_its_key_everywhere_by_default() {
        let router = server_router(Some("test-api-key")).await;
        for (method, path) in KEYED_ROUTES {
            for key in [None, Some("wrong")] {
                assert_eq!(
                    status(&router, method, path, key).await,
                    StatusCode::UNAUTHORIZED,
                    "{method} {path} {key:?}"
                );
            }
            let with_key = status(&router, method, path, Some("test-api-key")).await;
            assert!(!refused(with_key), "{method} {path}: {with_key}");
        }
        // Health checks and signature-checked webhooks stay open
        assert_eq!(
            status(&router, "GET", "/health", None).await,
            StatusCode::OK
        );
        let webhook = status(&router, "POST", "/api/webhooks/vortex", None).await;
        assert_ne!(webhook, StatusCode::UNAUTHORIZED, "webhook: {webhook}");
    }

    #[tokio::test]
    async fn a_keyed_gateway_lets_the_sockets_send_their_key_first() {
        // The upgrade goes ahead without a header; the socket then wants the
        // key in its first frame (see `the_chat_socket_needs_the_key`)
        let router = server_router(Some("test-api-key")).await;
        for path in ["/ws/chat/some-chat", "/ws/node"] {
            let upgrade = status(&router, "GET", path, None).await;
            assert_ne!(upgrade, StatusCode::UNAUTHORIZED, "{path}");
        }
    }

    /// The type of the first frame a keyed gateway's node socket sends back
    /// after `frames`, opened with `header` as its bearer
    async fn node_socket_reply(
        addr: std::net::SocketAddr,
        header: Option<&str>,
        frames: &[serde_json::Value],
    ) -> String {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

        let mut request = format!("ws://{addr}/ws/node")
            .into_client_request()
            .unwrap();
        if let Some(key) = header {
            request
                .headers_mut()
                .insert("authorization", format!("Bearer {key}").parse().unwrap());
        }
        let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        for frame in frames {
            socket
                .send(Message::Text(frame.to_string().into()))
                .await
                .unwrap();
        }
        loop {
            let frame = tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
                .await
                .expect("the socket answers")
                .expect("the socket stays open")
                .unwrap();
            if let Message::Text(text) = frame {
                let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                let kind = frame["type"].as_str().unwrap().to_string();
                return if kind == "error" {
                    format!("error:{}", frame["code"].as_str().unwrap())
                } else {
                    kind
                };
            }
        }
    }

    #[tokio::test]
    async fn the_node_socket_needs_the_key() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = server_router(Some("test-api-key")).await;
        tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let auth = |token: &str| serde_json::json!({ "type": "auth", "token": token });
        let register = |device: &str| {
            serde_json::json!({
                "type": "register",
                "device_id": device,
                "display_name": null,
                "platform": "ios",
                "device_family": null,
                "caps": [],
                "commands": [],
            })
        };
        assert_eq!(
            node_socket_reply(addr, None, &[register("a")]).await,
            "error:auth_required"
        );
        assert_eq!(
            node_socket_reply(addr, None, &[auth("wrong"), register("b")]).await,
            "error:auth_required"
        );
        assert_eq!(
            node_socket_reply(addr, None, &[auth("test-api-key"), register("c")]).await,
            "registered"
        );
        assert_eq!(
            node_socket_reply(addr, Some("test-api-key"), &[register("d")]).await,
            "registered"
        );
        // A client that always sends the key first still works with a header
        assert_eq!(
            node_socket_reply(
                addr,
                Some("test-api-key"),
                &[auth("test-api-key"), register("e")]
            )
            .await,
            "registered"
        );
    }

    /// The type of the first frame a keyed gateway's chat socket sends back
    /// after `first` (sent when given), opened with `header` as its bearer
    async fn chat_socket_reply(
        addr: std::net::SocketAddr,
        header: Option<&str>,
        first: Option<serde_json::Value>,
    ) -> String {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

        let mut request = format!("ws://{addr}/ws/chat/some-chat")
            .into_client_request()
            .unwrap();
        if let Some(key) = header {
            request
                .headers_mut()
                .insert("authorization", format!("Bearer {key}").parse().unwrap());
        }
        let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        if let Some(first) = first {
            socket
                .send(Message::Text(first.to_string().into()))
                .await
                .unwrap();
        }
        loop {
            let frame = tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
                .await
                .expect("the socket answers")
                .expect("the socket stays open")
                .unwrap();
            if let Message::Text(text) = frame {
                let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                let kind = frame["type"].as_str().unwrap().to_string();
                return if kind == "error" {
                    format!("error:{}", frame["code"].as_str().unwrap())
                } else {
                    kind
                };
            }
        }
    }

    #[tokio::test]
    async fn the_chat_socket_needs_the_key() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = server_router(Some("test-api-key")).await;
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let auth = |token: &str| serde_json::json!({ "type": "auth", "token": token });
        let chat = serde_json::json!({ "type": "chat", "content": "hi" });
        assert_eq!(
            chat_socket_reply(addr, None, Some(chat)).await,
            "error:auth_required"
        );
        assert_eq!(
            chat_socket_reply(addr, None, Some(auth("wrong"))).await,
            "error:auth_required"
        );
        assert_eq!(
            chat_socket_reply(addr, None, Some(auth("test-api-key"))).await,
            "connected"
        );
        assert_eq!(
            chat_socket_reply(addr, Some("test-api-key"), None).await,
            "connected"
        );
    }

    #[tokio::test]
    async fn a_blank_key_counts_as_no_key() {
        let router = server_router(Some("  ")).await;
        assert_eq!(
            status(&router, "GET", "/api/admin/sessions", Some("  ")).await,
            StatusCode::FORBIDDEN
        );
        let open = status(&router, "GET", "/api/personas", None).await;
        assert!(!refused(open), "{open}");
    }

    /// The status of a `method` request to `path` with these `headers`
    async fn status_with(
        router: &Router,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
    ) -> StatusCode {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        router
            .clone()
            .oneshot(request.body(Body::from("{}")).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn a_page_on_another_site_cannot_change_anything() {
        let router = server_router(None).await;
        for (method, path) in [
            ("POST", "/api/personas/marketplace/install"),
            ("DELETE", "/api/personas/marketplace/some-persona"),
            ("POST", "/api/personas/orin/activate"),
            ("POST", "/api/voice/synthesize"),
        ] {
            assert_eq!(
                status_with(&router, method, path, &[("origin", "https://evil.example")]).await,
                StatusCode::FORBIDDEN,
                "{method} {path}"
            );
            for origin in ["https://beacon.omni.dev", "http://localhost:3000"] {
                let allowed = status_with(&router, method, path, &[("origin", origin)]).await;
                assert_ne!(allowed, StatusCode::FORBIDDEN, "{method} {path} {origin}");
            }
            let native = status_with(&router, method, path, &[]).await;
            assert_ne!(native, StatusCode::FORBIDDEN, "{method} {path} native");
        }
        // Reads stay subject to CORS alone
        let read = status_with(
            &router,
            "GET",
            "/api/personas",
            &[("origin", "https://evil.example")],
        )
        .await;
        assert_ne!(read, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn the_cloud_gateway_takes_changes_from_the_app() {
        // As in production: cloud mode, no operator key, sign-in tokens
        let router = builder(None)
            .await
            .cloud_mode(true)
            .jwt_cache(Arc::new(jwt::JwksCache::with_test_key(TEST_ISSUER)))
            .build()
            .router();
        let app = [
            ("host", "gateway.beacon.omni.dev"),
            ("origin", "https://beacon.omni.dev"),
        ];
        let public = status_with(&router, "POST", "/api/personas/orin/activate", &app).await;
        assert!(!refused(public), "{public}");

        // A route that needs a signed-in user
        let bearer = format!("Bearer {}", signed_in_token("user-1"));
        let signed_in = [app[0], app[1], ("authorization", bearer.as_str())];
        let user = status_with(&router, "DELETE", "/api/conversations/some-id", &signed_in).await;
        assert!(!refused(user), "{user}");
        let anonymous = status_with(&router, "DELETE", "/api/conversations/some-id", &app).await;
        assert_eq!(anonymous, StatusCode::UNAUTHORIZED);
    }

    /// A loopback gateway that a tunnel reaches as `beacon.example.com`, its
    /// `BEACON_PUBLIC_URL`
    async fn tunneled_router() -> Router {
        builder(None)
            .await
            .allowed_hosts(exposure::allowed_hosts(
                None,
                Some("https://beacon.example.com"),
            ))
            .build()
            .router()
    }

    #[tokio::test]
    async fn a_tunnel_to_a_loopback_gateway_is_answered_under_its_public_name() {
        let router = tunneled_router().await;
        let tunneled = status_with(
            &router,
            "GET",
            "/api/personas",
            &[("host", "beacon.example.com")],
        )
        .await;
        assert_ne!(tunneled, StatusCode::FORBIDDEN);
        assert_eq!(
            status_with(
                &router,
                "GET",
                "/api/personas",
                &[("host", "other.example")]
            )
            .await,
            StatusCode::FORBIDDEN
        );

        // Its own web UI, served under that name, may change things
        let same_origin = status_with(
            &router,
            "POST",
            "/api/personas/orin/activate",
            &[
                ("host", "beacon.example.com"),
                ("origin", "https://beacon.example.com"),
            ],
        )
        .await;
        assert_ne!(same_origin, StatusCode::FORBIDDEN);
    }

    /// The status of a socket upgrade to `path` with these extra `headers`
    async fn upgrade_with(router: &Router, path: &str, headers: &[(&str, &str)]) -> StatusCode {
        let mut request = Request::builder()
            .uri(path)
            .header("connection", "upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        router
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn a_same_origin_page_opens_the_sockets_only_under_a_fixed_name() {
        // Under an allowed name
        let tunneled = tunneled_router().await;
        for path in ["/ws/chat/some-chat", "/ws/node"] {
            let status = upgrade_with(
                &tunneled,
                path,
                &[
                    ("host", "beacon.example.com"),
                    ("origin", "https://beacon.example.com"),
                ],
            )
            .await;
            assert_ne!(status, StatusCode::FORBIDDEN, "{path}");
        }

        // Under an IP address, on a gateway listening on every interface
        let keyed = server_router(Some("test-api-key")).await;
        let key = ("authorization", "Bearer test-api-key");
        for path in ["/ws/chat/some-chat", "/ws/node"] {
            let lan = upgrade_with(
                &keyed,
                path,
                &[
                    ("host", "192.0.2.10:18790"),
                    ("origin", "http://192.0.2.10:18790"),
                    key,
                ],
            )
            .await;
            assert_ne!(lan, StatusCode::FORBIDDEN, "{path}");

            // A rebound name matches itself, so it never counts
            let rebound = upgrade_with(
                &keyed,
                path,
                &[
                    ("host", "rebound.example:18790"),
                    ("origin", "http://rebound.example:18790"),
                    key,
                ],
            )
            .await;
            assert_eq!(rebound, StatusCode::FORBIDDEN, "{path}");
        }
    }

    #[tokio::test]
    async fn a_webhook_passes_the_host_and_origin_checks() {
        let router = tunneled_router().await;
        let webhook = status_with(
            &router,
            "POST",
            "/api/webhooks/vortex",
            &[
                ("host", "beacon.example.com"),
                ("origin", "https://elsewhere.example"),
            ],
        )
        .await;
        assert_ne!(webhook, StatusCode::FORBIDDEN, "{webhook}");
        // Anything else from that origin is still refused
        assert_eq!(
            status_with(
                &router,
                "POST",
                "/api/personas/orin/activate",
                &[
                    ("host", "beacon.example.com"),
                    ("origin", "https://elsewhere.example")
                ],
            )
            .await,
            StatusCode::FORBIDDEN
        );
    }

    /// The status of a JSON `POST` of `body` to `path` with `headers`
    async fn post_json(
        router: &Router,
        path: &str,
        headers: &[(&str, &str)],
        body: serde_json::Value,
    ) -> StatusCode {
        let mut request = Request::builder()
            .method("POST")
            .uri(path)
            .header("content-type", "application/json");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        router
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap()
            .status()
    }

    /// A gateway whose Teams and Google Chat webhooks trust the test key
    async fn webhook_router() -> Router {
        use webhooks::bearer::Verifier;
        builder(None)
            .await
            .webhook_auth(webhooks::WebhookAuth {
                teams: Some(Arc::new(Verifier::with_test_key(
                    &[webhooks::teams::ISSUER],
                    "teams-app-id",
                ))),
                google_chat: Some(Arc::new(webhooks::google_chat::ChatAuth::with_test_key(
                    "123456789",
                    None,
                ))),
            })
            .build()
            .router()
    }

    #[tokio::test]
    async fn teams_and_google_chat_refuse_everything_until_set_up() {
        let router = server_router(None).await;
        let teams = post_json(
            &router,
            "/api/webhooks/teams",
            &[],
            serde_json::json!({ "type": "message", "text": "hi" }),
        )
        .await;
        assert_eq!(teams, StatusCode::SERVICE_UNAVAILABLE);
        let chat = post_json(
            &router,
            "/api/webhooks/google-chat",
            &[],
            serde_json::json!({ "type": "MESSAGE" }),
        )
        .await;
        assert_eq!(chat, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn teams_takes_only_signed_activities_that_reply_to_bot_framework() {
        use webhooks::bearer::test_keys::{at, sign};
        let router = webhook_router().await;
        let official = "https://smba.trafficmanager.net/amer/";
        let token = |aud: &str, service_url: &str| {
            format!(
                "Bearer {}",
                sign(&serde_json::json!({
                    "iss": webhooks::teams::ISSUER, "aud": aud, "exp": at(600),
                    "serviceurl": service_url,
                }))
            )
        };
        let activity = |service_url: &str| {
            serde_json::json!({
                "type": "conversationUpdate", "serviceUrl": service_url, "channelId": "msteams",
            })
        };
        let deliver = |auth: Option<String>, service_url: &'static str| {
            let router = router.clone();
            async move {
                let headers: Vec<(&str, &str)> = auth
                    .as_deref()
                    .map(|auth| vec![("authorization", auth)])
                    .unwrap_or_default();
                post_json(
                    &router,
                    "/api/webhooks/teams",
                    &headers,
                    activity(service_url),
                )
                .await
            }
        };

        assert_eq!(
            deliver(Some(token("teams-app-id", official)), official).await,
            StatusCode::OK
        );
        // No token, or one for another bot
        assert_eq!(deliver(None, official).await, StatusCode::UNAUTHORIZED);
        assert_eq!(
            deliver(Some(token("another-bot", official)), official).await,
            StatusCode::UNAUTHORIZED
        );
        // A good token cannot send the reply, and its access token, elsewhere
        assert_eq!(
            deliver(
                Some(token("teams-app-id", official)),
                "https://evil.example/"
            )
            .await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            deliver(
                Some(token("teams-app-id", "https://evil.example/")),
                "https://evil.example/"
            )
            .await,
            StatusCode::FORBIDDEN
        );

        // A token that names no service URL
        let unbound = format!(
            "Bearer {}",
            sign(&serde_json::json!({
                "iss": webhooks::teams::ISSUER, "aud": "teams-app-id", "exp": at(600),
            }))
        );
        assert_eq!(
            deliver(Some(unbound), official).await,
            StatusCode::FORBIDDEN
        );

        // A channel the signing key is not endorsed for, or none
        for channel in [serde_json::json!("skype"), serde_json::Value::Null] {
            let mut other_channel = activity(official);
            other_channel["channelId"] = channel;
            let auth = token("teams-app-id", official);
            assert_eq!(
                post_json(
                    &router,
                    "/api/webhooks/teams",
                    &[("authorization", &auth)],
                    other_channel,
                )
                .await,
                StatusCode::FORBIDDEN
            );
        }
    }

    #[tokio::test]
    async fn google_chat_takes_only_events_signed_for_its_project() {
        use webhooks::bearer::test_keys::{at, sign};
        let router = webhook_router().await;
        let token = |aud: &str| {
            format!(
                "Bearer {}",
                sign(&serde_json::json!({
                    "iss": webhooks::google_chat::CHAT_ISSUER, "aud": aud, "exp": at(600),
                }))
            )
        };
        let event = || serde_json::json!({ "type": "PING" });
        let good = token("123456789");
        let other = token("987654321");
        let path = "/api/webhooks/google-chat";

        assert_eq!(
            post_json(&router, path, &[("authorization", &good)], event()).await,
            StatusCode::OK
        );
        assert_eq!(
            post_json(&router, path, &[], event()).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            post_json(&router, path, &[("authorization", &other)], event()).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn telegram_takes_only_updates_with_its_secret() {
        let path = "/api/webhooks/telegram";
        let update = || serde_json::json!({ "update_id": 1 });
        let header = "x-telegram-bot-api-secret-token";

        // Not set up: no secret to check against
        let router = server_router(None).await;
        assert_eq!(
            post_json(&router, path, &[(header, "guess")], update()).await,
            StatusCode::SERVICE_UNAVAILABLE
        );

        let mut config = crate::config::TelegramConfig::new("bot-token".to_string());
        config.webhook_secret = Some(crate::config::telegram_webhook_secret(None));
        let secret = config.webhook_secret.clone().unwrap();
        let router = builder(None).await.telegram_config(config).build().router();
        assert_eq!(
            post_json(&router, path, &[], update()).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            post_json(&router, path, &[(header, "guess")], update()).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            post_json(&router, path, &[(header, &secret)], update()).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn a_device_that_registers_again_replaces_its_old_socket() {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = server_router(None).await;
        tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let register = serde_json::json!({
            "type": "register",
            "device_id": "phone",
            "display_name": null,
            "platform": "ios",
            "device_family": null,
            "caps": [],
            "commands": [],
        });
        let mut sockets = Vec::new();
        for _ in 0..2 {
            let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws/node"))
                .await
                .unwrap();
            socket
                .send(Message::Text(register.to_string().into()))
                .await
                .unwrap();
            let reply = tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let reply: serde_json::Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
            assert_eq!(reply["type"], "registered");
            sockets.push(socket);
        }

        // The first socket is closed once the second takes its place
        let mut first = sockets.remove(0);
        let ended = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match first.next().await {
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                    Some(Ok(_)) => {}
                }
            }
        })
        .await;
        assert!(ended.is_ok(), "the replaced socket closes");
    }

    #[tokio::test]
    async fn a_loopback_gateway_answers_only_its_own_host_names() {
        let router = server_router(None).await;
        for host in ["evil.example", "evil.example:18790", "192.0.2.10:18790"] {
            assert_eq!(
                status_with(&router, "GET", "/api/personas", &[("host", host)]).await,
                StatusCode::FORBIDDEN,
                "{host}"
            );
        }
        for host in ["localhost:18790", "127.0.0.1:18790", "[::1]:18790"] {
            let ok = status_with(&router, "GET", "/api/personas", &[("host", host)]).await;
            assert_ne!(ok, StatusCode::FORBIDDEN, "{host}");
        }

        // A gateway listening on every interface answers any name
        let keyed = server_router(Some("test-api-key")).await;
        let any = status_with(
            &keyed,
            "GET",
            "/api/personas",
            &[
                ("host", "gateway.example"),
                ("authorization", "Bearer test-api-key"),
            ],
        )
        .await;
        assert_ne!(any, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn persona_installs_need_the_key_only_when_one_is_set() {
        let changes = [
            ("POST", "/api/personas/marketplace/install"),
            ("DELETE", "/api/personas/marketplace/some-persona"),
        ];

        let keyless = server_router(None).await;
        for (method, path) in changes {
            let open = status(&keyless, method, path, None).await;
            assert!(!refused(open), "{method} {path}: {open}");
        }

        let keyed = server_router(Some("test-api-key")).await;
        for (method, path) in changes {
            assert_eq!(
                status(&keyed, method, path, None).await,
                StatusCode::UNAUTHORIZED,
                "{method} {path}"
            );
            let with_key = status(&keyed, method, path, Some("test-api-key")).await;
            assert!(!refused(with_key), "{method} {path}: {with_key}");
        }
        // Browsing the marketplace stays open without a key
        let list = status(&keyless, "GET", "/api/personas/marketplace", None).await;
        assert!(!refused(list), "list: {list}");
    }

    /// The origin a preflight from `origin` is told it may use, if any
    async fn preflight(router: &Router, origin: &str) -> Option<String> {
        let request = Request::builder()
            .method("OPTIONS")
            .uri("/api/skills")
            .header("origin", origin)
            .header("access-control-request-method", "GET")
            .body(Body::empty())
            .unwrap();
        router
            .clone()
            .oneshot(request)
            .await
            .unwrap()
            .headers()
            .get("access-control-allow-origin")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
    }

    #[tokio::test]
    async fn only_the_app_and_localhost_may_call_cross_origin() {
        let router = server_router(None).await;
        for allowed in ["https://beacon.omni.dev", "http://localhost:3000"] {
            assert_eq!(
                preflight(&router, allowed).await.as_deref(),
                Some(allowed),
                "{allowed}"
            );
        }
        assert_eq!(preflight(&router, "https://evil.example").await, None);
    }

    /// The request headers a preflight from `origin` is told it may send
    async fn preflight_headers(router: &Router, origin: &str, headers: &str) -> Option<String> {
        let request = Request::builder()
            .method("OPTIONS")
            .uri("/api/skills")
            .header("origin", origin)
            .header("access-control-request-method", "POST")
            .header("access-control-request-headers", headers)
            .body(Body::empty())
            .unwrap();
        router
            .clone()
            .oneshot(request)
            .await
            .unwrap()
            .headers()
            .get("access-control-allow-headers")
            .and_then(|value| value.to_str().ok())
            .map(str::to_ascii_lowercase)
    }

    #[tokio::test]
    async fn a_cross_origin_client_may_send_the_api_key() {
        let router = server_router(Some("test-api-key")).await;
        for origin in ["https://beacon.omni.dev", "http://localhost:3000"] {
            let allowed = preflight_headers(&router, origin, "authorization, content-type")
                .await
                .unwrap_or_default();
            // Browsers never let `*` stand in for Authorization
            assert_ne!(allowed, "*", "{origin}");
            let names: Vec<&str> = allowed.split(',').map(str::trim).collect();
            assert!(names.contains(&"authorization"), "{origin}: {allowed}");
            assert!(names.contains(&"content-type"), "{origin}: {allowed}");
        }

        // A page the gateway does not trust learns nothing from asking
        let request = Request::builder()
            .method("OPTIONS")
            .uri("/api/skills")
            .header("origin", "https://evil.example")
            .header("access-control-request-method", "POST")
            .header("access-control-request-headers", "authorization")
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert!(
            response
                .headers()
                .get("access-control-allow-origin")
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_signed_in_user_cannot_export_skill_secrets_in_cloud_mode() {
        let router = builder(Some("test-api-key"))
            .await
            .cloud_mode(true)
            .jwt_cache(Arc::new(jwt::JwksCache::with_test_key(TEST_ISSUER)))
            .build()
            .router();
        let token = signed_in_token("user-1");

        // The token is good: the user can list skills
        let list = status(&router, "GET", "/api/skills", Some(&token)).await;
        assert_eq!(list, StatusCode::OK);

        for (method, path) in [
            ("GET", "/api/skills/snapshot"),
            ("POST", "/api/skills/snapshot"),
        ] {
            assert_eq!(
                status(&router, method, path, Some(&token)).await,
                StatusCode::UNAUTHORIZED,
                "{method} {path}"
            );
        }
        let operator = status(&router, "GET", "/api/skills/snapshot", Some("test-api-key")).await;
        assert_eq!(operator, StatusCode::OK);
    }

    /// The status of a socket upgrade to `path` from `origin`, if any
    async fn upgrade(router: &Router, path: &str, origin: Option<&str>) -> StatusCode {
        let mut request = Request::builder()
            .uri(path)
            .header("connection", "upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==");
        if let Some(origin) = origin {
            request = request.header("origin", origin);
        }
        router
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn a_page_on_another_site_cannot_open_the_sockets() {
        let router = server_router(None).await;
        for path in ["/ws/chat/some-chat", "/ws/node"] {
            assert_eq!(
                upgrade(&router, path, Some("https://evil.example")).await,
                StatusCode::FORBIDDEN,
                "{path}"
            );
            for origin in [
                None,
                Some("https://beacon.omni.dev"),
                Some("http://localhost:3000"),
            ] {
                let status = upgrade(&router, path, origin).await;
                assert_ne!(status, StatusCode::FORBIDDEN, "{path} {origin:?}");
            }
        }
    }

    #[tokio::test]
    async fn configured_origins_apply_to_the_sockets() {
        let router = builder(None)
            .await
            .cors_origins(Some(vec!["https://gateway.home.example".to_string()]))
            .build()
            .router();
        let home = upgrade(&router, "/ws/node", Some("https://gateway.home.example")).await;
        assert_ne!(home, StatusCode::FORBIDDEN);
        assert_eq!(
            upgrade(&router, "/ws/node", Some("https://beacon.omni.dev")).await,
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn api_state_has_indexer_field() {
        // Compile-time assertion: this field must exist on ApiState
        fn _check(state: &crate::api::ApiState) {
            let _: &Option<std::sync::Arc<crate::db::Indexer>> = &state.indexer;
        }
    }
}
