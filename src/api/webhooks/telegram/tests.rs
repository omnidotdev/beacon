//! A Telegram message is handled only for a sender the DM policy lets in,
//! whatever happens while checking, and a button press is checked against
//! the person who pressed it

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use tokio::sync::{Mutex, RwLock};

use super::pressed_message;
use super::process::process_telegram_message;
use super::types::{TelegramCallbackQuery, TelegramMessage};
use crate::channels::TelegramChannel;
use crate::security::{DmPolicy, PairingManager};
use crate::{Canvas, DbPool, ToolPolicy, ToolPolicyConfig};

/// The bot that posts buttons, and two people
const BOT_ID: i64 = 999;
const PAIRED: i64 = 42;
const UNPAIRED: i64 = 43;

/// A fake answering every request with `body`, counting them
async fn counting(body: serde_json::Value) -> (String, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let app = Router::new().fallback(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        let body = body.clone();
        async move { axum::Json(body) }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), calls)
}

/// A gateway whose model calls go to `synapse_url` and whose bot talks to
/// `telegram_url`, with `pairing` deciding who gets in
fn state(
    db: DbPool,
    synapse_url: &str,
    telegram_url: &str,
    pairing: PairingManager,
) -> Arc<crate::api::ApiState> {
    use crate::db::{MemoryRepo, SessionRepo, SkillRepo, UserRepo};

    let synapse = Arc::new(synapse_client::SynapseClient::new(synapse_url).unwrap());
    let telegram = TelegramChannel::new("123:test-token".to_string()).with_api_origin(telegram_url);

    let tool_policy = Arc::new(ToolPolicy::new(&ToolPolicyConfig::default()));
    let session_repo = SessionRepo::new(db.clone());
    let user_repo = UserRepo::new(db.clone());
    let memory_repo = MemoryRepo::new(db.clone());
    let skill_repo = SkillRepo::new(db.clone());

    let browser = crate::api::browser::default_browser();
    let canvas = Arc::new(Mutex::new(Canvas::new()));

    let telegram_group_repo = crate::db::TelegramGroupConfigRepo::new(db.clone());
    let db_for_harness = db.clone();

    Arc::new(crate::api::ApiState {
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
        telegram: Some(telegram),
        teams: None,
        webhook_auth: crate::api::webhooks::WebhookAuth::default(),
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
        node_registry: Arc::new(Mutex::new(crate::nodes::NodeRegistry::new())),
        plugin_manager: Arc::new(Mutex::new(crate::plugins::PluginManager::new())),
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
        ws_senders: Some(Arc::new(RwLock::new(HashMap::new()))),
        account_closures: crate::api::websocket::AccountClosures::default(),
        billing_state: None,
        skill_filter: crate::skills::SkillFilter::default(),
        voice_enabled: false,
        skills_config: crate::config::SkillsConfig::default(),
        active_persona: Arc::new(RwLock::new(crate::api::ActivePersona {
            id: "test-persona".to_string(),
            name: "TestBot".to_string(),
            system_prompt: None,
        })),
        hook_manager: None,
        pairing_manager: Some(Arc::new(pairing)),
        attachment_processor: None,
        telegram_dedup: Arc::new(std::sync::Mutex::new(
            crate::channels::UpdateDedup::default(),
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
        adapter_registry: Arc::new(crate::agent::AdapterRegistry::new()),
        harness_session_repo: crate::agent::HarnessSessionRepo::new(db_for_harness),
    })
}

/// A message from `from` in a chat of `chat_type`
fn message(from: i64, is_bot: bool, chat_type: &str, text: &str) -> TelegramMessage {
    serde_json::from_value(serde_json::json!({
        "message_id": 7,
        "chat": { "id": -100, "type": chat_type },
        "from": { "id": from, "is_bot": is_bot, "first_name": "Someone" },
        "text": text,
        "date": 0
    }))
    .unwrap()
}

/// `presser` pressing a button the bot posted in a group
fn press(presser: i64) -> TelegramMessage {
    let callback: TelegramCallbackQuery = serde_json::from_value(serde_json::json!({
        "id": "cb-1",
        "from": { "id": presser, "is_bot": false, "first_name": "Presser" },
        "message": serde_json::to_value(message(BOT_ID, true, "supergroup", "Pick one")).unwrap(),
        "data": "option-a"
    }))
    .unwrap();
    pressed_message(callback.message.unwrap(), callback.from)
}

/// Run one message through the handler and count the model calls it made
async fn model_calls(pairing: PairingManager, message: TelegramMessage, text: &str) -> usize {
    let db = crate::db::init_memory().await.unwrap();
    let (synapse_url, synapse_calls) = counting(serde_json::json!({})).await;
    let (telegram_url, _) = counting(serde_json::json!({ "ok": true, "result": true })).await;
    let state = state(db, &synapse_url, &telegram_url, pairing);

    // A turn that got through may fail on the fake model's answer; only
    // whether it reached the model matters here
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        process_telegram_message(state, message, text.to_string(), false, None),
    )
    .await;
    synapse_calls.load(Ordering::SeqCst)
}

/// A pairing manager whose store cannot be read or written
async fn broken_pairing() -> PairingManager {
    let db = crate::db::init_memory().await.unwrap();
    sqlx::query("DROP TABLE paired_users")
        .execute(db.pool())
        .await
        .unwrap();
    PairingManager::new(DmPolicy::Pairing, db)
}

/// A pairing manager on its own store, with `paired` already paired
async fn pairing_with(paired: &[i64]) -> PairingManager {
    let pairing = PairingManager::new(DmPolicy::Pairing, crate::db::init_memory().await.unwrap());
    for id in paired {
        pairing
            .add_to_allowlist(&id.to_string(), "telegram")
            .await
            .unwrap();
    }
    pairing
}

#[tokio::test]
async fn an_unpaired_sender_is_dropped_when_pairing_cannot_be_checked() {
    let calls = model_calls(
        broken_pairing().await,
        message(UNPAIRED, false, "private", "hello there"),
        "hello there",
    )
    .await;
    assert_eq!(calls, 0);
}

#[tokio::test]
async fn a_paired_sender_reaches_the_model() {
    let calls = model_calls(
        pairing_with(&[PAIRED]).await,
        message(PAIRED, false, "private", "hello there"),
        "hello there",
    )
    .await;
    assert!(calls > 0);
}

#[tokio::test]
async fn a_button_press_is_checked_against_the_person_who_pressed_it() {
    // The bot itself is paired, so checking it would let anyone in
    let calls = model_calls(pairing_with(&[BOT_ID]).await, press(UNPAIRED), "option-a").await;
    assert_eq!(calls, 0);

    let calls = model_calls(pairing_with(&[PAIRED]).await, press(PAIRED), "option-a").await;
    assert!(calls > 0);
}
