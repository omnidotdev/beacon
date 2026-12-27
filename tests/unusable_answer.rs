//! A chat turn never ends on a blank, refused, or broken model answer as if it
//! were a reply: it asks once more where that can help, and otherwise fails
//! with a clear outcome the user can retry, keeping nothing in the history

use std::sync::{Arc, Mutex};

use axum::{Router, extract::State, http::header, response::IntoResponse, routing::post};
use beacon_gateway::agent::answer::{CUT_OFF_NOTE, UnusableAnswer};
use beacon_gateway::agent::{AgentRunConfig, run_agent_turn};
use beacon_gateway::billing::{BillingConfig, BillingState};
use beacon_gateway::db::RefundBudgetRepo;
use beacon_gateway::providers::provisioner::BillingEntity;
use beacon_gateway::{Canvas, DbPool, ToolPolicy, ToolPolicyConfig};
use tokio::sync::{Mutex as AsyncMutex, RwLock};

mod common;
use common::{create_test_session, create_test_user, setup_test_db};

/// Scripted gateway: each chat call takes the next SSE body and records the
/// request it was sent. A charging gateway names each call's charge
/// (`charge-1`, `charge-2`, ...) the way the Synapse gateway does
#[derive(Default)]
struct Script {
    replies: Vec<String>,
    requests: Vec<serde_json::Value>,
    charging: bool,
}

type Shared = Arc<Mutex<Script>>;

async fn chat(State(script): State<Shared>, body: String) -> impl IntoResponse {
    let mut script = script.lock().unwrap();
    script
        .requests
        .push(serde_json::from_str(&body).unwrap_or_default());
    let reply = if script.replies.is_empty() {
        String::new()
    } else {
        script.replies.remove(0)
    };
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, "text/event-stream".parse().unwrap());
    if script.charging {
        let charge_id = format!("charge-{}", script.requests.len());
        headers.insert("x-synapse-charge-id", charge_id.parse().unwrap());
    }
    drop(script);
    (headers, reply)
}

async fn fake_gateway(replies: Vec<String>) -> (String, Shared) {
    fake_charging_gateway(replies, false).await
}

async fn fake_charging_gateway(replies: Vec<String>, charging: bool) -> (String, Shared) {
    let script: Shared = Arc::new(Mutex::new(Script {
        replies,
        requests: Vec::new(),
        charging,
    }));
    let app = Router::new()
        .route("/v1/chat/completions", post(chat))
        .with_state(Arc::clone(&script));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), script)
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

/// A stream that breaks off partway, with no finish and no `[DONE]`
fn broken(text: &str) -> String {
    chunk(&serde_json::json!({ "content": text }), None)
}

/// A call asking for one tool
fn tool_call() -> String {
    let delta = serde_json::json!({ "tool_calls": [{
        "index": 0,
        "id": "call_1",
        "type": "function",
        "function": { "name": "no_such_tool", "arguments": "{}" }
    }]});
    format!(
        "{}{}data: [DONE]\n\n",
        chunk(&delta, None),
        chunk(&serde_json::json!({}), Some("tool_calls"))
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

async fn run(
    replies: Vec<String>,
) -> (
    beacon_gateway::Result<String>,
    Vec<serde_json::Value>,
    usize,
) {
    let db = setup_test_db().await;
    let user = create_test_user(&db, "user-1").await;
    let session = create_test_session(&db, &user.id, "web", "web-1", "test-persona").await;
    let (base_url, script) = fake_gateway(replies).await;
    let state = build_state(db, &base_url, None);

    let config = AgentRunConfig {
        prompt: "What is the capital of France?".to_string(),
        asked: None,
        system_prompt: "You are TestBot.".to_string(),
        model: "test-model".to_string(),
        max_tokens: 256,
        max_iterations: 5,
        session_id: session.id.clone(),
        channel: "web".to_string(),
        keep_turn: true,
        saved_memories: None,
        user_id: user.id.clone(),
        notify: None,
        live_text: false,
        stop: tokio_util::sync::CancellationToken::new(),
        synapse_override: None,
        memory_ai: None,
        attachments: None,
        billed: None,
        mcp_servers: None,
        cron_caller: None,
    };
    let result = run_agent_turn(&state, config).await;
    let stored = state
        .session_repo
        .get_messages(&session.id, 10)
        .await
        .unwrap()
        .len();
    let requests = script.lock().unwrap().requests.clone();
    (result, requests, stored)
}

fn unusable(result: &beacon_gateway::Result<String>) -> Option<UnusableAnswer> {
    match result {
        Err(beacon_gateway::Error::UnusableAnswer(unusable)) => Some(*unusable),
        _ => None,
    }
}

#[tokio::test]
async fn a_blank_answer_is_asked_for_once_more() {
    let (result, requests, stored) =
        run(vec![answer("  \n", "stop"), answer("Paris.", "stop")]).await;
    assert_eq!(result.unwrap(), "Paris.");
    assert_eq!(requests.len(), 2);
    // The retry resends the same conversation, nothing added for the blank answer
    assert_eq!(requests[0]["messages"], requests[1]["messages"]);
    assert_eq!(stored, 2, "the user message and the real reply are kept");
}

#[tokio::test]
async fn a_stray_mark_counts_as_blank() {
    let (result, requests, _) = run(vec![answer("x", "stop"), answer("Paris.", "stop")]).await;
    assert_eq!(result.unwrap(), "Paris.");
    assert_eq!(requests.len(), 2);
}

#[tokio::test]
async fn a_second_blank_answer_fails_the_turn_and_keeps_nothing() {
    let (result, requests, stored) = run(vec![
        answer("", "stop"),
        answer(" ", "stop"),
        answer("never asked", "stop"),
    ])
    .await;
    assert_eq!(unusable(&result), Some(UnusableAnswer::Empty));
    assert_eq!(requests.len(), 2, "asked exactly once more");
    assert_eq!(
        stored, 0,
        "a failed turn leaves no blank reply in the history"
    );
}

#[tokio::test]
async fn a_refusal_is_not_retried() {
    let (result, requests, stored) =
        run(vec![answer("", "content_filter"), answer("Paris.", "stop")]).await;
    assert_eq!(unusable(&result), Some(UnusableAnswer::Refused));
    assert_eq!(requests.len(), 1);
    assert_eq!(stored, 0);
}

#[tokio::test]
async fn a_broken_stream_is_asked_for_once_more() {
    let (result, requests, _) = run(vec![broken("The capi"), answer("Paris.", "stop")]).await;
    assert_eq!(result.unwrap(), "Paris.");
    assert_eq!(requests.len(), 2);
}

#[tokio::test]
async fn a_stream_that_breaks_twice_fails_the_turn() {
    let (result, requests, stored) = run(vec![broken(""), broken("")]).await;
    assert_eq!(unusable(&result), Some(UnusableAnswer::Interrupted));
    assert_eq!(requests.len(), 2);
    assert_eq!(stored, 0);
}

#[tokio::test]
async fn a_cut_off_answer_is_delivered_with_a_note_and_not_retried() {
    let (result, requests, _) = run(vec![answer("Paris is the capital and", "length")]).await;
    let reply = result.unwrap();
    assert!(reply.starts_with("Paris is the capital and"));
    assert!(reply.ends_with(CUT_OFF_NOTE));
    assert_eq!(requests.len(), 1);
}

#[tokio::test]
async fn a_blank_answer_after_tools_retries_without_rerunning_them() {
    let (result, requests, _) = run(vec![
        tool_call(),
        answer("", "stop"),
        answer("Paris.", "stop"),
    ])
    .await;
    assert_eq!(result.unwrap(), "Paris.");
    assert_eq!(requests.len(), 3);
    // The retry carries the same tool result, so the tool ran once
    assert_eq!(requests[1]["messages"], requests[2]["messages"]);
}

#[tokio::test]
async fn a_tool_loop_that_never_answers_fails_the_turn() {
    let (result, requests, stored) = run(vec![tool_call(); 6]).await;
    assert_eq!(unusable(&result), Some(UnusableAnswer::Unfinished));
    assert_eq!(requests.len(), 5, "no more rounds than the turn allows");
    assert_eq!(stored, 0);
}

/// One reversal Beacon asked Aether for
#[derive(Debug, Clone, PartialEq, Eq)]
struct Reversal {
    workspace_id: String,
    charge_id: String,
    reason: String,
}

/// Fake Aether charge reversal: records each request and answers 404 (not
/// settled yet) to the first `not_found` of them
#[derive(Default)]
struct Ledger {
    reversals: Vec<Reversal>,
    not_found: usize,
    service_keys: Vec<String>,
}

type SharedLedger = Arc<Mutex<Ledger>>;

async fn reverse(
    State(ledger): State<SharedLedger>,
    axum::extract::Path((app_id, entity_type, entity_id)): axum::extract::Path<(
        String,
        String,
        String,
    )>,
    headers: axum::http::HeaderMap,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> axum::response::Response {
    assert_eq!(app_id, "beacon");
    assert_eq!(entity_type, "organization");
    let mut ledger = ledger.lock().unwrap();
    ledger.reversals.push(Reversal {
        workspace_id: entity_id,
        charge_id: body["chargeId"].as_str().unwrap_or_default().to_string(),
        reason: body["reason"].as_str().unwrap_or_default().to_string(),
    });
    ledger.service_keys.push(
        headers
            .get("x-service-api-key")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string(),
    );
    let settled = ledger.not_found == 0;
    ledger.not_found = ledger.not_found.saturating_sub(1);
    drop(ledger);
    if !settled {
        return (
            axum::http::StatusCode::NOT_FOUND,
            "{\"error\":\"Charge not found\"}",
        )
            .into_response();
    }
    axum::Json(serde_json::json!({ "amount": 0.01, "balance": 1.0, "duplicate": false }))
        .into_response()
}

async fn fake_aether(not_found: usize) -> (url::Url, SharedLedger) {
    let ledger: SharedLedger = Arc::new(Mutex::new(Ledger {
        not_found,
        ..Ledger::default()
    }));
    let app = Router::new()
        .route(
            "/credits/{app_id}/{entity_type}/{entity_id}/reverse",
            post(reverse),
        )
        .with_state(Arc::clone(&ledger));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}/").parse().unwrap(), ledger)
}

/// How a billed turn's world is set up
#[derive(Default)]
struct Billed {
    /// Reversals Aether cannot find before it finds them
    not_found: usize,
    /// Failed turns already refunded to the workspace today
    refunded_turns_today: i64,
}

/// Run one managed turn billed to workspace `ws-1` against a charging
/// gateway, wait for its refunds, and return the result and the reversals
async fn run_billed(
    replies: Vec<String>,
    billed: Billed,
) -> (beacon_gateway::Result<String>, Vec<Reversal>, usize) {
    let db = setup_test_db().await;
    let user = create_test_user(&db, "user-1").await;
    let session = create_test_session(&db, &user.id, "web", "web-1", "test-persona").await;
    let (base_url, script) = fake_charging_gateway(replies, true).await;
    let (aether_url, ledger) = fake_aether(billed.not_found).await;

    let budget = RefundBudgetRepo::new(db.clone());
    for _ in 0..billed.refunded_turns_today {
        assert!(
            budget
                .claim("ws-1", 1, true, chrono::Utc::now())
                .await
                .unwrap()
        );
    }

    let billing = BillingState::from_config(BillingConfig {
        base_url: aether_url,
        service_api_key: secrecy::SecretString::from("beacon-service-key".to_string()),
        cache_ttl_secs: 60,
        auth_base_url: None,
        gatekeeper_service_key: None,
    })
    .unwrap()
    .with_refund_budget(budget)
    .with_refund_retry_delays(vec![std::time::Duration::from_millis(20); 3]);
    let state = build_state(db, &base_url, Some(billing));

    let config = AgentRunConfig {
        prompt: "What is the capital of France?".to_string(),
        asked: None,
        system_prompt: "You are TestBot.".to_string(),
        model: "test-model".to_string(),
        max_tokens: 256,
        max_iterations: 5,
        session_id: session.id.clone(),
        channel: "web".to_string(),
        keep_turn: true,
        saved_memories: None,
        user_id: user.id.clone(),
        notify: None,
        live_text: false,
        stop: tokio_util::sync::CancellationToken::new(),
        synapse_override: None,
        memory_ai: None,
        attachments: None,
        billed: Some(BillingEntity::organization("ws-1")),
        mcp_servers: None,
        cron_caller: None,
    };
    let result = run_agent_turn(&state, config).await;
    state
        .billing_state
        .as_ref()
        .unwrap()
        .refunds_settled()
        .await;

    let calls = script.lock().unwrap().requests.len();
    let ledger = ledger.lock().unwrap();
    assert!(
        ledger
            .service_keys
            .iter()
            .all(|key| key == "beacon-service-key"),
        "every reversal is sent with Beacon's service key"
    );
    (result, ledger.reversals.clone(), calls)
}

fn reversal(charge_id: &str, reason: &str) -> Reversal {
    Reversal {
        workspace_id: "ws-1".to_string(),
        charge_id: charge_id.to_string(),
        reason: reason.to_string(),
    }
}

#[tokio::test]
async fn a_kept_retry_refunds_only_the_discarded_first_answer() {
    let (result, reversals, calls) = run_billed(
        vec![answer(" ", "stop"), answer("Paris.", "stop")],
        Billed::default(),
    )
    .await;
    assert_eq!(result.unwrap(), "Paris.");
    assert_eq!(calls, 2);
    assert_eq!(reversals, vec![reversal("charge-1", "answer_retried")]);
}

#[tokio::test]
async fn a_turn_that_fails_twice_refunds_both_calls() {
    let (result, reversals, _) = run_billed(
        vec![answer("", "stop"), answer("x", "stop")],
        Billed::default(),
    )
    .await;
    assert_eq!(unusable(&result), Some(UnusableAnswer::Empty));
    assert_eq!(
        reversals,
        vec![
            reversal("charge-1", "answer_failed"),
            reversal("charge-2", "answer_failed"),
        ]
    );
}

#[tokio::test]
async fn a_failed_turn_refunds_its_tool_rounds_too() {
    let (result, reversals, _) =
        run_billed(vec![tool_call(), broken(""), broken("")], Billed::default()).await;
    assert_eq!(unusable(&result), Some(UnusableAnswer::Interrupted));
    assert_eq!(
        reversals,
        vec![
            reversal("charge-1", "answer_failed"),
            reversal("charge-2", "answer_failed"),
            reversal("charge-3", "answer_failed"),
        ]
    );
}

#[tokio::test]
async fn a_spent_refund_budget_keeps_the_charges() {
    let (result, reversals, calls) = run_billed(
        vec![answer("", "stop"), answer("", "stop")],
        Billed {
            refunded_turns_today: beacon_gateway::db::refund_budget::MAX_REFUNDED_TURNS_PER_DAY,
            ..Billed::default()
        },
    )
    .await;
    assert_eq!(unusable(&result), Some(UnusableAnswer::Empty));
    assert_eq!(calls, 2);
    assert!(
        reversals.is_empty(),
        "past the daily budget the charges stand"
    );
}

#[tokio::test]
async fn a_refusal_keeps_its_charge() {
    let (result, reversals, _) =
        run_billed(vec![answer("", "content_filter")], Billed::default()).await;
    assert_eq!(unusable(&result), Some(UnusableAnswer::Refused));
    assert!(reversals.is_empty());
}

#[tokio::test]
async fn a_delivered_answer_keeps_its_charges() {
    let (result, reversals, _) = run_billed(
        vec![tool_call(), answer("Paris is the capital and", "length")],
        Billed::default(),
    )
    .await;
    assert!(result.unwrap().ends_with(CUT_OFF_NOTE));
    assert!(
        reversals.is_empty(),
        "a cut-off reply delivered with a note is kept"
    );
}

#[tokio::test]
async fn a_charge_not_settled_yet_is_tried_again() {
    let (result, reversals, _) = run_billed(
        vec![answer("", "stop"), answer("Paris.", "stop")],
        Billed {
            not_found: 2,
            ..Billed::default()
        },
    )
    .await;
    assert_eq!(result.unwrap(), "Paris.");
    // Two misses, then the reversal lands, always on the same charge id
    assert_eq!(reversals, vec![reversal("charge-1", "answer_retried"); 3]);
}

#[tokio::test]
async fn a_charge_never_found_stops_after_a_few_tries() {
    let (_, reversals, _) = run_billed(
        vec![answer("", "stop"), answer("Paris.", "stop")],
        Billed {
            not_found: 100,
            ..Billed::default()
        },
    )
    .await;
    assert_eq!(reversals.len(), 4, "the first try and three more");
}
