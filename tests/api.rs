//! API endpoint integration tests

use std::sync::Arc;

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use beacon_gateway::{Canvas, DbPool, ToolPolicy, ToolPolicyConfig};
use tokio::sync::{Mutex, RwLock};
use tower::ServiceExt;

mod common;
use common::{create_test_session, create_test_user, setup_test_db};

/// Build test API state
fn build_test_state(db: DbPool) -> Arc<beacon_gateway::api::ApiState> {
    build_test_state_with_mode(db, false)
}

/// Build test API state as a self-hosted (false) or cloud (true) gateway
fn build_test_state_with_mode(db: DbPool, cloud_mode: bool) -> Arc<beacon_gateway::api::ApiState> {
    build_test_state_with(db, cloud_mode, Some("test-api-key"))
}

/// Build test API state with an explicit mode and operator API key
fn build_test_state_with(
    db: DbPool,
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
        jwt_cache: None,
        local_key_store: None,
        config_providers: Vec::new(),
        persona_knowledge: vec![],
        max_context_tokens: 8000,
        knowledge_cache_dir: std::path::PathBuf::from("/tmp/test-knowledge-cache"),
        cloud_mode,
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

/// Build a test API router
fn build_test_router(db: DbPool) -> axum::Router {
    use axum::Router;

    let state = build_test_state(db);

    Router::new()
        .nest(
            "/api/admin",
            beacon_gateway::api::admin::router(state.clone()),
        )
        .merge(beacon_gateway::api::health::router())
        .merge(beacon_gateway::api::health::ready_router(state))
}

#[tokio::test]
async fn test_health_endpoint() {
    let db = setup_test_db().await;
    let app = build_test_router(db);

    let response = app
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

    assert_eq!(json["status"], "ok");
    assert!(json["version"].is_string());
}

#[tokio::test]
async fn test_ready_endpoint() {
    let db = setup_test_db().await;
    let app = build_test_router(db);

    let response = app
        .oneshot(
            Request::builder()
                .uri("/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

    // Should have detailed checks
    assert_eq!(json["status"], "ok");
    assert_eq!(json["checks"]["database"]["status"], "ok");
    assert_eq!(json["checks"]["agent"]["status"], "unavailable"); // No agent configured in tests
}

#[tokio::test]
async fn test_admin_sessions_requires_auth() {
    let db = setup_test_db().await;
    let app = build_test_router(db);

    // Request without API key should fail
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/admin/sessions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_admin_sessions_with_auth() {
    let db = setup_test_db().await;
    let app = build_test_router(db);

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/admin/sessions")
                .header("Authorization", "Bearer test-api-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_admin_users_endpoint() {
    let db = setup_test_db().await;
    let app = build_test_router(db);

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/admin/users")
                .header("Authorization", "Bearer test-api-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

    assert!(json.is_array());
}

#[tokio::test]
async fn test_admin_session_messages() {
    let db = setup_test_db().await;

    // Create a user and session first
    let user = create_test_user(&db, "test-external-id").await;
    let session = create_test_session(&db, &user.id, "test", "channel-123", "test-persona").await;

    // Add a message
    let session_repo = beacon_gateway::db::SessionRepo::new(db.clone());
    session_repo
        .add_message(&session.id, beacon_gateway::db::MessageRole::User, "Hello")
        .await
        .unwrap();

    let app = build_test_router(db);

    let response = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/admin/sessions/{}/messages", session.id))
                .header("Authorization", "Bearer test-api-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

    assert!(json.is_array());
    assert_eq!(json.as_array().unwrap().len(), 1);
    assert_eq!(json[0]["content"], "Hello");
}

#[tokio::test]
async fn test_system_prompt_uses_selected_persona() {
    let state = build_test_state(setup_test_db().await);

    let prompt = state
        .system_prompt_for_persona(
            None,
            "Microcap",
            Some("You are Microcap, a swaggering pink diamond."),
        )
        .await;

    assert!(prompt.contains("Microcap"), "prompt: {prompt}");
    assert!(!prompt.contains("TestBot"), "prompt: {prompt}");
}

#[tokio::test]
async fn test_system_prompt_defaults_to_boot_persona() {
    let state = build_test_state(setup_test_db().await);

    let prompt = state.system_prompt_with_skills(None).await;

    assert!(prompt.contains("TestBot"), "prompt: {prompt}");
}

/// Activate the embedded Microcap persona and return the gateway's fallback persona id
async fn activate_microcap(cloud_mode: bool) -> String {
    let state = build_test_state_with_mode(setup_test_db().await, cloud_mode);
    let app = beacon_gateway::api::health::ready_router(state.clone());

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/personas/microcap/activate")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    state.active_persona.read().await.id.clone()
}

#[tokio::test]
async fn test_activate_switches_default_when_self_hosted() {
    assert_eq!(activate_microcap(false).await, "microcap");
}

#[tokio::test]
async fn test_activate_leaves_shared_default_alone_in_cloud() {
    assert_eq!(activate_microcap(true).await, "test-persona");
}

/// Admin and skills routes behind the cloud route guard, as the server wires them
fn build_guarded_router(state: Arc<beacon_gateway::api::ApiState>) -> axum::Router {
    axum::Router::new()
        .nest(
            "/api/admin",
            beacon_gateway::api::admin::router(state.clone()),
        )
        .nest(
            "/api/skills",
            beacon_gateway::api::skills::router(state.clone()),
        )
        .nest(
            "/api/knowledge",
            beacon_gateway::api::knowledge::router(state.clone()),
        )
        .nest("/api", beacon_gateway::api::usage::router(state.clone()))
        .layer(axum::middleware::from_fn_with_state(
            state,
            beacon_gateway::api::auth::cloud_route_guard,
        ))
}

async fn guarded_status(
    state: Arc<beacon_gateway::api::ApiState>,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
) -> StatusCode {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(token) = bearer {
        req = req.header("Authorization", format!("Bearer {token}"));
    }
    build_guarded_router(state)
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn test_cloud_guard_refuses_admin_without_key() {
    let state = build_test_state_with(setup_test_db().await, true, Some("test-api-key"));

    assert_eq!(
        guarded_status(state.clone(), "GET", "/api/admin/sessions", None).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        guarded_status(state.clone(), "GET", "/api/admin/sessions", Some("wrong")).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        guarded_status(state, "GET", "/api/admin/sessions", Some("test-api-key")).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn test_cloud_guard_fails_closed_without_configured_key() {
    let state = build_test_state_with(setup_test_db().await, true, None);

    assert_eq!(
        guarded_status(state.clone(), "GET", "/api/admin/sessions", None).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        guarded_status(state, "GET", "/api/admin/sessions", Some("anything")).await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn test_cloud_guard_blocks_skill_installs() {
    let state = build_test_state_with(setup_test_db().await, true, Some("test-api-key"));

    for (method, uri) in [
        ("POST", "/api/skills/install/local"),
        ("POST", "/api/skills/some-skill/install-deps"),
        ("GET", "/api/skills"),
    ] {
        assert_eq!(
            guarded_status(state.clone(), method, uri, None).await,
            StatusCode::UNAUTHORIZED,
            "{method} {uri}"
        );
    }
}

#[tokio::test]
async fn test_guard_leaves_self_hosted_gateways_alone() {
    let state = build_test_state_with(setup_test_db().await, false, None);

    assert_eq!(
        guarded_status(state, "GET", "/api/skills", None).await,
        StatusCode::OK
    );
}

/// Operator routes, one per router
const OPERATOR_ROUTES: &[&str] = &["/api/admin/sessions", "/api/knowledge/packs", "/api/usage"];

#[tokio::test]
async fn operator_routes_are_refused_without_a_configured_key_in_every_mode() {
    for cloud_mode in [false, true] {
        let state = build_test_state_with(setup_test_db().await, cloud_mode, None);
        for uri in OPERATOR_ROUTES {
            for bearer in [None, Some("anything")] {
                let status = guarded_status(state.clone(), "GET", uri, bearer).await;
                assert!(
                    matches!(status, StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED),
                    "cloud {cloud_mode} {uri} {bearer:?}: {status}"
                );
            }
        }
        // Self-hosted, nothing else refuses first: the operator check does
        if !cloud_mode {
            for uri in OPERATOR_ROUTES {
                assert_eq!(
                    guarded_status(state.clone(), "GET", uri, None).await,
                    StatusCode::FORBIDDEN,
                    "{uri}"
                );
            }
        }
    }
}

#[tokio::test]
async fn operator_routes_need_the_configured_key_in_every_mode() {
    for cloud_mode in [false, true] {
        let state = build_test_state_with(setup_test_db().await, cloud_mode, Some("test-api-key"));
        for uri in OPERATOR_ROUTES {
            for bearer in [None, Some("wrong")] {
                assert_eq!(
                    guarded_status(state.clone(), "GET", uri, bearer).await,
                    StatusCode::UNAUTHORIZED,
                    "cloud {cloud_mode} {uri} {bearer:?}"
                );
            }
            let status = guarded_status(state.clone(), "GET", uri, Some("test-api-key")).await;
            assert!(
                !matches!(status, StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED),
                "cloud {cloud_mode} {uri}: {status}"
            );
        }
    }
}
