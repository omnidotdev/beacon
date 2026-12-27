//! A scheduled run's result reaches the user's open web chat as a frame of
//! its own, never inside a reply. The run builds its context from its own
//! scheduled session, never the chat's, and its finished turn joins the
//! chat's history only if that chat is still open when the result is
//! delivered, so the next turn sees it and deleting the chat deletes it,
//! with any memory the run saved. A chat deleted during the run never fails
//! it, and a socket closing never stops pushes to a newer socket of the
//! same user

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State as Extract;
use axum::{Router, http::header, response::IntoResponse, routing::get, routing::post};
use beacon_gateway::db::{MessageRole, SessionRepo, TurnMemories};
use beacon_gateway::{Canvas, DbPool, ToolPolicy, ToolPolicyConfig};
use futures::future::BoxFuture;
use futures::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, RwLock};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

mod common;
use common::{create_test_session, create_test_user, setup_test_db};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type State = Arc<beacon_gateway::api::ApiState>;

/// What every scheduled run answers
const RESULT: &str = "Your weekly summary is ready";

/// What the scheduled run asks
const PROMPT: &str = "Summarize my week";

/// Something said earlier in the open chat, never part of a scheduled run
const CHAT_HISTORY: &str = "I drink tea every morning";

/// Run before a model call is answered
type Hook = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

/// Scripted model gateway: each call takes the next reply (or `RESULT`)
/// and records the request it was sent
#[derive(Default)]
struct Script {
    replies: Vec<String>,
    requests: Vec<String>,
    hook: Option<Hook>,
}

type Shared = Arc<std::sync::Mutex<Script>>;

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
fn answer(text: &str) -> String {
    format!(
        "{}{}data: [DONE]\n\n",
        chunk(&serde_json::json!({ "content": text }), None),
        chunk(&serde_json::json!({}), Some("stop"))
    )
}

/// A call asking to save a memory
fn store_memory(content: &str) -> String {
    let arguments = serde_json::json!({ "content": content }).to_string();
    let delta = serde_json::json!({ "tool_calls": [{
        "index": 0,
        "id": "call_1",
        "type": "function",
        "function": { "name": "memory_store", "arguments": arguments }
    }]});
    format!(
        "{}{}data: [DONE]\n\n",
        chunk(&delta, None),
        chunk(&serde_json::json!({}), Some("tool_calls"))
    )
}

async fn chat(Extract(script): Extract<Shared>, body: String) -> impl IntoResponse {
    let (reply, hook) = {
        let mut script = script.lock().unwrap();
        script.requests.push(body);
        let reply = if script.replies.is_empty() {
            answer(RESULT)
        } else {
            script.replies.remove(0)
        };
        (reply, script.hook.clone())
    };
    if let Some(hook) = hook {
        hook().await;
    }
    ([(header::CONTENT_TYPE, "text/event-stream")], reply)
}

async fn model_gateway(script: Shared) -> String {
    let app = Router::new()
        .route("/v1/chat/completions", post(chat))
        .with_state(script);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// A self-hosted gateway that pushes scheduled results to open web chats,
/// with every model call going to `base_url` and tokens checked by
/// `jwt_cache` when given
fn build_state(
    db: DbPool,
    base_url: &str,
    jwt_cache: Option<Arc<beacon_gateway::api::jwt::JwksCache>>,
) -> Arc<beacon_gateway::api::ApiState> {
    use beacon_gateway::db::{MemoryRepo, SessionRepo, SkillRepo, UserRepo};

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
        node_registry: Arc::new(Mutex::new(beacon_gateway::nodes::NodeRegistry::new())),
        plugin_manager: Arc::new(Mutex::new(beacon_gateway::plugins::PluginManager::new())),
        key_resolver: None,
        key_provisioner: None,
        jwt_cache,
        local_key_store: None,
        config_providers: Vec::new(),
        persona_knowledge: vec![],
        max_context_tokens: 8000,
        knowledge_cache_dir: std::path::PathBuf::from("/tmp/test-knowledge-cache"),
        cloud_mode: false,
        cors_origins: None,
        allowed_hosts: Vec::new(),
        rate_limiter: None,
        ws_senders: Some(Arc::new(RwLock::new(HashMap::new()))),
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

/// The key Gatekeeper signs test tokens with
const SIGNING_KEY: &[u8] = b"test-gatekeeper-signing-key";

/// An identity service publishing `SIGNING_KEY`, returning its base URL
async fn identity_service() -> String {
    use base64::Engine;
    let k = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(SIGNING_KEY);
    let jwks = serde_json::json!({
        "keys": [{ "kty": "oct", "kid": "k1", "alg": "HS256", "k": k }]
    });
    let app = Router::new().route(
        "/.well-known/jwks.json",
        get(move || {
            let jwks = jwks.clone();
            async move { axum::Json(jwks) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// A Beacon access token for `user_id`, signed by `issuer`
fn token(issuer: &str, user_id: &str) -> String {
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256);
    header.kid = Some("k1".to_string());
    let claims = serde_json::json!({
        "sub": user_id,
        "iss": issuer,
        "aud": beacon_gateway::api::jwt::DEFAULT_JWT_AUDIENCE,
        "exp": chrono::Utc::now().timestamp() + 3600,
    });
    jsonwebtoken::encode(
        &header,
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(SIGNING_KEY),
    )
    .unwrap()
}

/// A gateway on `db` serving chat sockets, with its scripted model
struct Gateway {
    addr: std::net::SocketAddr,
    state: State,
    script: Shared,
    /// Where tokens are checked, when they are
    issuer: Option<String>,
}

async fn gateway(db: DbPool) -> Gateway {
    gateway_with(db, None).await
}

async fn signed_in_gateway(db: DbPool) -> Gateway {
    gateway_with(db, Some(identity_service().await)).await
}

async fn gateway_with(db: DbPool, issuer: Option<String>) -> Gateway {
    let script = Shared::default();
    let jwt_cache = issuer
        .clone()
        .map(|issuer| Arc::new(beacon_gateway::api::jwt::JwksCache::new(issuer)));
    let state = build_state(db, &model_gateway(Arc::clone(&script)).await, jwt_cache);
    let app = Router::new().nest(
        "/ws",
        beacon_gateway::api::websocket::router(Arc::clone(&state)),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Gateway {
        addr,
        state,
        script,
        issuer,
    }
}

impl Gateway {
    /// Open a chat socket on `conversation_id`, signed in as `user_id` when
    /// tokens are checked, and wait for it to connect
    async fn open(&self, conversation_id: &str, user_id: Option<&str>) -> Socket {
        let (mut socket, _) = tokio_tungstenite::connect_async(format!(
            "ws://{}/ws/chat/{conversation_id}",
            self.addr
        ))
        .await
        .unwrap();
        if let Some(issuer) = &self.issuer {
            let auth = serde_json::json!({
                "type": "auth",
                "token": user_id.map(|user_id| token(issuer, user_id)),
            });
            socket
                .send(Message::Text(auth.to_string().into()))
                .await
                .unwrap();
        }
        let connected = next_frame(&mut socket).await;
        assert_eq!(connected["type"], "connected");
        socket
    }

    /// The sender registered for pushes under `key`, if any
    async fn registered(
        &self,
        key: &str,
    ) -> Option<tokio::sync::mpsc::Sender<beacon_gateway::api::websocket::WsOutgoing>> {
        let senders = self.state.ws_senders.as_ref().unwrap().read().await;
        senders.get(key).map(|target| target.sender.clone())
    }

    /// The user the socket registered under `key` runs its turns as
    async fn registered_user(&self, key: &str) -> Option<String> {
        let senders = self.state.ws_senders.as_ref().unwrap().read().await;
        senders.get(key).map(|target| target.user_id.clone())
    }

    /// Fire a scheduled run for `user_id` that pushes its result to their
    /// chat, the way a signed Vortex callback does
    async fn run_scheduled(&self, user_id: &str) {
        run_scheduled(&self.state, user_id).await;
    }

    fn requests(&self) -> Vec<String> {
        self.script.lock().unwrap().requests.clone()
    }
}

async fn run_scheduled(state: &State, user_id: &str) {
    let callback: beacon_gateway::api::webhooks::vortex::VortexCallback =
        serde_json::from_value(serde_json::json!({
            "schedule_id": "s1",
            "action": "agent_run",
            "fired_at": "2026-12-23T00:00:00Z",
            "payload": {
                "user_id": user_id,
                "prompt": PROMPT,
                "channel": "ws_push",
                "channel_id": user_id,
            }
        }))
        .unwrap();
    beacon_gateway::api::webhooks::vortex::handle_agent_run(state, &callback)
        .await
        .expect("the run failed, so it would be retried and billed again");
}

/// The next frame the socket receives
async fn next_frame(socket: &mut Socket) -> serde_json::Value {
    let frame = tokio::time::timeout(Duration::from_secs(5), socket.next())
        .await
        .expect("no frame arrived")
        .unwrap()
        .unwrap();
    serde_json::from_str(frame.to_text().unwrap()).unwrap()
}

/// Wait until `condition` holds, polling, or fail after five seconds
async fn wait_until(what: &str, mut condition: impl AsyncFnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !condition().await {
        assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A web chat the server already holds, with one exchange
async fn seed_chat(db: &DbPool, user_id: &str, conversation_id: &str) -> String {
    create_test_user(db, user_id).await;
    let chat = create_test_session(db, user_id, "web", conversation_id, "test-persona").await;
    SessionRepo::new(db.clone())
        .add_turn(
            &chat.id,
            CHAT_HISTORY,
            "Noted, tea it is",
            TurnMemories::default(),
        )
        .await
        .unwrap();
    chat.id
}

/// The (channel, channel id, role, content) of every stored message
async fn stored_messages(db: &DbPool) -> Vec<(String, String, String, String)> {
    let mut rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT s.channel, s.channel_id, m.role, m.content \
         FROM messages m JOIN sessions s ON s.id = m.session_id",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    rows.sort();
    rows
}

/// The (channel, channel id, role) of every stored message holding the
/// scheduled run's turn
async fn scheduled_turn(db: &DbPool) -> Vec<(String, String, String)> {
    stored_messages(db)
        .await
        .into_iter()
        .filter(|(_, _, _, content)| content == RESULT || content.contains(PROMPT))
        .map(|(channel, channel_id, role, _)| (channel, channel_id, role))
        .collect()
}

fn turn_in(channel: &str, channel_id: &str) -> Vec<(String, String, String)> {
    ["assistant", "user"]
        .iter()
        .map(|role| {
            (
                channel.to_string(),
                channel_id.to_string(),
                (*role).to_string(),
            )
        })
        .collect()
}

async fn memories(db: &DbPool) -> Vec<(String, Option<String>, Option<String>)> {
    sqlx::query_as("SELECT content, source_session_id, source_channel FROM memories")
        .fetch_all(db.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn a_scheduled_result_is_its_own_frame_and_joins_the_open_chat() {
    let db = setup_test_db().await;
    let gateway = gateway(db.clone()).await;
    // A signed-out socket on `conv-1` runs its turns as user `conv-1`
    let chat = seed_chat(&db, "conv-1", "conv-1").await;
    let mut socket = gateway.open("conv-1", None).await;

    gateway.run_scheduled("conv-1").await;

    let pushed = next_frame(&mut socket).await;
    assert_eq!(pushed["type"], "pushed");
    assert_eq!(pushed["conversation_id"], "conv-1");
    assert_eq!(pushed["content"], RESULT);

    // The run's context came from its own session, never the open chat
    let requests = gateway.requests();
    assert!(!requests.is_empty());
    assert!(
        requests
            .iter()
            .all(|request| !request.contains(CHAT_HISTORY)),
        "the run read the open chat's history"
    );

    // Its finished turn joined the chat's history, and is nowhere else
    assert_eq!(scheduled_turn(&db).await, turn_in("web", "conv-1"));
    let history = SessionRepo::new(db.clone())
        .get_messages(&chat, 10)
        .await
        .unwrap();
    assert!(
        history
            .iter()
            .any(|m| m.role == MessageRole::Assistant && m.content == RESULT),
        "the next turn would not see the result"
    );

    // Deleting that one chat deletes the result with it
    SessionRepo::new(db.clone())
        .delete_web_conversations("conv-1", Some("conv-1"))
        .await
        .unwrap();
    assert!(stored_messages(&db).await.is_empty());
    socket.send(Message::Close(None)).await.unwrap();
}

#[tokio::test]
async fn a_memory_the_run_saves_is_deleted_with_the_open_chat() {
    let db = setup_test_db().await;
    let gateway = gateway(db.clone()).await;
    let chat = seed_chat(&db, "conv-1", "conv-1").await;
    gateway
        .script
        .lock()
        .unwrap()
        .replies
        .push(store_memory("User reviews their week on Fridays"));
    let mut socket = gateway.open("conv-1", None).await;

    gateway.run_scheduled("conv-1").await;
    assert_eq!(next_frame(&mut socket).await["conversation_id"], "conv-1");

    assert_eq!(
        memories(&db).await,
        [(
            "User reviews their week on Fridays".to_string(),
            Some(chat),
            Some("web".to_string())
        )]
    );
    SessionRepo::new(db.clone())
        .delete_web_conversations("conv-1", Some("conv-1"))
        .await
        .unwrap();
    assert!(memories(&db).await.is_empty(), "a memory outlived its chat");
    socket.send(Message::Close(None)).await.unwrap();
}

#[tokio::test]
async fn a_signed_in_socket_gets_the_push_in_the_chat_from_its_path() {
    let db = setup_test_db().await;
    let gateway = signed_in_gateway(db.clone()).await;
    seed_chat(&db, "gk-user-1", "conv-9").await;
    // Registered under the Gatekeeper id, with the conversation from the path
    let mut socket = gateway.open("conv-9", Some("gk-user-1")).await;
    assert!(gateway.registered("gk-user-1").await.is_some());

    gateway.run_scheduled("gk-user-1").await;

    let pushed = next_frame(&mut socket).await;
    assert_eq!(pushed["type"], "pushed");
    assert_eq!(pushed["conversation_id"], "conv-9");
    assert_eq!(scheduled_turn(&db).await, turn_in("web", "conv-9"));
    socket.send(Message::Close(None)).await.unwrap();
}

#[tokio::test]
async fn a_signed_out_web_socket_gets_the_push_but_its_chat_keeps_none() {
    let db = setup_test_db().await;
    let gateway = gateway(db.clone()).await;
    // A socket on `web-5` runs its turns as `web-user-5` but registers for
    // pushes as `web-5`: a run for `web-5` is not that chat's user
    seed_chat(&db, "web-user-5", "web-5").await;
    let mut socket = gateway.open("web-5", None).await;

    gateway.run_scheduled("web-5").await;

    let pushed = next_frame(&mut socket).await;
    assert_eq!(pushed["type"], "pushed");
    assert!(pushed["conversation_id"].is_null());
    assert_eq!(scheduled_turn(&db).await, turn_in("ws_push", "web-5"));
    socket.send(Message::Close(None)).await.unwrap();
}

#[tokio::test]
async fn a_chat_the_server_holds_no_turns_for_keeps_none() {
    let db = setup_test_db().await;
    let gateway = gateway(db.clone()).await;
    let mut socket = gateway.open("conv-new", None).await;

    gateway.run_scheduled("conv-new").await;

    let pushed = next_frame(&mut socket).await;
    assert!(pushed["conversation_id"].is_null());
    assert_eq!(scheduled_turn(&db).await, turn_in("ws_push", "conv-new"));
    // No session was made for the chat, so it counts as no conversation
    let chats: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE channel = 'web'")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(chats, 0);
    socket.send(Message::Close(None)).await.unwrap();
}

#[tokio::test]
async fn a_chat_closed_before_delivery_keeps_none() {
    let db = setup_test_db().await;
    let gateway = gateway(db.clone()).await;
    seed_chat(&db, "conv-1", "conv-1").await;
    let mut socket = gateway.open("conv-1", None).await;

    // The chat closes while the run is still waiting on the model
    let (called, answered) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let (on_call, proceed) = (Arc::clone(&called), Arc::clone(&answered));
    gateway.script.lock().unwrap().hook = Some(Arc::new(move || {
        let (on_call, proceed) = (Arc::clone(&on_call), Arc::clone(&proceed));
        Box::pin(async move {
            on_call.notify_one();
            proceed.notified().await;
        })
    }));
    let state = Arc::clone(&gateway.state);
    let run = tokio::spawn(async move { run_scheduled(&state, "conv-1").await });
    called.notified().await;
    socket.send(Message::Close(None)).await.unwrap();
    while socket.next().await.is_some() {}
    wait_until("the closed socket deregisters", async || {
        gateway.registered("conv-1").await.is_none()
    })
    .await;
    answered.notify_one();
    run.await.unwrap();

    // The result stays scheduled, never in a chat the user did not see it in
    assert_eq!(scheduled_turn(&db).await, turn_in("ws_push", "conv-1"));
}

#[tokio::test]
async fn deleting_the_chat_during_the_run_keeps_none_and_never_fails_it() {
    let db = setup_test_db().await;
    let gateway = gateway(db.clone()).await;
    seed_chat(&db, "conv-1", "conv-1").await;
    gateway
        .script
        .lock()
        .unwrap()
        .replies
        .push(store_memory("User reviews their week on Fridays"));
    let mut socket = gateway.open("conv-1", None).await;

    // The user deletes the chat while the run waits on the model
    let sessions = SessionRepo::new(db.clone());
    gateway.script.lock().unwrap().hook = Some(Arc::new(move || {
        let sessions = sessions.clone();
        Box::pin(async move {
            sessions
                .delete_web_conversations("conv-1", Some("conv-1"))
                .await
                .unwrap();
        })
    }));

    // Succeeds, so the callback is answered 2xx and never run again
    gateway.run_scheduled("conv-1").await;

    let pushed = next_frame(&mut socket).await;
    assert_eq!(pushed["content"], RESULT);
    assert!(pushed["conversation_id"].is_null());
    assert_eq!(scheduled_turn(&db).await, turn_in("ws_push", "conv-1"));
    let chats: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE channel = 'web'")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(chats, 0, "the deleted chat came back");
    // The memory the run saved stays with its turn, in the scheduled session
    let memories = memories(&db).await;
    assert_eq!(memories.len(), 1);
    assert_eq!(memories[0].2.as_deref(), Some("ws_push"));
    socket.send(Message::Close(None)).await.unwrap();
}

#[tokio::test]
async fn the_chat_keeps_only_the_bare_prompt_never_the_runs_context() {
    let db = setup_test_db().await;
    let gateway = gateway(db.clone()).await;
    seed_chat(&db, "conv-1", "conv-1").await;
    // The scheduled session already has history, which the run is sent with
    let scheduled = create_test_session(&db, "conv-1", "ws_push", "conv-1", "test-persona").await;
    SessionRepo::new(db.clone())
        .add_turn(
            &scheduled.id,
            "Summarize last week",
            "Last week was quiet",
            TurnMemories::default(),
        )
        .await
        .unwrap();
    let mut socket = gateway.open("conv-1", None).await;

    gateway.run_scheduled("conv-1").await;
    assert_eq!(next_frame(&mut socket).await["conversation_id"], "conv-1");

    assert!(
        gateway
            .requests()
            .iter()
            .any(|request| request.contains("Last week was quiet")),
        "the run was not sent its scheduled history"
    );
    let chat: Vec<(String, String)> = sqlx::query_as(
        "SELECT m.role, m.content FROM messages m JOIN sessions s ON s.id = m.session_id \
         WHERE s.channel = 'web' AND m.content <> $1 AND m.content <> $2",
    )
    .bind(CHAT_HISTORY)
    .bind("Noted, tea it is")
    .fetch_all(db.pool())
    .await
    .unwrap();
    let mut chat = chat;
    chat.sort();
    assert_eq!(
        chat,
        [
            ("assistant".to_string(), RESULT.to_string()),
            ("user".to_string(), PROMPT.to_string()),
        ],
        "the chat holds more than the prompt as asked"
    );
    socket.send(Message::Close(None)).await.unwrap();
}

#[tokio::test]
async fn a_signed_out_socket_where_tokens_are_checked_pushes_as_its_anon_id() {
    let db = setup_test_db().await;
    let gateway = signed_in_gateway(db.clone()).await;
    // No token, on a path naming a signed-in user's Gatekeeper id
    let victim = "6f1c2a4e-8b3d-4c5e-9f7a-1b2c3d4e5f60";
    let mut socket = gateway.open(victim, None).await;

    let anonymous = format!("anon-{victim}");
    assert!(gateway.registered(victim).await.is_none());
    assert_eq!(
        gateway.registered_user(&anonymous).await.as_deref(),
        Some(anonymous.as_str())
    );
    socket.send(Message::Close(None)).await.unwrap();
}

#[tokio::test]
async fn closing_an_older_socket_keeps_pushes_reaching_the_newer_one() {
    let db = setup_test_db().await;
    let gateway = gateway(db.clone()).await;

    // The same user opens a second socket, then the first one closes
    let mut older = gateway.open("conv-1", None).await;
    let older_sender = gateway.registered("conv-1").await.unwrap();
    let mut newer = gateway.open("conv-1", None).await;
    older.send(Message::Close(None)).await.unwrap();
    while older.next().await.is_some() {}
    // The older socket lets go of its sender last, after deregistering
    wait_until("the older socket finishes closing", async || {
        older_sender.strong_count() == 1
    })
    .await;

    gateway.run_scheduled("conv-1").await;

    let pushed = next_frame(&mut newer).await;
    assert_eq!(pushed["type"], "pushed");
    assert_eq!(pushed["content"], RESULT);
    newer.send(Message::Close(None)).await.unwrap();
}

#[tokio::test]
async fn with_no_chat_open_a_result_keeps_its_scheduled_session() {
    let db = setup_test_db().await;
    let gateway = gateway(db.clone()).await;

    gateway.run_scheduled("user-1").await;

    assert_eq!(scheduled_turn(&db).await, turn_in("ws_push", "user-1"));
}

#[tokio::test]
async fn a_check_in_never_creates_its_user() {
    let db = setup_test_db().await;
    let gateway = gateway(db.clone()).await;
    let callback: beacon_gateway::api::webhooks::vortex::VortexCallback =
        serde_json::from_value(serde_json::json!({
            "schedule_id": "s1",
            "action": "check_in",
            "fired_at": "2026-12-26T00:00:00Z",
            "payload": { "user_id": "gone-user", "channel": "telegram", "channel_id": "1" }
        }))
        .unwrap();

    beacon_gateway::api::webhooks::vortex::handle_check_in(&gateway.state, &callback)
        .await
        .expect("an unknown user's check-in is skipped, not failed");

    assert!(
        gateway
            .state
            .user_repo
            .find("gone-user")
            .await
            .unwrap()
            .is_none()
    );
    assert!(gateway.requests().is_empty());
}

#[tokio::test]
async fn a_deleted_account_gets_no_scheduled_run() {
    let db = setup_test_db().await;
    let gateway = gateway(db.clone()).await;
    gateway
        .state
        .user_repo
        .find_or_create("user-1")
        .await
        .unwrap();
    gateway
        .state
        .user_repo
        .delete_account("user-1")
        .await
        .unwrap();

    gateway.run_scheduled("user-1").await;

    assert!(
        gateway
            .state
            .user_repo
            .find("user-1")
            .await
            .unwrap()
            .is_none()
    );
    assert!(gateway.requests().is_empty());
}
