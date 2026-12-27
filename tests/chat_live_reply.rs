//! A chat reply reaches the app as the model writes it, can be stopped partway,
//! and can be asked for again in place of the last one

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::{Router, http::header, routing::post};
use beacon_gateway::billing::BillingState;
use beacon_gateway::{Canvas, DbPool, ToolPolicy, ToolPolicyConfig};
use futures::{SinkExt, StreamExt};
use tokio::sync::{Mutex as AsyncMutex, RwLock, mpsc};
use tokio_tungstenite::tungstenite::Message;

mod common;
use common::setup_test_db;

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const WAIT: Duration = Duration::from_secs(10);

/// A model that says what the test tells it to, when the test tells it to
struct Told {
    /// One per call: what it streams, ending when the sender goes
    calls: mpsc::UnboundedReceiver<mpsc::UnboundedSender<Bytes>>,
    requests: Arc<Mutex<Vec<serde_json::Value>>>,
}

impl Told {
    /// Wait until the model is asked, and take over what it says
    async fn asked(&mut self) -> Saying {
        let call = tokio::time::timeout(WAIT, self.calls.recv()).await;
        Saying(call.expect("the model was not asked").unwrap())
    }
}

struct Saying(mpsc::UnboundedSender<Bytes>);

impl Saying {
    fn say(&self, text: &str) {
        let delta = serde_json::json!({ "content": text });
        self.0.send(chunk(&delta, None).into()).unwrap();
    }

    fn finish(self) {
        let end = chunk(&serde_json::json!({}), Some("stop"));
        let _ = self.0.send(format!("{end}data: [DONE]\n\n").into());
    }
}

async fn told_model() -> (String, Told) {
    let (called, calls) = mpsc::unbounded_channel();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&requests);
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            kept.lock()
                .unwrap()
                .push(serde_json::from_str(&body).unwrap());
            let (say, said) = mpsc::unbounded_channel::<Bytes>();
            called.send(say).unwrap();
            let body = futures::stream::unfold(said, |mut said| async move {
                let piece = said.recv().await?;
                Some((Ok::<_, std::io::Error>(piece), said))
            });
            async move {
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    Body::from_stream(body),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), Told { calls, requests })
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

async fn gateway() -> (std::net::SocketAddr, Told, DbPool) {
    let db = setup_test_db().await;
    let (base_url, model) = told_model().await;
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

/// The next frame, passing over the ones that only say a reply is on its way
async fn next(socket: &mut Socket) -> serde_json::Value {
    loop {
        let frame = tokio::time::timeout(WAIT, socket.next())
            .await
            .expect("no frame in time")
            .unwrap()
            .unwrap();
        let frame: serde_json::Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        if frame["type"] != "typing" {
            return frame;
        }
    }
}

fn chat(turn: &str, content: &str) -> serde_json::Value {
    serde_json::json!({ "type": "chat", "content": content, "turn_id": turn, "live": true })
}

/// The next piece of the reply
async fn piece(socket: &mut Socket) -> String {
    let frame = next(socket).await;
    assert_eq!(frame["type"], "chat_chunk", "{frame}");
    frame["content"].as_str().unwrap().to_string()
}

/// The finished reply's id
async fn completed(socket: &mut Socket) -> String {
    let frame = next(socket).await;
    assert_eq!(frame["type"], "chat_complete", "{frame}");
    frame["message_id"].as_str().unwrap().to_string()
}

/// Everything the history keeps, oldest first
async fn history(db: &DbPool) -> Vec<String> {
    sqlx::query_scalar("SELECT content FROM messages ORDER BY created_at, role DESC")
        .fetch_all(db.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn a_reply_comes_as_it_is_written() {
    let (addr, mut model, db) = gateway().await;
    let mut socket = open(addr, "web-1").await;
    say(&mut socket, chat("t1", "hi")).await;

    let saying = model.asked().await;
    saying.say("Hel");
    assert_eq!(piece(&mut socket).await, "Hel");
    saying.say("lo");
    assert_eq!(piece(&mut socket).await, "lo");
    saying.finish();
    completed(&mut socket).await;
    assert_eq!(history(&db).await, ["hi", "Hello"]);
}

#[tokio::test]
async fn an_app_that_does_not_ask_gets_the_reply_whole() {
    let (addr, mut model, _db) = gateway().await;
    let mut socket = open(addr, "web-1").await;
    let frame = serde_json::json!({ "type": "chat", "content": "hi", "turn_id": "t1" });
    say(&mut socket, frame).await;

    let saying = model.asked().await;
    saying.say("Hel");
    saying.say("lo");
    saying.finish();
    assert_eq!(piece(&mut socket).await, "Hello");
    completed(&mut socket).await;
}

#[tokio::test]
async fn a_stopped_reply_keeps_what_it_said() {
    let (addr, mut model, db) = gateway().await;
    let mut socket = open(addr, "web-1").await;
    say(&mut socket, chat("t1", "hi")).await;

    let saying = model.asked().await;
    saying.say("So far");
    assert_eq!(piece(&mut socket).await, "So far");
    say(
        &mut socket,
        serde_json::json!({ "type": "stop", "turn_id": "t1" }),
    )
    .await;
    completed(&mut socket).await;
    assert_eq!(history(&db).await, ["hi", "So far"]);

    // The model is let go rather than left writing to nobody
    tokio::time::timeout(WAIT, saying.0.closed())
        .await
        .expect("the model was not stopped");
}

#[tokio::test]
async fn a_new_answer_takes_the_place_of_the_last_one() {
    let (addr, mut model, db) = gateway().await;
    let mut socket = open(addr, "web-1").await;
    let mut last = String::new();
    for (turn, asked, answer) in [("t1", "one", "first"), ("t2", "two", "second")] {
        say(&mut socket, chat(turn, asked)).await;
        let saying = model.asked().await;
        saying.say(answer);
        saying.finish();
        assert_eq!(piece(&mut socket).await, answer);
        last = completed(&mut socket).await;
    }

    let mut again = chat("t3", "two");
    again["replaces"] = last.into();
    say(&mut socket, again).await;
    let saying = model.asked().await;
    saying.say("better");
    saying.finish();
    assert_eq!(piece(&mut socket).await, "better");
    completed(&mut socket).await;
    assert_eq!(history(&db).await, ["one", "first", "two", "better"]);

    // The model sees the exchange before, never the answer it replaces
    let sent = model.requests.lock().unwrap().last().unwrap()["messages"].to_string();
    assert!(sent.contains("first"), "{sent}");
    assert!(!sent.contains("second"), "{sent}");
}
