//! Closing a web chat socket extracts no memories: turn by turn indexing
//! already covers every exchange, so a close makes no model call and never
//! reads a conversation, the socket's own or anyone else's

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use beacon_gateway::db::{MessageRole, SessionRepo};
use beacon_gateway::{Canvas, DbPool, ToolPolicy, ToolPolicyConfig};
use futures::{SinkExt, StreamExt};
use tokio::sync::{Mutex, RwLock};
use tokio_tungstenite::tungstenite::Message;

mod common;
use common::{create_test_session, create_test_user, setup_test_db};

/// A model gateway that counts every request it is sent and answers none
async fn counting_gateway() -> (String, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    let app = Router::new().fallback(move || {
        let counted = Arc::clone(&counted);
        async move {
            counted.fetch_add(1, Ordering::SeqCst);
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), calls)
}

/// A self-hosted gateway with memory indexing on and every model call going
/// to `base_url`
fn build_state(db: DbPool, base_url: &str) -> Arc<beacon_gateway::api::ApiState> {
    use beacon_gateway::db::{Indexer, MemoryRepo, SessionRepo, SkillRepo, UserRepo};

    let synapse = Arc::new(synapse_client::SynapseClient::new(base_url).unwrap());

    let tool_policy = Arc::new(ToolPolicy::new(&ToolPolicyConfig::default()));
    let session_repo = SessionRepo::new(db.clone());
    let user_repo = UserRepo::new(db.clone());
    let memory_repo = MemoryRepo::new(db.clone());
    let skill_repo = SkillRepo::new(db.clone());

    let browser = beacon_gateway::api::browser::default_browser();
    let canvas = Arc::new(Mutex::new(Canvas::new()));

    let telegram_group_repo = beacon_gateway::db::TelegramGroupConfigRepo::new(db.clone());
    let db_for_harness = db.clone();

    Arc::new(beacon_gateway::api::ApiState {
        db,
        api_key: None,
        persona_id: "test-persona".to_string(),
        persona_name: "TestBot".to_string(),
        persona_system_prompt: None,
        persona_cache_dir: std::path::PathBuf::from("/tmp/test-persona-cache"),
        synapse: Some(synapse),
        llm_model: "test-model".to_string(),
        llm_max_tokens: 1024,
        system_prompt: "You are TestBot. Keep responses concise and conversational.".to_string(),
        telegram: None,
        teams: None,
        webhook_auth: beacon_gateway::api::webhooks::WebhookAuth::default(),
        session_repo,
        user_repo,
        memory_repo: memory_repo.clone(),
        indexer: Some(Arc::new(Indexer::new(memory_repo))),
        skill_repo,
        tool_policy,
        manifold_url: "https://manifold.omni.dev".to_string(),
        stt_model: "whisper-1".to_string(),
        tts_model: "tts-1".to_string(),
        tts_voice: "alloy".to_string(),
        tts_speed: 1.0,
        model_info: None,
        browser,
        canvas,
        node_registry: Arc::new(Mutex::new(beacon_gateway::nodes::NodeRegistry::new())),
        plugin_manager: Arc::new(Mutex::new(beacon_gateway::plugins::PluginManager::new())),
        key_resolver: None,
        key_provisioner: None,
        jwt_cache: None,
        local_key_store: None,
        config_providers: Vec::new(),
        persona_knowledge: vec![],
        max_context_tokens: 8000,
        knowledge_cache_dir: std::path::PathBuf::from("/tmp/test-knowledge-cache"),
        cloud_mode: false,
        cors_origins: None,
        allowed_hosts: Vec::new(),
        rate_limiter: None,
        ws_senders: None,
        account_closures: beacon_gateway::api::websocket::AccountClosures::default(),
        chat_turns: beacon_gateway::api::turns::ChatTurns::default(),
        billing_state: None,
        skill_filter: beacon_gateway::skills::SkillFilter::default(),
        voice_enabled: false,
        skills_config: beacon_gateway::config::SkillsConfig::default(),
        active_persona: Arc::new(RwLock::new(beacon_gateway::api::ActivePersona {
            id: "test-persona".to_string(),
            name: "TestBot".to_string(),
            system_prompt: None,
        })),
        hook_manager: None,
        pairing_manager: None,
        attachment_processor: None,
        telegram_dedup: Arc::new(std::sync::Mutex::new(
            beacon_gateway::channels::UpdateDedup::default(),
        )),
        telegram_config: None,
        telegram_group_repo,
        cron_tools: None,
        session_compactor: None,
        telegram_registry: None,
        condenser: None,
        reranker: None,
        mcp_manager: None,
        agent_scopes: Arc::default(),
        sandbox_config: None,
        usage_repo: None,
        adapter_registry: Arc::new(beacon_gateway::agent::AdapterRegistry::new()),
        harness_session_repo: beacon_gateway::agent::HarnessSessionRepo::new(db_for_harness),
    })
}

/// Seed a web conversation with a full exchange, returning its server session id
async fn seed_conversation(db: &DbPool, user_id: &str, conversation_id: &str) -> String {
    create_test_user(db, user_id).await;
    let session = create_test_session(db, user_id, "web", conversation_id, "test-persona").await;
    let sessions = SessionRepo::new(db.clone());
    sessions
        .add_message(&session.id, MessageRole::User, "I drink tea every morning")
        .await
        .unwrap();
    sessions
        .add_message(&session.id, MessageRole::Assistant, "Noted, tea it is")
        .await
        .unwrap();
    session.id
}

/// Open a socket on `path`, wait for it to connect, then close it
async fn open_and_close(addr: std::net::SocketAddr, path: &str) {
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws/chat/{path}"))
        .await
        .unwrap();
    let connected = socket.next().await.unwrap().unwrap();
    assert!(connected.to_text().unwrap().contains("connected"));
    socket.send(Message::Close(None)).await.unwrap();
    while socket.next().await.is_some() {}
}

#[tokio::test]
async fn closing_a_web_chat_extracts_nothing_and_reads_no_conversation() {
    let db = setup_test_db().await;
    // A signed-out socket on `web-1` runs its turns as `web-user-1`
    seed_conversation(&db, "web-user-1", "web-1").await;
    let theirs = seed_conversation(&db, "other-user", "conv-9").await;

    let (base_url, calls) = counting_gateway().await;
    let state = build_state(db.clone(), &base_url);
    let app = Router::new().nest("/ws", beacon_gateway::api::websocket::router(state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    // The socket's own conversation, and another user's named by its server
    // session id
    open_and_close(addr, "web-1").await;
    open_and_close(addr, &theirs).await;

    // Any close-time work runs in the background, so give it time to show
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert_eq!(calls.load(Ordering::SeqCst), 0, "a close made a model call");
    let memories: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM memories")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(memories, 0);
}
