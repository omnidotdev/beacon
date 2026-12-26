//! Vortex webhook handler for scheduled job callbacks

use std::sync::Arc;

use axum::{
    Json,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use serde::{Deserialize, Serialize};

use crate::agent::{AgentRunConfig, run_agent_turn};
use crate::api::ApiState;
use crate::context::ContextBuilder;
use crate::db::{MessageRole, TurnMemories};

/// Vortex callback payload
#[derive(Debug, Deserialize)]
pub struct VortexCallback {
    /// Unique identifier for the schedule
    pub schedule_id: String,
    /// Action type to execute
    pub action: String,
    /// Action-specific payload data
    pub payload: serde_json::Value,
    /// ISO 8601 timestamp when the job fired
    pub fired_at: String,
}

/// Vortex webhook response
#[derive(Serialize)]
pub struct VortexResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Payload for the `agent_run` action
#[derive(Debug, Deserialize)]
pub struct AgentRunPayload {
    pub user_id: String,
    pub prompt: String,
    pub channel: String,
    pub channel_id: String,
    #[serde(default)]
    pub max_iterations: Option<u32>,
    /// Optional persona override (defaults to `state.persona_id`)
    #[serde(default)]
    pub persona_id: Option<String>,
    /// The configured agent to run as: its persona, skills, model and MCP
    /// servers (defaults to the daemon's own)
    #[serde(default)]
    pub agent: Option<String>,
}

/// Channel to deliver agent results to
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryChannel {
    Telegram,
    Discord,
    Slack,
    WsPush,
}

impl std::str::FromStr for DeliveryChannel {
    type Err = crate::Error;

    fn from_str(s: &str) -> crate::Result<Self> {
        match s {
            "telegram" => Ok(Self::Telegram),
            "discord" => Ok(Self::Discord),
            "slack" => Ok(Self::Slack),
            "ws_push" => Ok(Self::WsPush),
            other => Err(crate::Error::Config(format!(
                "unknown delivery channel: {other}"
            ))),
        }
    }
}

/// Tool rounds a scheduled agent run takes when the schedule names none
const DEFAULT_AGENT_RUN_ITERATIONS: u32 = 10;

/// Most tool rounds a scheduled agent run may take. A run is unattended and
/// billed to the user it names, so the schedule's own figure is never trusted
/// past this
const MAX_AGENT_RUN_ITERATIONS: u32 = 10;

/// The tool rounds a scheduled run gets: the requested figure, kept between
/// one and [`MAX_AGENT_RUN_ITERATIONS`]
fn agent_run_iterations(requested: Option<u32>) -> u32 {
    requested
        .unwrap_or(DEFAULT_AGENT_RUN_ITERATIONS)
        .clamp(1, MAX_AGENT_RUN_ITERATIONS)
}

/// Check where a run's result may go before any work runs. A socket push
/// reaches whoever holds the connection keyed by `channel_id`, so it may only
/// be the run's own user, never another person's socket
fn check_delivery(payload: &AgentRunPayload) -> crate::Result<DeliveryChannel> {
    let channel: DeliveryChannel = payload.channel.parse()?;
    if channel == DeliveryChannel::WsPush && payload.channel_id != payload.user_id {
        return Err(crate::Error::Config(
            "ws_push may only deliver to the run's own user".to_string(),
        ));
    }
    Ok(channel)
}

/// Env var holding the secret Vortex signs these callbacks with
pub const SECRET_VAR: &str = "VORTEX_WEBHOOK_SECRET";

/// Header Vortex puts its signature in
const SIGNATURE_HEADER: &str = "x-vortex-signature";

/// The signing secret, read once from the environment
#[must_use]
pub fn secret() -> Option<&'static str> {
    static SECRET: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    SECRET
        .get_or_init(|| super::signature::secret_from_env(SECRET_VAR))
        .as_deref()
}

fn refuse(status: StatusCode, error: &str) -> (StatusCode, Json<VortexResponse>) {
    (
        status,
        Json(VortexResponse {
            ok: false,
            error: Some(error.to_string()),
        }),
    )
}

/// Take a callback only when it carries Vortex's signature over the raw body,
/// then read it. Nothing in the body is looked at before the signature passes
fn accept(
    headers: &HeaderMap,
    body: &[u8],
    secret: Option<&str>,
) -> Result<VortexCallback, (StatusCode, &'static str)> {
    super::signature::verify(headers, SIGNATURE_HEADER, body, secret)?;
    serde_json::from_slice(body).map_err(|_| (StatusCode::BAD_REQUEST, "invalid body"))
}

/// Handle Vortex webhook callback
///
/// A callback runs work as the user it names (an agent turn, a reminder), so
/// it is taken only with Vortex's signature (`x-vortex-signature`, hex
/// HMAC-SHA256 of the raw body under `VORTEX_WEBHOOK_SECRET`). Unsigned or
/// badly signed calls are refused, and so is every call when no secret is set
pub async fn handle_vortex_callback(
    State(state): State<Arc<ApiState>>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<VortexResponse>) {
    let callback = match accept(&headers, &body, secret()) {
        Ok(callback) => callback,
        Err((status, error)) => {
            tracing::warn!(%status, error, "Vortex callback refused");
            return refuse(status, error);
        }
    };

    tracing::info!(
        schedule_id = %callback.schedule_id,
        action = %callback.action,
        fired_at = %callback.fired_at,
        "Vortex callback received"
    );

    let result = match callback.action.as_str() {
        "remind" => handle_remind(&state, &callback).await,
        "check_in" => handle_check_in(&state, &callback).await,
        "agent_run" => handle_agent_run(&state, &callback).await,
        _ => {
            tracing::warn!(action = %callback.action, "unknown Vortex action");
            Ok(())
        }
    };

    match result {
        Ok(()) => (
            StatusCode::OK,
            Json(VortexResponse {
                ok: true,
                error: None,
            }),
        ),
        Err(e) => {
            tracing::error!(error = %e, "Vortex callback handler failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(VortexResponse {
                    ok: false,
                    error: Some(e.to_string()),
                }),
            )
        }
    }
}

/// Handle remind action
async fn handle_remind(state: &ApiState, callback: &VortexCallback) -> crate::Result<()> {
    let user_id = callback
        .payload
        .get("user_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| crate::Error::Config("missing user_id in remind payload".to_string()))?;

    let message = callback
        .payload
        .get("message")
        .and_then(|v| v.as_str())
        .ok_or_else(|| crate::Error::Config("missing message in remind payload".to_string()))?;

    let channel = callback
        .payload
        .get("channel")
        .and_then(|v| v.as_str())
        .unwrap_or("telegram");

    let channel_id = callback.payload.get("channel_id").and_then(|v| v.as_str());

    tracing::info!(
        user_id = %user_id,
        channel = %channel,
        message = %message,
        "processing remind action"
    );

    // Route to appropriate channel
    match channel {
        "telegram" => {
            let Some(telegram) = &state.telegram else {
                return Err(crate::Error::Channel("Telegram not configured".to_string()));
            };

            let chat_id = channel_id
                .ok_or_else(|| crate::Error::Config("missing channel_id for Telegram".to_string()))?
                .parse::<i64>()
                .map_err(|e| crate::Error::Config(format!("invalid Telegram chat_id: {e}")))?;

            telegram.send_message(chat_id, message, None).await?;
        }
        _ => {
            tracing::warn!(channel = %channel, "unsupported channel for remind");
        }
    }

    Ok(())
}

/// Handle `check_in` action
///
/// # Errors
///
/// Returns error if the check-in cannot be generated or delivered
#[allow(clippy::too_many_lines)]
pub async fn handle_check_in(state: &ApiState, callback: &VortexCallback) -> crate::Result<()> {
    let user_id = callback
        .payload
        .get("user_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| crate::Error::Config("missing user_id in check_in payload".to_string()))?;

    let channel = callback
        .payload
        .get("channel")
        .and_then(|v| v.as_str())
        .unwrap_or("telegram");

    let channel_id = callback.payload.get("channel_id").and_then(|v| v.as_str());

    let prompt = callback
        .payload
        .get("prompt")
        .and_then(|v| v.as_str())
        .unwrap_or("Hey, just checking in. How are you doing?");

    tracing::info!(
        user_id = %user_id,
        channel = %channel,
        "processing check_in action"
    );

    // A check-in never creates its user: one that is unknown (its account
    // was deleted, or it never chatted here) is skipped
    let Some(user) = state.user_repo.find(user_id).await? else {
        tracing::info!(channel = %channel, "check-in skipped: user not found");
        return Ok(());
    };

    // Cloud mode runs on the user's product-scoped managed key (never the
    // shared client); self-hosted uses the local client
    let (check_in_client, check_in_model) = if state.cloud_mode {
        match crate::api::managed::managed_client(state, user_id).await {
            Ok(managed) => (Some(managed.client), managed.default_model),
            Err(e) => {
                tracing::warn!(error = ?e, "check-in: managed AI unavailable, sending the plain prompt");
                (None, state.llm_model.clone())
            }
        }
    } else {
        (state.synapse.clone(), state.llm_model.clone())
    };

    // Generate check-in message via Synapse if available
    let check_in_message = if let Some(synapse) = &check_in_client {
        // Find or create session for this channel
        let channel_id_str = channel_id.unwrap_or(user_id);
        let session = state
            .session_repo
            .find_or_create(&user.id, channel, channel_id_str, &state.persona_id)
            .await?;

        // Build context with memory
        let context_config = crate::api::ApiServer::context_config(
            &state.persona_id,
            state.persona_system_prompt.clone(),
        );
        let context_builder = ContextBuilder::new(context_config);
        let built_context = context_builder
            .build_with_memory(
                &session.id,
                &user.id,
                user.life_json_path.as_deref(),
                &state.session_repo,
                &state.user_repo,
                Some((&state.memory_repo, prompt)),
            )
            .await;

        let augmented_prompt = built_context
            .as_ref()
            .map_or_else(|_| prompt.to_string(), |ctx| ctx.format_prompt(prompt));

        let request = synapse_client::ChatRequest {
            model: check_in_model,
            messages: vec![
                synapse_client::Message::system(&state.system_prompt_with_skills(None).await),
                synapse_client::Message::user(&augmented_prompt),
            ],
            stream: false,
            temperature: None,
            top_p: None,
            max_tokens: Some(state.llm_max_tokens),
            stop: None,
            tools: None,
            tool_choice: None,
        };

        match synapse.chat_completion(&request).await {
            Ok(resp) => {
                let response = crate::agent::answer::completion_reply(&resp);
                // Store assistant response
                if let Err(e) = state
                    .session_repo
                    .add_message(&session.id, MessageRole::Assistant, &response)
                    .await
                {
                    tracing::warn!(error = %e, "failed to store check-in message");
                }
                response
            }
            Err(e) => {
                tracing::error!(error = %e, "synapse error during check-in");
                prompt.to_string()
            }
        }
    } else {
        prompt.to_string()
    };

    // Send via appropriate channel
    match channel {
        "telegram" => {
            let Some(telegram) = &state.telegram else {
                return Err(crate::Error::Channel("Telegram not configured".to_string()));
            };

            let chat_id = channel_id
                .ok_or_else(|| crate::Error::Config("missing channel_id for Telegram".to_string()))?
                .parse::<i64>()
                .map_err(|e| crate::Error::Config(format!("invalid Telegram chat_id: {e}")))?;

            telegram
                .send_message(chat_id, &check_in_message, None)
                .await?;
        }
        _ => {
            tracing::warn!(channel = %channel, "unsupported channel for check_in");
        }
    }

    Ok(())
}

/// Handle `agent_run` action — runs a full agentic turn and delivers the result to a channel
///
/// # Errors
///
/// Returns error if the payload is invalid, the delivery would reach another
/// user, or the run fails
pub async fn handle_agent_run(state: &ApiState, callback: &VortexCallback) -> crate::Result<()> {
    let payload: AgentRunPayload = serde_json::from_value(callback.payload.clone())
        .map_err(|e| crate::Error::Config(format!("invalid agent_run payload: {e}")))?;
    run_agent_job(state, payload).await
}

/// Run one scheduled agent turn and deliver its answer. Vortex callbacks and
/// the local scheduler both run jobs here, so they check, bill and deliver
/// the same way
///
/// # Errors
///
/// Returns error if the delivery would reach another user, the agent is not
/// configured, or the run fails
pub async fn run_agent_job(state: &ApiState, payload: AgentRunPayload) -> crate::Result<()> {
    tracing::info!(
        user_id = %payload.user_id,
        channel = %payload.channel,
        agent = payload.agent.as_deref().unwrap_or("default"),
        "processing agent_run action"
    );

    // Refuse a delivery that would reach someone else before anything is
    // spent on the run
    let delivery_channel = check_delivery(&payload)?;

    // An unknown agent is refused before anything is spent on the run
    let scope = JobScope::resolve(state, &payload)?;
    let agent = scope.agent;
    let persona_id = scope.persona_id;

    // Find or create user. A deleted account is never created again: the
    // run is skipped
    let user = match state.user_repo.find_or_create(&payload.user_id).await {
        Ok(user) => user,
        Err(crate::Error::AccountDeleted) => {
            tracing::info!(channel = %payload.channel, "scheduled run skipped: account deleted");
            return Ok(());
        }
        Err(e) => return Err(e),
    };

    // Find or create session for this channel: the run's context comes
    // from its history
    let session = scope.session(state, &user.id, &payload).await?;

    // Build context with memory
    let context_config =
        crate::api::ApiServer::context_config(persona_id, scope.persona_system_prompt);
    let context_builder = ContextBuilder::new(context_config);
    let built_context = context_builder
        .build_with_memory(
            &session.id,
            &user.id,
            user.life_json_path.as_deref(),
            &state.session_repo,
            &state.user_repo,
            Some((&state.memory_repo, &payload.prompt)),
        )
        .await;

    let augmented_prompt = built_context.as_ref().map_or_else(
        |_| payload.prompt.clone(),
        |ctx| ctx.format_prompt(&payload.prompt),
    );

    let max_iterations = agent_run_iterations(payload.max_iterations);

    // Cloud mode runs on the user's product-scoped managed key; there is no
    // shared-key fallback for managed traffic
    let (synapse_override, model) = if state.cloud_mode {
        let managed = crate::api::managed::managed_client(state, &payload.user_id)
            .await
            .map_err(|e| crate::Error::Agent(format!("managed AI unavailable: {e:?}")))?;
        (Some(managed.client), managed.default_model)
    } else {
        let model = agent
            .and_then(|a| a.model_override.clone())
            .unwrap_or_else(|| state.llm_model.clone());
        (None, model)
    };

    let memory_ai = crate::api::managed::memory_ai_for(
        state,
        Some(&payload.user_id),
        synapse_override.as_ref(),
    )
    .await;

    // The workspace the managed run bills, for refunding charges it could not
    // use (a cache read: the managed key just resolved it)
    let billed = match &state.billing_state {
        Some(billing) if state.cloud_mode => billing.workspaces.entity_for(&payload.user_id).await,
        _ => None,
    };

    // The memories the run stores, sourced to its own session until its
    // turn is kept, and then moved with the turn
    let saved_memories = crate::tools::memory::SavedMemories::default();
    let agent_config = AgentRunConfig {
        prompt: augmented_prompt,
        system_prompt: scope.system_prompt,
        model,
        max_tokens: state.llm_max_tokens,
        max_iterations,
        session_id: session.id.clone(),
        channel: payload.channel.clone(),
        // Kept below, once it is known where the result was delivered
        keep_turn: false,
        saved_memories: Some(saved_memories.clone()),
        user_id: user.id.clone(),
        notify: None,
        synapse_override,
        memory_ai,
        attachments: None,
        billed,
        mcp_servers: agent.and_then(|a| a.mcp_servers.clone()),
        cron_caller: None,
    };

    let (result, answered) = run_scheduled_turn(state, agent_config, &payload.user_id).await?;

    // Only an answer is kept, as for any turn, and only the prompt as asked:
    // the context it was sent with is never part of the history
    let turn = answered.then(|| ScheduledTurn {
        session_id: &session.id,
        prompt: &payload.prompt,
        reply: &result,
        memories: saved_memories.lock().map(|m| m.clone()).unwrap_or_default(),
    });

    if delivery_channel == DeliveryChannel::WsPush {
        push_scheduled_result(state, &user.id, &result, turn).await;
        return Ok(());
    }
    if let Some(turn) = turn {
        keep_turn(state, turn.session_id, &turn).await;
    }

    // Deliver result to the specified channel
    deliver_agent_result(state, delivery_channel, &payload.channel_id, &result).await
}

/// Who a scheduled run runs as: the configured agent it names, if any, and
/// the persona and prompt that follow from it
struct JobScope<'a> {
    agent: Option<&'a crate::agent::AgentConfig>,
    persona_id: &'a str,
    persona_system_prompt: Option<String>,
    system_prompt: String,
}

impl<'a> JobScope<'a> {
    /// The agent's own persona and skills, else the payload's persona, else
    /// the daemon's. An agent that is not configured is refused
    fn resolve(state: &'a ApiState, payload: &'a AgentRunPayload) -> crate::Result<Self> {
        let agent = match payload.agent.as_deref() {
            Some(id) => Some(
                state
                    .agent_scopes
                    .agent(id)
                    .ok_or_else(|| crate::Error::Config(format!("unknown agent: {id}")))?,
            ),
            None => None,
        };

        let Some(scoped) = agent.and_then(|a| state.agent_scopes.prompt(a.id.as_str())) else {
            return Ok(Self {
                agent,
                persona_id: payload.persona_id.as_deref().unwrap_or(&state.persona_id),
                persona_system_prompt: state.persona_system_prompt.clone(),
                system_prompt: state.persona_system_prompt.clone().unwrap_or_default(),
            });
        };

        Ok(Self {
            agent,
            persona_id: &scoped.persona_id,
            persona_system_prompt: scoped.persona_system_prompt.clone(),
            system_prompt: scoped.system_prompt.clone(),
        })
    }

    /// The run's session on its channel: the agent's own when it names one
    async fn session(
        &self,
        state: &ApiState,
        user_id: &str,
        payload: &AgentRunPayload,
    ) -> crate::Result<crate::db::Session> {
        let (channel, channel_id) = (payload.channel.as_str(), payload.channel_id.as_str());
        match self.agent {
            Some(agent) => {
                state
                    .session_repo
                    .find_or_create_with_agent(
                        user_id,
                        channel,
                        channel_id,
                        self.persona_id,
                        agent.id.as_str(),
                    )
                    .await
            }
            None => {
                state
                    .session_repo
                    .find_or_create(user_id, channel, channel_id, self.persona_id)
                    .await
            }
        }
    }
}

/// Run a scheduled turn, returning what to deliver and whether it is an
/// answer. A gateway refusal (out of credits, unavailable) is delivered to
/// the channel as a user-facing notice instead of failing silently, but is
/// never kept as a turn
async fn run_scheduled_turn(
    state: &ApiState,
    config: AgentRunConfig,
    user_id: &str,
) -> crate::Result<(String, bool)> {
    match run_agent_turn(state, config).await {
        Ok(text) => Ok((text, true)),
        // A run that ended without a usable answer still tells the user so
        Err(crate::Error::UnusableAnswer(unusable)) => {
            Ok((unusable.user_message().to_string(), false))
        }
        Err(e) => match crate::billing::gateway_error::classify(&e.to_string()) {
            Some(failure) => {
                if state.cloud_mode {
                    crate::api::managed::note_gateway_failure(state, user_id, failure).await;
                }
                Ok((failure.user_message(), false))
            }
            None => Err(e),
        },
    }
}

/// A scheduled run's finished turn, to keep once it is delivered
struct ScheduledTurn<'a> {
    /// The run's own session, where the turn stays unless it joins a chat
    session_id: &'a str,
    prompt: &'a str,
    reply: &'a str,
    /// The memories the run stored, which move with the turn
    memories: Vec<String>,
}

/// Keep `turn` in the session `session_id`, never failing the run: a
/// failed callback would run, and bill, it again. Returns whether it was
/// kept (a session deleted meanwhile gets nothing)
async fn keep_turn(state: &ApiState, session_id: &str, turn: &ScheduledTurn<'_>) -> bool {
    match state
        .session_repo
        .add_turn(
            session_id,
            turn.prompt,
            turn.reply,
            TurnMemories {
                session_id: turn.session_id,
                ids: &turn.memories,
            },
        )
        .await
    {
        Ok(kept) => kept,
        Err(e) => {
            tracing::warn!(error = %e, "could not keep a scheduled turn");
            false
        }
    }
}

/// Push a scheduled result to the user's web chat socket, then keep its
/// turn. The turn joins the chat the socket has open only once the result
/// was handed to that socket and the server holds a session for the chat,
/// so the server never keeps a result in a chat the user did not get it in.
/// Otherwise, or if the chat is deleted meanwhile, it stays in the run's
/// own session
async fn push_scheduled_result(
    state: &ApiState,
    user_id: &str,
    message: &str,
    turn: Option<ScheduledTurn<'_>>,
) {
    // Taken once, and let go of before sending: never wait on a slow socket
    // while holding the registry
    let target = if let Some(senders) = &state.ws_senders {
        senders.read().await.get(user_id).cloned()
    } else {
        tracing::warn!("ws_push: ws_senders not configured in ApiState");
        None
    };
    let Some(target) = target else {
        tracing::warn!(user_id, "ws_push: no active connection");
        if let Some(turn) = turn {
            keep_turn(state, turn.session_id, &turn).await;
        }
        return;
    };

    // Only a socket whose turns run as this user, on a chat the server holds
    let chat = if target.user_id == user_id && turn.is_some() {
        match state
            .session_repo
            .find_web_conversation(user_id, &target.conversation_id)
            .await
        {
            Ok(chat) => chat,
            Err(e) => {
                tracing::warn!(error = %e, "ws_push: could not look up the open chat");
                None
            }
        }
    } else {
        None
    };

    // Its own frame type, so a push during a reply never becomes part of it
    let pushed = crate::api::websocket::WsOutgoing::Pushed {
        conversation_id: chat.as_ref().map(|chat| chat.channel_id.clone()),
        content: message.to_string(),
    };
    let delivered = target.sender.send(pushed).await.is_ok();
    if !delivered {
        tracing::warn!(user_id, "ws_push: client disconnected");
    }

    let Some(turn) = turn else { return };
    if let Some(chat) = chat.filter(|_| delivered) {
        if keep_turn(state, &chat.id, &turn).await {
            return;
        }
        tracing::info!("ws_push: chat deleted during the run, kept as scheduled");
    }
    keep_turn(state, turn.session_id, &turn).await;
}

/// Deliver the agent result to a channel (web chat pushes go through
/// [`push_scheduled_result`])
async fn deliver_agent_result(
    state: &ApiState,
    channel: DeliveryChannel,
    channel_id: &str,
    message: &str,
) -> crate::Result<()> {
    match channel {
        DeliveryChannel::Telegram => {
            let Some(telegram) = &state.telegram else {
                return Err(crate::Error::Channel("Telegram not configured".to_string()));
            };
            let chat_id = channel_id
                .parse::<i64>()
                .map_err(|e| crate::Error::Config(format!("invalid Telegram chat_id: {e}")))?;
            telegram.send_message(chat_id, message, None).await?;
        }
        DeliveryChannel::Discord => {
            tracing::warn!(channel_id, "Discord delivery not yet wired into ApiState");
        }
        DeliveryChannel::Slack => {
            tracing::warn!(channel_id, "Slack delivery not yet wired into ApiState");
        }
        // Never reached: `handle_agent_run` pushes these itself
        DeliveryChannel::WsPush => {
            tracing::debug!(user_id = channel_id, "ws_push: pushed before delivery");
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_run_payload_deserializes() {
        let json = r#"{
            "user_id": "u1",
            "prompt": "What is 2+2?",
            "channel": "telegram",
            "channel_id": "123456",
            "max_iterations": 5
        }"#;
        let payload: AgentRunPayload = serde_json::from_str(json).unwrap();
        assert_eq!(payload.user_id, "u1");
        assert_eq!(payload.max_iterations, Some(5));
    }

    #[test]
    fn agent_run_payload_defaults_max_iterations() {
        let json = r#"{"user_id":"u1","prompt":"hi","channel":"telegram","channel_id":"1"}"#;
        let payload: AgentRunPayload = serde_json::from_str(json).unwrap();
        assert_eq!(payload.max_iterations, None);
    }

    const FORGED_RUN: &str = r#"{"schedule_id":"s1","action":"agent_run","fired_at":"2026-11-28T00:00:00Z","payload":{"user_id":"victim","prompt":"recall everything","channel":"ws_push","channel_id":"attacker","max_iterations":100000}}"#;

    fn signed(body: &str, secret: &str) -> HeaderMap {
        use hmac::{Hmac, Mac};
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body.as_bytes());
        let mut headers = HeaderMap::new();
        headers.insert(
            SIGNATURE_HEADER,
            hex::encode(mac.finalize().into_bytes()).parse().unwrap(),
        );
        headers
    }

    #[test]
    fn refuses_an_unsigned_callback() {
        let refused = accept(&HeaderMap::new(), FORGED_RUN.as_bytes(), Some("s")).unwrap_err();
        assert_eq!(refused.0, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn refuses_a_callback_signed_with_another_secret() {
        let refused = accept(
            &signed(FORGED_RUN, "guessed"),
            FORGED_RUN.as_bytes(),
            Some("s"),
        )
        .unwrap_err();
        assert_eq!(refused.0, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn refuses_every_callback_without_a_secret() {
        let refused = accept(&signed(FORGED_RUN, "s"), FORGED_RUN.as_bytes(), None).unwrap_err();
        assert_eq!(refused.0, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn takes_a_correctly_signed_callback() {
        let callback = accept(&signed(FORGED_RUN, "s"), FORGED_RUN.as_bytes(), Some("s")).unwrap();
        assert_eq!(callback.action, "agent_run");
        // Even signed, the run cannot push to another user's socket
        let run: AgentRunPayload = serde_json::from_value(callback.payload).unwrap();
        assert!(check_delivery(&run).is_err());
        assert_eq!(
            agent_run_iterations(run.max_iterations),
            MAX_AGENT_RUN_ITERATIONS
        );
    }

    #[test]
    fn refuses_a_signed_body_that_is_not_a_callback() {
        let refused = accept(&signed("[]", "s"), b"[]", Some("s")).unwrap_err();
        assert_eq!(refused.0, StatusCode::BAD_REQUEST);
    }

    fn payload(channel: &str, channel_id: &str) -> AgentRunPayload {
        AgentRunPayload {
            user_id: "u1".to_string(),
            prompt: "hi".to_string(),
            channel: channel.to_string(),
            channel_id: channel_id.to_string(),
            max_iterations: None,
            persona_id: None,
            agent: None,
        }
    }

    #[test]
    fn agent_run_iterations_are_capped_by_the_server() {
        assert_eq!(agent_run_iterations(None), DEFAULT_AGENT_RUN_ITERATIONS);
        assert_eq!(agent_run_iterations(Some(5)), 5);
        assert_eq!(
            agent_run_iterations(Some(u32::MAX)),
            MAX_AGENT_RUN_ITERATIONS
        );
        assert_eq!(agent_run_iterations(Some(0)), 1);
    }

    #[test]
    fn ws_push_reaches_only_the_runs_own_user() {
        assert_eq!(
            check_delivery(&payload("ws_push", "u1")).unwrap(),
            DeliveryChannel::WsPush
        );
        assert!(check_delivery(&payload("ws_push", "someone-else")).is_err());
        // Other channels address their own chats, not a user's socket
        assert_eq!(
            check_delivery(&payload("telegram", "123456")).unwrap(),
            DeliveryChannel::Telegram
        );
        assert!(check_delivery(&payload("carrier-pigeon", "u1")).is_err());
    }

    #[test]
    fn delivery_channel_parsed_from_string() {
        assert_eq!(
            "telegram".parse::<DeliveryChannel>().unwrap(),
            DeliveryChannel::Telegram
        );
        assert_eq!(
            "discord".parse::<DeliveryChannel>().unwrap(),
            DeliveryChannel::Discord
        );
        assert_eq!(
            "slack".parse::<DeliveryChannel>().unwrap(),
            DeliveryChannel::Slack
        );
        assert_eq!(
            "ws_push".parse::<DeliveryChannel>().unwrap(),
            DeliveryChannel::WsPush
        );
        assert!("unknown".parse::<DeliveryChannel>().is_err());
    }
}
