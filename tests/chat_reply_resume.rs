//! A chat reply outlives the socket that asked for it: a phone that leaves the
//! app mid-reply finds the whole reply when it comes back, once, and only in
//! its own conversation

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::{Router, http::header, routing::post};
use beacon_gateway::billing::BillingState;
use beacon_gateway::{Canvas, DbPool, ToolPolicy, ToolPolicyConfig};
use futures::{SinkExt, StreamExt};
use tokio::sync::{Mutex as AsyncMutex, Notify, RwLock};
use tokio_tungstenite::tungstenite::Message;

mod common;
use common::setup_test_db;

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const WAIT: Duration = Duration::from_secs(10);

/// A model that answers only once released, counting what it was asked
struct SlowModel {
    asked: AtomicUsize,
    release: Notify,
}

async fn slow_model() -> (String, Arc<SlowModel>) {
    let model = Arc::new(SlowModel {
        asked: AtomicUsize::new(0),
        release: Notify::new(),
    });
    let served = Arc::clone(&model);
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let model = Arc::clone(&served);
            async move {
                model.asked.fetch_add(1, Ordering::SeqCst);
                model.release.notified().await;
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    answer("Worth the wait", "stop"),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), model)
}

fn chunk(delta: &serde_json::Value, finish_reason: Option<&str>) -> String {
    let chunk = serde_json::json!({
        "id": "chatcmpl-1",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "test-model",
        "choices": [{ "index": 0, "delta": delta, "finish_reason": finish_reason }]
    });
    format!("data: {chunk}\n\n")
}

/// A complete streamed answer
fn answer(text: &str, finish_reason: &str) -> String {
    format!(
        "{}{}data: [DONE]\n\n",
        chunk(&serde_json::json!({ "content": text }), None),
        chunk(&serde_json::json!({}), Some(finish_reason))
    )
}

fn build_state(
    db: DbPool,
    base_url: &str,
    billing_state: Option<BillingState>,
) -> Arc<beacon_gateway::api::ApiState> {
    use beacon_gateway::db::{MemoryRepo, SessionRepo, SkillRepo, UserRepo};

    let synapse = Arc::new(synapse_client::SynapseClient::new(base_url).unwrap());

    let tool_policy = Arc::new(ToolPolicy::new(&ToolPolicyConfig::default()));
    let session_repo = SessionRepo::new(db.clone());
    let user_repo = UserRepo::new(db.clone());
    let memory_repo = MemoryRepo::new(db.clone());
    let skill_repo = SkillRepo::new(db.clone());

    let browser = beacon_gateway::api::browser::default_browser();
    let canvas = Arc::new(AsyncMutex::new(Canvas::new()));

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
        memory_repo,
        indexer: None,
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
        node_registry: Arc::new(AsyncMutex::new(beacon_gateway::nodes::NodeRegistry::new())),
        plugin_manager: Arc::new(AsyncMutex::new(
            beacon_gateway::plugins::PluginManager::new(),
        )),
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
        billing_state,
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
        agent_scopes: std::sync::Arc::default(),
        sandbox_config: None,
        usage_repo: None,
        adapter_registry: Arc::new(beacon_gateway::agent::AdapterRegistry::new()),
        harness_session_repo: beacon_gateway::agent::HarnessSessionRepo::new(db_for_harness),
    })
}

/// A gateway whose model waits to be released
async fn gateway() -> (std::net::SocketAddr, Arc<SlowModel>, DbPool) {
    let db = setup_test_db().await;
    let (base_url, model) = slow_model().await;
    let state = build_state(db.clone(), &base_url, None);
    let app = Router::new().nest("/ws", beacon_gateway::api::websocket::router(state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, model, db)
}

async fn open(addr: std::net::SocketAddr, conversation: &str) -> Socket {
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws/chat/{conversation}"))
            .await
            .unwrap();
    assert_eq!(next(&mut socket).await["type"], "connected");
    socket
}

async fn say(socket: &mut Socket, frame: serde_json::Value) {
    socket
        .send(Message::Text(frame.to_string().into()))
        .await
        .unwrap();
}

async fn next(socket: &mut Socket) -> serde_json::Value {
    let frame = tokio::time::timeout(WAIT, socket.next())
        .await
        .expect("no frame in time")
        .unwrap()
        .unwrap();
    serde_json::from_str(frame.to_text().unwrap()).unwrap()
}

/// The reply's text, once it is complete, or the error that ended it
async fn reply(socket: &mut Socket) -> Result<String, String> {
    let mut text = String::new();
    loop {
        let frame = next(socket).await;
        match frame["type"].as_str().unwrap() {
            "chat_chunk" => text.push_str(frame["content"].as_str().unwrap()),
            "chat_complete" => return Ok(text),
            "error" => return Err(frame["code"].as_str().unwrap().to_string()),
            _ => {}
        }
    }
}

/// Wait until the model was asked `times` times
async fn asked(model: &SlowModel, times: usize) {
    tokio::time::timeout(WAIT, async {
        while model.asked.load(Ordering::SeqCst) < times {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the model was not asked");
}

fn chat() -> serde_json::Value {
    serde_json::json!({ "type": "chat", "content": "hi", "turn_id": "turn-1" })
}

fn resume() -> serde_json::Value {
    serde_json::json!({ "type": "resume", "turn_id": "turn-1" })
}

/// Send a message and vanish while the model is still working on it
async fn send_and_vanish(addr: std::net::SocketAddr, model: &SlowModel) {
    let mut socket = open(addr, "web-1").await;
    say(&mut socket, chat()).await;
    asked(model, 1).await;
    drop(socket);
}

#[tokio::test]
async fn a_reply_finished_while_away_is_there_on_return() {
    let (addr, model, db) = gateway().await;
    send_and_vanish(addr, &model).await;
    model.release.notify_one();

    // Kept in the conversation's history with nobody connected
    tokio::time::timeout(WAIT, async {
        loop {
            let kept: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages")
                .fetch_one(db.pool())
                .await
                .unwrap();
            if kept == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the reply was not kept");

    let mut back = open(addr, "web-1").await;
    say(&mut back, resume()).await;
    assert_eq!(reply(&mut back).await.unwrap(), "Worth the wait");
}

#[tokio::test]
async fn coming_back_early_waits_for_the_same_reply() {
    let (addr, model, _db) = gateway().await;
    send_and_vanish(addr, &model).await;

    let mut back = open(addr, "web-1").await;
    // The app does not know whether its message arrived, so it sends it again
    say(&mut back, chat()).await;
    model.release.notify_one();
    assert_eq!(reply(&mut back).await.unwrap(), "Worth the wait");
    assert_eq!(model.asked.load(Ordering::SeqCst), 1, "answered twice");
}

#[tokio::test]
async fn another_conversation_cannot_pick_the_reply_up() {
    let (addr, model, _db) = gateway().await;
    send_and_vanish(addr, &model).await;
    model.release.notify_one();

    let mut other = open(addr, "web-2").await;
    say(&mut other, resume()).await;
    assert_eq!(reply(&mut other).await.unwrap_err(), "turn_not_found");
}
