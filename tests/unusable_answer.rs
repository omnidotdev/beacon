//! A chat turn never ends on a blank, refused, or broken model answer as if it
//! were a reply: it asks once more where that can help, and otherwise fails
//! with a clear outcome the user can retry, keeping nothing in the history

use std::sync::{Arc, Mutex};

use axum::{Router, extract::State, http::header, response::IntoResponse, routing::post};
use beacon_gateway::agent::answer::{CUT_OFF_NOTE, UnusableAnswer};
use beacon_gateway::agent::{AgentRunConfig, run_agent_turn};
use beacon_gateway::{Canvas, DbPool, ToolPolicy, ToolPolicyConfig};
use tokio::sync::{Mutex as AsyncMutex, RwLock};

mod common;
use common::{create_test_session, create_test_user, setup_test_db};

/// Scripted gateway: each chat call takes the next SSE body and records the
/// request it was sent
#[derive(Default)]
struct Script {
    replies: Vec<String>,
    requests: Vec<serde_json::Value>,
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
    ([(header::CONTENT_TYPE, "text/event-stream")], reply)
}

async fn fake_gateway(replies: Vec<String>) -> (String, Shared) {
    let script: Shared = Arc::new(Mutex::new(Script {
        replies,
        requests: Vec::new(),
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

fn build_state(db: DbPool, base_url: &str) -> Arc<beacon_gateway::api::ApiState> {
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
        persona_knowledge: vec![],
        max_context_tokens: 8000,
        knowledge_cache_dir: std::path::PathBuf::from("/tmp/test-knowledge-cache"),
        cloud_mode: false,
        rate_limiter: None,
        ws_senders: None,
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
    let state = build_state(db, &base_url);

    let config = AgentRunConfig {
        prompt: "What is the capital of France?".to_string(),
        system_prompt: "You are TestBot.".to_string(),
        model: "test-model".to_string(),
        max_tokens: 256,
        max_iterations: 5,
        session_id: session.id.clone(),
        user_id: user.id.clone(),
        notify: None,
        synapse_override: None,
        memory_ai: None,
        attachments: None,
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
