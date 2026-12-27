//! A signed-out socket on a gateway that checks tokens never acts as an id
//! a signed-in user could own, whatever its path names: it neither runs
//! turns as that id nor registers for that id's scheduled results. Cloud
//! mode still refuses it, and a gateway that checks no tokens keeps the ids
//! its paths give
//!
//! A signed-in socket also ends with its sign-in: deleting the account closes
//! every one it has open, and an expired token's socket closes so the app
//! reconnects with a fresh one

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::{Router, http::header, response::IntoResponse, routing::get, routing::post};
use beacon_gateway::{Canvas, DbPool, ToolPolicy, ToolPolicyConfig};
use futures::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, RwLock};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

mod common;
use common::setup_test_db;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type State = Arc<beacon_gateway::api::ApiState>;

/// A signed-in user's Gatekeeper id (a UUID)
const VICTIM: &str = "6f1c2a4e-8b3d-4c5e-9f7a-1b2c3d4e5f60";

/// The key the identity service signs test tokens with
const SIGNING_KEY: &[u8] = b"test-gatekeeper-signing-key";

/// A model gateway that answers every call with "Hello"
async fn model_gateway() -> String {
    async fn chat() -> impl IntoResponse {
        let chunk = |delta: serde_json::Value, finish: Option<&str>| {
            let chunk = serde_json::json!({
                "id": "chatcmpl-1",
                "object": "chat.completion.chunk",
                "created": 0,
                "model": "test-model",
                "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }]
            });
            format!("data: {chunk}\n\n")
        };
        let body = format!(
            "{}{}data: [DONE]\n\n",
            chunk(serde_json::json!({ "content": "Hello" }), None),
            chunk(serde_json::json!({}), Some("stop"))
        );
        ([(header::CONTENT_TYPE, "text/event-stream")], body)
    }
    let app = Router::new().route("/v1/chat/completions", post(chat));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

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
    token_expiring(issuer, user_id, 3600)
}

/// A token for `user_id` expiring `expires_in` seconds from now (negative
/// for one already expired)
fn token_expiring(issuer: &str, user_id: &str, expires_in: i64) -> String {
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256);
    header.kid = Some("k1".to_string());
    let claims = serde_json::json!({
        "sub": user_id,
        "iss": issuer,
        "aud": beacon_gateway::api::jwt::DEFAULT_JWT_AUDIENCE,
        "exp": chrono::Utc::now().timestamp() + expires_in,
    });
    jsonwebtoken::encode(
        &header,
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(SIGNING_KEY),
    )
    .unwrap()
}

/// A gateway checking tokens with `jwt_cache`, in cloud mode or not, with
/// every model call going to `base_url`
fn build_state(
    db: DbPool,
    base_url: &str,
    jwt_cache: Option<Arc<beacon_gateway::api::jwt::JwksCache>>,
    cloud_mode: bool,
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
        cloud_mode,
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

/// A gateway serving chat sockets, and where it checks tokens if it does
async fn serve(
    db: DbPool,
    checks_tokens: bool,
    cloud_mode: bool,
) -> (std::net::SocketAddr, State, Option<String>) {
    let issuer = if checks_tokens {
        Some(identity_service().await)
    } else {
        None
    };
    let jwt_cache = issuer
        .clone()
        .map(|issuer| Arc::new(beacon_gateway::api::jwt::JwksCache::new(issuer)));
    let state = build_state(db, &model_gateway().await, jwt_cache, cloud_mode);
    let app = Router::new().nest(
        "/ws",
        beacon_gateway::api::websocket::router(Arc::clone(&state)),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, state, issuer)
}

/// Open a chat socket on `path`, sending `auth` first when given, and
/// return it with its first frame
async fn open(
    addr: std::net::SocketAddr,
    path: &str,
    auth: Option<serde_json::Value>,
) -> (Socket, serde_json::Value) {
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws/chat/{path}"))
        .await
        .unwrap();
    if let Some(auth) = auth {
        socket
            .send(Message::Text(auth.to_string().into()))
            .await
            .unwrap();
    }
    let first = next_frame(&mut socket).await;
    (socket, first)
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

/// Send one chat message and wait for its reply to complete
async fn chat(socket: &mut Socket) {
    let message = serde_json::json!({ "type": "chat", "content": "Hi" });
    socket
        .send(Message::Text(message.to_string().into()))
        .await
        .unwrap();
    loop {
        let frame = next_frame(socket).await;
        assert_ne!(frame["type"], "error", "the turn failed: {frame}");
        if frame["type"] == "chat_complete" {
            return;
        }
    }
}

/// Every key registered for scheduled results
async fn registered(state: &State) -> Vec<String> {
    let mut keys: Vec<String> = state
        .ws_senders
        .as_ref()
        .unwrap()
        .read()
        .await
        .keys()
        .cloned()
        .collect();
    keys.sort();
    keys
}

/// The users that own web chat sessions
async fn chat_users(db: &DbPool) -> Vec<String> {
    sqlx::query_scalar("SELECT user_id FROM sessions WHERE channel = 'web' ORDER BY user_id")
        .fetch_all(db.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn a_signed_out_socket_never_acts_as_the_signed_in_user_its_path_names() {
    let db = setup_test_db().await;
    let (addr, state, _) = serve(db.clone(), true, false).await;

    // No token, on a path naming someone's Gatekeeper id
    let (mut socket, connected) =
        open(addr, VICTIM, Some(serde_json::json!({ "type": "auth" }))).await;
    assert_eq!(connected["type"], "connected");
    chat(&mut socket).await;

    let anonymous = format!("anon-{VICTIM}");
    assert_eq!(registered(&state).await, std::slice::from_ref(&anonymous));
    assert_eq!(chat_users(&db).await, [anonymous]);
    socket.send(Message::Close(None)).await.unwrap();
}

#[tokio::test]
async fn a_bad_token_is_signed_out_too() {
    let db = setup_test_db().await;
    let (addr, state, _) = serve(db.clone(), true, false).await;

    let forged = token("https://someone-else.example", VICTIM);
    let auth = serde_json::json!({ "type": "auth", "token": forged });
    let (mut socket, connected) = open(addr, VICTIM, Some(auth)).await;
    assert_eq!(connected["type"], "connected");
    chat(&mut socket).await;

    let anonymous = format!("anon-{VICTIM}");
    assert_eq!(registered(&state).await, std::slice::from_ref(&anonymous));
    assert_eq!(chat_users(&db).await, [anonymous]);
    socket.send(Message::Close(None)).await.unwrap();
}

#[tokio::test]
async fn a_signed_in_socket_acts_as_its_user_whatever_the_path() {
    let db = setup_test_db().await;
    let (addr, state, issuer) = serve(db.clone(), true, false).await;

    let auth = serde_json::json!({ "type": "auth", "token": token(&issuer.unwrap(), VICTIM) });
    let (mut socket, connected) = open(addr, "conv-1", Some(auth)).await;
    assert_eq!(connected["type"], "connected");
    chat(&mut socket).await;

    assert_eq!(registered(&state).await, [VICTIM]);
    assert_eq!(chat_users(&db).await, [VICTIM]);
    socket.send(Message::Close(None)).await.unwrap();
}

#[tokio::test]
async fn cloud_mode_still_refuses_a_signed_out_socket() {
    let db = setup_test_db().await;
    let (addr, state, issuer) = serve(db.clone(), true, true).await;

    let (_socket, refused) = open(addr, VICTIM, Some(serde_json::json!({ "type": "auth" }))).await;
    assert_eq!(refused["type"], "error");
    assert_eq!(refused["code"], "auth_required");
    assert!(registered(&state).await.is_empty());

    // Signed in, it registers as its user
    let auth = serde_json::json!({ "type": "auth", "token": token(&issuer.unwrap(), VICTIM) });
    let (mut socket, connected) = open(addr, "conv-1", Some(auth)).await;
    assert_eq!(connected["type"], "connected");
    assert_eq!(registered(&state).await, [VICTIM]);
    socket.send(Message::Close(None)).await.unwrap();
}

#[tokio::test]
async fn a_gateway_that_checks_no_tokens_keeps_the_ids_its_paths_give() {
    let db = setup_test_db().await;
    let (addr, state, _) = serve(db.clone(), false, false).await;

    let (mut socket, connected) = open(addr, "web-1", None).await;
    assert_eq!(connected["type"], "connected");
    chat(&mut socket).await;

    assert_eq!(registered(&state).await, ["web-1"]);
    assert_eq!(chat_users(&db).await, ["web-user-1"]);
    socket.send(Message::Close(None)).await.unwrap();
}

#[tokio::test]
async fn a_gateway_that_checks_no_tokens_never_runs_a_socket_as_a_signed_in_id() {
    let db = setup_test_db().await;
    let (addr, state, _) = serve(db.clone(), false, false).await;

    // A path naming a Gatekeeper id, as one left over from a gateway that
    // checked tokens
    let (mut socket, connected) = open(addr, VICTIM, None).await;
    assert_eq!(connected["type"], "connected");
    chat(&mut socket).await;

    let local = format!("local-{VICTIM}");
    assert_eq!(registered(&state).await, std::slice::from_ref(&local));
    assert_eq!(chat_users(&db).await, [local]);
    socket.send(Message::Close(None)).await.unwrap();
}

/// Whether the gateway closes the socket within `wait`, with no other frame
async fn closes(socket: &mut Socket, wait: Duration) -> bool {
    matches!(
        tokio::time::timeout(wait, socket.next()).await,
        Ok(None | Some(Ok(Message::Close(_)) | Err(_)))
    )
}

#[tokio::test]
async fn deleting_an_account_closes_every_socket_it_has_open() {
    let db = setup_test_db().await;
    let (addr, state, issuer) = serve(db.clone(), true, false).await;
    let issuer = issuer.unwrap();
    let auth = || serde_json::json!({ "type": "auth", "token": token(&issuer, VICTIM) });

    // Two conversations open at once; the push registry keeps only the last
    let (mut first, connected) = open(addr, "conv-1", Some(auth())).await;
    assert_eq!(connected["type"], "connected");
    let (mut second, connected) = open(addr, "conv-2", Some(auth())).await;
    assert_eq!(connected["type"], "connected");
    chat(&mut first).await;
    assert_eq!(chat_users(&db).await, [VICTIM]);

    beacon_gateway::api::webhooks::idp::end_account(&state, VICTIM)
        .await
        .unwrap();

    for socket in [&mut first, &mut second] {
        let last = next_frame(socket).await;
        assert_eq!(last["type"], "error", "{last}");
        assert_eq!(last["code"], "auth_required", "{last}");
        assert!(closes(socket, Duration::from_secs(5)).await);
    }

    // The token is still valid, but it opens nothing and creates no user
    let (_socket, refused) = open(addr, "conv-3", Some(auth())).await;
    assert_eq!(refused["code"], "auth_required", "{refused}");
    assert!(state.user_repo.find(VICTIM).await.unwrap().is_none());
    assert!(chat_users(&db).await.is_empty());
}

#[tokio::test]
async fn an_expired_sign_in_closes_its_socket_for_a_fresh_one() {
    let db = setup_test_db().await;
    let (addr, _state, issuer) = serve(db.clone(), true, false).await;
    let issuer = issuer.unwrap();

    // Expired 57s ago: still within the leeway at connect, so it opens and
    // stays usable for about 3 more seconds
    let expiring = token_expiring(&issuer, VICTIM, -57);
    let auth = serde_json::json!({ "type": "auth", "token": expiring });
    let (mut socket, connected) = open(addr, "conv-1", Some(auth)).await;
    assert_eq!(connected["type"], "connected");
    chat(&mut socket).await;

    // Idle, it closes with no error frame, so the app reconnects at once
    assert!(closes(&mut socket, Duration::from_secs(8)).await);

    // A fresh token opens the same conversation again
    let auth = serde_json::json!({ "type": "auth", "token": token(&issuer, VICTIM) });
    let (mut socket, connected) = open(addr, "conv-1", Some(auth)).await;
    assert_eq!(connected["type"], "connected");
    chat(&mut socket).await;
    socket.send(Message::Close(None)).await.unwrap();
}

#[tokio::test]
async fn an_expired_socket_that_keeps_sending_still_closes() {
    let db = setup_test_db().await;
    let (addr, _state, issuer) = serve(db.clone(), true, false).await;

    let expiring = token_expiring(&issuer.unwrap(), VICTIM, -57);
    let auth = serde_json::json!({ "type": "auth", "token": expiring });
    let (mut socket, connected) = open(addr, "conv-1", Some(auth)).await;
    assert_eq!(connected["type"], "connected");

    // Keep pinging past the deadline: the next frame after it closes the socket
    let ping = serde_json::json!({ "type": "ping" }).to_string();
    let started = std::time::Instant::now();
    loop {
        assert!(started.elapsed() < Duration::from_secs(10), "never closed");
        if socket
            .send(Message::Text(ping.clone().into()))
            .await
            .is_err()
        {
            break;
        }
        match tokio::time::timeout(Duration::from_millis(500), socket.next()).await {
            Ok(None | Some(Ok(Message::Close(_)) | Err(_))) => break,
            Ok(Some(Ok(frame))) => {
                let frame: serde_json::Value =
                    serde_json::from_str(frame.to_text().unwrap()).unwrap();
                assert_eq!(frame["type"], "pong", "{frame}");
            }
            Err(_) => {}
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test]
async fn ending_an_account_again_removes_a_row_a_racing_first_chat_left() {
    let db = setup_test_db().await;
    let (_addr, state, _) = serve(db.clone(), true, false).await;
    beacon_gateway::api::webhooks::idp::end_account(&state, VICTIM)
        .await
        .unwrap();

    // A first chat's insert that lost the race lands beside the record
    sqlx::query("INSERT INTO users (id, created_at, updated_at) VALUES ($1, $2, $2)")
        .bind(VICTIM)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(db.pool())
        .await
        .unwrap();

    // The deletion's last pass is the same idempotent delete, and takes it
    beacon_gateway::api::webhooks::idp::end_account(&state, VICTIM)
        .await
        .unwrap();
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE id = $1")
        .bind(VICTIM)
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn the_admin_api_answers_creating_a_deleted_account_with_gone() {
    let db = setup_test_db().await;
    // The admin API takes the operator's key
    let mut keyed = Arc::try_unwrap(build_state(db.clone(), &model_gateway().await, None, false))
        .ok()
        .unwrap();
    keyed.api_key = Some("operator-key".to_string());
    let state = Arc::new(keyed);
    beacon_gateway::api::webhooks::idp::end_account(&state, VICTIM)
        .await
        .unwrap();

    let app = beacon_gateway::api::admin::router(Arc::clone(&state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/users"))
        .bearer_auth("operator-key")
        .json(&serde_json::json!({ "id": VICTIM }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::GONE);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "account_deleted", "{body}");
    assert!(state.user_repo.find(VICTIM).await.unwrap().is_none());
}
