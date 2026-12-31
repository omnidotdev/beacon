//! The conversation and memory routes act for one user, never everyone.
//! Where tokens are checked a request needs a valid one and reaches only its
//! user's data; the operator key reaches the operator's; a self-hosted
//! gateway with neither configured serves its one local person, whose chats
//! are the signed-out ones, never a signed-in user's. Cloud gateways keep
//! refusing everything but a signed-in user (conversations) or the operator
//! key (memories)

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::{Router, routing::get};
use beacon_gateway::db::{Memory, MemoryCategory, MemoryRepo, MessageRole, SessionRepo};
use beacon_gateway::{Canvas, DbPool, ToolPolicy, ToolPolicyConfig};
use tokio::sync::{Mutex, RwLock};
use tower::ServiceExt;

mod common;
use common::{create_test_session, create_test_user, setup_test_db};

/// Two signed-in users' Gatekeeper ids (UUIDs)
const ALICE: &str = "6f1c2a4e-8b3d-4c5e-9f7a-1b2c3d4e5f60";
const BOB: &str = "0b7e5f2a-3c4d-4e8f-a1b2-c3d4e5f60718";

/// The operator key, where one is configured
const API_KEY: &str = "test-api-key";

/// The key the identity service signs test tokens with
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

/// A gateway checking tokens with `jwt_cache` and the operator key
/// `api_key`, in cloud mode or not
fn build_state(
    db: DbPool,
    jwt_cache: Option<Arc<beacon_gateway::api::jwt::JwksCache>>,
    cloud_mode: bool,
    api_key: Option<&str>,
) -> Arc<beacon_gateway::api::ApiState> {
    use beacon_gateway::db::{MemoryRepo, SessionRepo, SkillRepo, UserRepo};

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
        api_key: api_key.map(str::to_string),
        persona_id: "test-persona".to_string(),
        persona_name: "TestBot".to_string(),
        persona_system_prompt: None,
        persona_cache_dir: std::path::PathBuf::from("/tmp/test-persona-cache"),
        synapse: None,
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

/// How a test gateway checks callers
#[derive(Clone, Copy)]
enum Checks {
    /// Neither tokens nor an API key: a single-user local gateway
    Nothing,
    /// Gatekeeper tokens (self-hosted)
    Tokens,
    /// The operator API key only (self-hosted)
    ApiKey,
    /// Gatekeeper tokens and the operator API key (self-hosted)
    TokensAndApiKey,
    /// A cloud gateway: tokens and the operator key
    Cloud,
}

struct Gateway {
    router: Router,
    db: DbPool,
    issuer: Option<String>,
}

async fn gateway(checks: Checks) -> Gateway {
    let db = setup_test_db().await;
    let issuer = match checks {
        Checks::Tokens | Checks::TokensAndApiKey | Checks::Cloud => Some(identity_service().await),
        Checks::Nothing | Checks::ApiKey => None,
    };
    let jwt_cache = issuer
        .clone()
        .map(|issuer| Arc::new(beacon_gateway::api::jwt::JwksCache::new(issuer)));
    let api_key = matches!(
        checks,
        Checks::ApiKey | Checks::TokensAndApiKey | Checks::Cloud
    )
    .then_some(API_KEY);
    let state = build_state(
        db.clone(),
        jwt_cache,
        matches!(checks, Checks::Cloud),
        api_key,
    );
    // Wired as the server wires them, behind the cloud route guard
    let router = Router::new()
        .nest(
            "/api/conversations",
            beacon_gateway::api::conversations::router(Arc::clone(&state)),
        )
        .nest(
            "/api/memories",
            beacon_gateway::api::life_json::router(Arc::clone(&state)),
        )
        .nest(
            "/api/admin",
            beacon_gateway::api::admin::router(Arc::clone(&state)),
        )
        .nest(
            "/api/knowledge",
            beacon_gateway::api::knowledge::router(Arc::clone(&state)),
        )
        .nest(
            "/api",
            beacon_gateway::api::usage::router(Arc::clone(&state)),
        )
        .layer(axum::middleware::from_fn_with_state(
            state,
            beacon_gateway::api::auth::cloud_route_guard,
        ));
    seed(&db).await;
    Gateway { router, db, issuer }
}

/// Who a request is sent as
#[derive(Clone, Copy)]
enum As {
    Nobody,
    User(&'static str),
    Operator,
}

/// What the gateway holds before each test: Alice's and Bob's signed-in
/// chats, a signed-out chat (`web-1`, run as `web-user-1`), and a memory
/// from each
async fn seed(db: &DbPool) {
    for (user, conversation) in [(ALICE, "conv-a"), (BOB, "conv-b"), ("web-user-1", "web-1")] {
        create_test_user(db, user).await;
        let chat = create_test_session(db, user, "web", conversation, "orin").await;
        SessionRepo::new(db.clone())
            .add_message(&chat.id, MessageRole::User, "hello")
            .await
            .unwrap();
        let memory = Memory::new(
            user.to_string(),
            MemoryCategory::Fact,
            format!("{user} fact"),
        )
        .with_source(chat.id.clone(), "web".to_string());
        MemoryRepo::new(db.clone()).add(&memory).await.unwrap();
    }
    // Bob also has a chat with the signed-out chat's id
    let chat = create_test_session(db, BOB, "web", "web-1", "orin").await;
    SessionRepo::new(db.clone())
        .add_message(&chat.id, MessageRole::User, "hello")
        .await
        .unwrap();
}

impl Gateway {
    async fn send(
        &self,
        who: As,
        method: &str,
        uri: &str,
        body: Option<serde_json::Value>,
    ) -> StatusCode {
        let mut request = Request::builder().method(method).uri(uri);
        match who {
            As::Nobody => {}
            As::Operator => request = request.header("authorization", format!("Bearer {API_KEY}")),
            As::User(user) => {
                let issuer = self.issuer.as_deref().unwrap_or("https://nowhere.example");
                request =
                    request.header("authorization", format!("Bearer {}", token(issuer, user)));
            }
        }
        if body.is_some() {
            request = request.header("content-type", "application/json");
        }
        let body = body.map_or_else(Body::empty, |body| Body::from(body.to_string()));
        self.router
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap()
            .status()
    }

    /// A GET's status and JSON body (null when it has none)
    async fn read(&self, who: As, uri: &str) -> (StatusCode, serde_json::Value) {
        let mut request = Request::builder().uri(uri);
        match who {
            As::Nobody => {}
            As::Operator => request = request.header("authorization", format!("Bearer {API_KEY}")),
            As::User(user) => {
                let issuer = self.issuer.as_deref().unwrap_or("https://nowhere.example");
                request =
                    request.header("authorization", format!("Bearer {}", token(issuer, user)));
            }
        }
        let response = self
            .router
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }

    /// The (user, conversation) of every web chat left
    async fn chats(&self) -> Vec<(String, String)> {
        let mut chats: Vec<(String, String)> =
            sqlx::query_as("SELECT user_id, channel_id FROM sessions WHERE channel = 'web'")
                .fetch_all(self.db.pool())
                .await
                .unwrap();
        chats.sort();
        chats
    }

    /// Give `user` a `ws_push` session (scheduled results) with a memory
    /// from it, and no web chat: a signed-in user whose chats are gone
    async fn seed_push_only(&self, user: &str) {
        create_test_user(&self.db, user).await;
        let push = create_test_session(&self.db, user, "ws_push", user, "orin").await;
        let memory = Memory::new(
            user.to_string(),
            MemoryCategory::Fact,
            format!("{user} pushed fact"),
        )
        .with_source(push.id, "ws_push".to_string());
        MemoryRepo::new(self.db.clone()).add(&memory).await.unwrap();
    }

    /// Keep a chat the way a signed-out socket did on a gateway that checked
    /// no tokens before signed-out ids were namespaced: under the chat's own
    /// id as its user, with a message and a memory from it
    async fn seed_legacy(&self, conversation: &str) {
        create_test_user(&self.db, conversation).await;
        let chat = create_test_session(&self.db, conversation, "web", conversation, "orin").await;
        SessionRepo::new(self.db.clone())
            .add_message(&chat.id, MessageRole::User, "hello")
            .await
            .unwrap();
        let memory = Memory::new(
            conversation.to_string(),
            MemoryCategory::Fact,
            "legacy fact".to_string(),
        )
        .with_source(chat.id, "web".to_string());
        MemoryRepo::new(self.db.clone()).add(&memory).await.unwrap();
    }

    async fn message_count(&self) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM messages")
            .fetch_one(self.db.pool())
            .await
            .unwrap()
    }

    /// The users with a `ws_push` session left
    async fn push_users(&self) -> Vec<String> {
        let mut users: Vec<String> =
            sqlx::query_scalar("SELECT user_id FROM sessions WHERE channel = 'ws_push'")
                .fetch_all(self.db.pool())
                .await
                .unwrap();
        users.sort();
        users
    }

    async fn memory_count(&self, user: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM memories WHERE user_id = $1")
            .bind(user.to_string())
            .fetch_one(self.db.pool())
            .await
            .unwrap()
    }

    async fn memory_id(&self, user: &str) -> String {
        sqlx::query_scalar("SELECT id FROM memories WHERE user_id = $1")
            .bind(user.to_string())
            .fetch_one(self.db.pool())
            .await
            .unwrap()
    }
}

fn chats(list: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut chats: Vec<(String, String)> = list
        .iter()
        .map(|(user, conversation)| ((*user).to_string(), (*conversation).to_string()))
        .collect();
    chats.sort();
    chats
}

const ALL: &[(&str, &str)] = &[
    (ALICE, "conv-a"),
    (BOB, "conv-b"),
    (BOB, "web-1"),
    ("web-user-1", "web-1"),
];

// --- Conversations ---

/// The ids in a conversation list
fn listed(body: &serde_json::Value) -> Vec<&str> {
    body["conversations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|conversation| conversation["id"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn a_signed_in_user_lists_and_reads_only_their_conversations() {
    for checks in [Checks::Tokens, Checks::Cloud] {
        let gateway = gateway(checks).await;
        let repo = SessionRepo::new(gateway.db.clone());
        let chat = repo
            .find_web_conversation(ALICE, "conv-a")
            .await
            .unwrap()
            .unwrap();
        repo.add_message(&chat.id, MessageRole::System, "a summary for the model")
            .await
            .unwrap();
        let reply = repo
            .add_message(&chat.id, MessageRole::Assistant, "hi there")
            .await
            .unwrap();
        // One with no message still takes a place in the plan's limit
        create_test_session(&gateway.db, ALICE, "web", "conv-empty", "orin").await;
        // Scheduled results are not a chat
        create_test_session(&gateway.db, ALICE, "ws_push", ALICE, "orin").await;

        let (status, body) = gateway.read(As::User(ALICE), "/api/conversations").await;
        assert_eq!(status, StatusCode::OK);
        let mut ids = listed(&body);
        ids.sort_unstable();
        assert_eq!(ids, ["conv-a", "conv-empty"]);
        assert_eq!(
            ids.len(),
            repo.count_web_conversations(ALICE).await.unwrap()
        );
        for conversation in body["conversations"].as_array().unwrap() {
            let expected = if conversation["id"] == "conv-a" {
                serde_json::json!("hello")
            } else {
                serde_json::Value::Null
            };
            assert_eq!(conversation["firstMessage"], expected);
            assert!(conversation["updatedAt"].as_i64().unwrap() > 0);
        }

        let (status, body) = gateway
            .read(As::User(ALICE), "/api/conversations/conv-a/messages")
            .await;
        assert_eq!(status, StatusCode::OK);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"], "hello");
        // The id a reply is sent with, so the app never keeps it twice
        assert_eq!(messages[1]["id"], reply.id);
        assert_eq!(messages[1]["role"], "assistant");

        // Bob's reads as empty to Alice, and hers never shows to him
        let (status, body) = gateway
            .read(As::User(ALICE), "/api/conversations/conv-b/messages")
            .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body["messages"].as_array().unwrap().is_empty());
        let (_, body) = gateway.read(As::User(BOB), "/api/conversations").await;
        let mut ids = listed(&body);
        ids.sort_unstable();
        assert_eq!(ids, ["conv-b", "web-1"]);

        // Nobody else reads any
        for uri in ["/api/conversations", "/api/conversations/conv-a/messages"] {
            assert_eq!(
                gateway.read(As::Nobody, uri).await.0,
                StatusCode::UNAUTHORIZED
            );
        }
    }
}

#[tokio::test]
async fn a_conversation_answered_by_several_agents_is_listed_once() {
    let gateway = gateway(Checks::Tokens).await;
    let repo = SessionRepo::new(gateway.db.clone());
    let other = repo
        .find_or_create_with_agent(ALICE, "web", "conv-a", "orin", "helper")
        .await
        .unwrap();
    repo.add_message(&other.id, MessageRole::Assistant, "from the helper")
        .await
        .unwrap();

    let (_, body) = gateway.read(As::User(ALICE), "/api/conversations").await;
    assert_eq!(listed(&body), ["conv-a"]);
    assert_eq!(body["conversations"][0]["firstMessage"], "hello");
    let (_, body) = gateway
        .read(As::User(ALICE), "/api/conversations/conv-a/messages")
        .await;
    assert_eq!(body["messages"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn a_gateway_without_a_signed_in_user_lists_nothing() {
    for (checks, who) in [
        (Checks::Nothing, As::Nobody),
        (Checks::ApiKey, As::Operator),
    ] {
        let gateway = gateway(checks).await;
        let (status, body) = gateway.read(who, "/api/conversations").await;
        assert_eq!(status, StatusCode::OK);
        assert!(listed(&body).is_empty());
        // Not a signed-in user's either, whose id is asked for
        let (status, body) = gateway
            .read(who, "/api/conversations/conv-a/messages")
            .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body["messages"].as_array().unwrap().is_empty());
    }
    let cloud = gateway(Checks::Cloud).await;
    assert_eq!(
        cloud.read(As::Operator, "/api/conversations").await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn token_gateway_conversation_deletes_need_a_token_and_reach_only_its_user() {
    let gateway = gateway(Checks::Tokens).await;

    assert_eq!(
        gateway
            .send(As::Nobody, "DELETE", "/api/conversations", None)
            .await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        gateway
            .send(As::Nobody, "DELETE", "/api/conversations/conv-b", None)
            .await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(gateway.chats().await, chats(ALL));

    // Alice deleting Bob's conversation by its id reaches nothing
    assert_eq!(
        gateway
            .send(As::User(ALICE), "DELETE", "/api/conversations/conv-b", None)
            .await,
        StatusCode::OK
    );
    assert_eq!(gateway.chats().await, chats(ALL));

    // Clearing all is hers only
    assert_eq!(
        gateway
            .send(As::User(ALICE), "DELETE", "/api/conversations", None)
            .await,
        StatusCode::OK
    );
    assert_eq!(gateway.chats().await, chats(&ALL[1..]));
}

#[tokio::test]
async fn local_gateway_conversation_deletes_reach_only_signed_out_chats() {
    let gateway = gateway(Checks::Nothing).await;

    // One chat: the signed-out one with that id, not Bob's
    assert_eq!(
        gateway
            .send(As::Nobody, "DELETE", "/api/conversations/web-1", None)
            .await,
        StatusCode::OK
    );
    assert_eq!(gateway.chats().await, chats(&ALL[..3]));
    // A signed-in user's conversation id reaches nothing
    assert_eq!(
        gateway
            .send(As::Nobody, "DELETE", "/api/conversations/conv-a", None)
            .await,
        StatusCode::OK
    );
    assert_eq!(gateway.chats().await, chats(&ALL[..3]));

    // Clear all keeps every signed-in user's chats
    let gateway = self::gateway(Checks::Nothing).await;
    assert_eq!(
        gateway
            .send(As::Nobody, "DELETE", "/api/conversations", None)
            .await,
        StatusCode::OK
    );
    assert_eq!(gateway.chats().await, chats(&ALL[..3]));
}

#[tokio::test]
async fn api_key_gateway_conversation_deletes_need_the_key_and_stay_local() {
    let gateway = gateway(Checks::ApiKey).await;

    assert_eq!(
        gateway
            .send(As::Nobody, "DELETE", "/api/conversations", None)
            .await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        gateway
            .send(As::Nobody, "DELETE", "/api/conversations/web-1", None)
            .await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(gateway.chats().await, chats(ALL));

    assert_eq!(
        gateway
            .send(As::Operator, "DELETE", "/api/conversations", None)
            .await,
        StatusCode::OK
    );
    assert_eq!(gateway.chats().await, chats(&ALL[..3]));
}

/// A signed-in user is told by their id, never by whether a web chat of
/// theirs is left
const CAROL: &str = "3d2e1f0a-9b8c-4d7e-8f6a-5b4c3d2e1f00";

#[tokio::test]
async fn operator_clear_keeps_a_signed_in_users_push_only_history() {
    let gateway = gateway(Checks::TokensAndApiKey).await;
    gateway.seed_push_only(CAROL).await;
    gateway.seed_push_only("web-user-2").await;

    assert_eq!(
        gateway
            .send(As::Operator, "DELETE", "/api/conversations", None)
            .await,
        StatusCode::OK
    );
    // The local chat and push session go; Carol's push session and memory stay
    assert_eq!(gateway.chats().await, chats(&ALL[..3]));
    assert_eq!(gateway.push_users().await, [CAROL]);
    assert_eq!(gateway.memory_count(CAROL).await, 1);
    assert_eq!(gateway.memory_count("web-user-2").await, 0);
}

#[tokio::test]
async fn a_local_gateway_never_reaches_a_former_signed_in_user() {
    let gateway = gateway(Checks::Nothing).await;
    gateway.seed_push_only(CAROL).await;

    check_memories(
        &gateway,
        As::Nobody,
        CAROL,
        StatusCode::FORBIDDEN,
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(
        gateway
            .send(As::Nobody, "DELETE", "/api/conversations", None)
            .await,
        StatusCode::OK
    );
    assert_eq!(gateway.push_users().await, [CAROL]);
    assert_eq!(gateway.memory_count(CAROL).await, 1);
}

/// A chat kept under its own id by a signed-out socket before signed-out
/// ids were namespaced
const LEGACY: &str = "9a8b7c6d-5e4f-4a3b-8c2d-1e0f9a8b7c6d";

#[tokio::test]
async fn deleting_a_legacy_local_chat_deletes_it_and_its_memories() {
    let gateway = gateway(Checks::Nothing).await;
    gateway.seed_legacy(LEGACY).await;
    let messages = gateway.message_count().await;

    assert_eq!(
        gateway
            .send(
                As::Nobody,
                "DELETE",
                &format!("/api/conversations/{LEGACY}"),
                None
            )
            .await,
        StatusCode::OK
    );
    assert_eq!(gateway.chats().await, chats(ALL));
    assert_eq!(gateway.memory_count(LEGACY).await, 0);
    assert_eq!(gateway.message_count().await, messages - 1);

    // A signed-in user's id as a chat id names no legacy chat: all of
    // Alice's stays, even a memory with no session, which a sweep of her
    // memories would take
    sqlx::query(
        "INSERT INTO memories (id, user_id, category, content, source_session_id, source_channel) \
         VALUES ('alice-unsourced', $1, 'fact', 'remembered', NULL, 'web')",
    )
    .bind(ALICE.to_string())
    .execute(gateway.db.pool())
    .await
    .unwrap();
    assert_eq!(
        gateway
            .send(
                As::Nobody,
                "DELETE",
                &format!("/api/conversations/{ALICE}"),
                None
            )
            .await,
        StatusCode::OK
    );
    assert_eq!(gateway.chats().await, chats(ALL));
    assert_eq!(gateway.memory_count(ALICE).await, 2);
}

#[tokio::test]
async fn clear_all_sweeps_legacy_local_chats_and_keeps_signed_in_users() {
    for (checks, who) in [
        (Checks::Nothing, As::Nobody),
        (Checks::TokensAndApiKey, As::Operator),
    ] {
        let gateway = gateway(checks).await;
        gateway.seed_legacy(LEGACY).await;
        // Carol signed in and has no web chats left, only scheduled pushes
        gateway.seed_push_only(CAROL).await;

        assert_eq!(
            gateway
                .send(who, "DELETE", "/api/conversations", None)
                .await,
            StatusCode::OK
        );
        assert_eq!(gateway.chats().await, chats(&ALL[..3]));
        assert_eq!(gateway.memory_count(LEGACY).await, 0);
        for user in [ALICE, BOB, CAROL] {
            assert_eq!(gateway.memory_count(user).await, 1, "{user}");
        }
        assert_eq!(gateway.push_users().await, [CAROL]);
    }
}

#[tokio::test]
async fn cloud_conversation_deletes_take_only_a_signed_in_user() {
    let gateway = gateway(Checks::Cloud).await;

    assert_eq!(
        gateway
            .send(As::Nobody, "DELETE", "/api/conversations", None)
            .await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        gateway
            .send(As::Operator, "DELETE", "/api/conversations", None)
            .await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        gateway
            .send(As::Operator, "DELETE", "/api/conversations/web-1", None)
            .await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(gateway.chats().await, chats(ALL));

    assert_eq!(
        gateway
            .send(As::User(BOB), "DELETE", "/api/conversations/web-1", None)
            .await,
        StatusCode::OK
    );
    assert_eq!(
        gateway.chats().await,
        chats(&[(ALICE, "conv-a"), (BOB, "conv-b"), ("web-user-1", "web-1")])
    );
}

// --- Memories ---

/// Every memories route, as a request for `user`'s memories
fn memory_requests(user: &str) -> Vec<(&'static str, String, Option<serde_json::Value>)> {
    vec![
        ("GET", format!("/api/memories?user_id={user}"), None),
        (
            "GET",
            format!("/api/memories/search?user_id={user}&q=fact"),
            None,
        ),
        ("GET", format!("/api/memories/export?user_id={user}"), None),
        (
            "POST",
            "/api/memories".to_string(),
            Some(serde_json::json!({ "user_id": user, "content": "likes tea" })),
        ),
        (
            "POST",
            "/api/memories/import".to_string(),
            Some(serde_json::json!({ "user_id": user, "content": { "version": "1.0" } })),
        ),
    ]
}

/// Whether `who` may use every memories route for `user` (`expected` for
/// each), and delete `user`'s memory (`delete`)
async fn check_memories(
    gateway: &Gateway,
    who: As,
    user: &str,
    expected: StatusCode,
    delete: StatusCode,
) {
    for (method, uri, body) in memory_requests(user) {
        let status = gateway.send(who, method, &uri, body).await;
        let ok = if expected == StatusCode::OK {
            status.is_success() || status == StatusCode::BAD_REQUEST
        } else {
            status == expected
        };
        assert!(ok, "{method} {uri}: {status}, expected {expected}");
    }
    let id = gateway.memory_id(user).await;
    assert_eq!(
        gateway
            .send(who, "DELETE", &format!("/api/memories/{id}"), None)
            .await,
        delete,
        "DELETE {user}'s memory"
    );
}

#[tokio::test]
async fn token_gateway_memories_need_a_token_and_reach_only_its_user() {
    let gateway = gateway(Checks::Tokens).await;

    check_memories(
        &gateway,
        As::Nobody,
        ALICE,
        StatusCode::UNAUTHORIZED,
        StatusCode::UNAUTHORIZED,
    )
    .await;
    check_memories(
        &gateway,
        As::User(BOB),
        ALICE,
        StatusCode::FORBIDDEN,
        StatusCode::NOT_FOUND,
    )
    .await;
    check_memories(
        &gateway,
        As::User(ALICE),
        ALICE,
        StatusCode::OK,
        StatusCode::NO_CONTENT,
    )
    .await;
}

#[tokio::test]
async fn local_gateway_memories_reach_only_users_who_never_signed_in() {
    let gateway = gateway(Checks::Nothing).await;

    check_memories(
        &gateway,
        As::Nobody,
        ALICE,
        StatusCode::FORBIDDEN,
        StatusCode::NOT_FOUND,
    )
    .await;
    check_memories(
        &gateway,
        As::Nobody,
        "web-user-1",
        StatusCode::OK,
        StatusCode::NO_CONTENT,
    )
    .await;
}

#[tokio::test]
async fn api_key_gateway_memories_need_the_key() {
    let gateway = gateway(Checks::ApiKey).await;

    check_memories(
        &gateway,
        As::Nobody,
        ALICE,
        StatusCode::UNAUTHORIZED,
        StatusCode::UNAUTHORIZED,
    )
    .await;
    check_memories(
        &gateway,
        As::Operator,
        ALICE,
        StatusCode::OK,
        StatusCode::NO_CONTENT,
    )
    .await;
}

#[tokio::test]
async fn cloud_memories_take_only_the_operator_key() {
    let gateway = gateway(Checks::Cloud).await;

    check_memories(
        &gateway,
        As::Nobody,
        ALICE,
        StatusCode::UNAUTHORIZED,
        StatusCode::UNAUTHORIZED,
    )
    .await;
    check_memories(
        &gateway,
        As::User(ALICE),
        ALICE,
        StatusCode::UNAUTHORIZED,
        StatusCode::UNAUTHORIZED,
    )
    .await;
    check_memories(
        &gateway,
        As::Operator,
        ALICE,
        StatusCode::OK,
        StatusCode::NO_CONTENT,
    )
    .await;
}

// --- Operator routes ---

const OPERATOR_ROUTES: &[&str] = &["/api/admin/sessions", "/api/knowledge/packs", "/api/usage"];

#[tokio::test]
async fn a_valid_token_never_opens_operator_routes_on_a_self_hosted_gateway() {
    // No API key configured: refused outright
    let gateway = gateway(Checks::Tokens).await;
    for uri in OPERATOR_ROUTES {
        assert_eq!(
            gateway.send(As::User(ALICE), "GET", uri, None).await,
            StatusCode::FORBIDDEN,
            "{uri}"
        );
    }

    // A key configured: a token is not it
    let gateway = self::gateway(Checks::TokensAndApiKey).await;
    for uri in OPERATOR_ROUTES {
        assert_eq!(
            gateway.send(As::User(ALICE), "GET", uri, None).await,
            StatusCode::UNAUTHORIZED,
            "{uri}"
        );
        let status = gateway.send(As::Operator, "GET", uri, None).await;
        assert!(
            !matches!(status, StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED),
            "{uri}: {status}"
        );
    }
}
