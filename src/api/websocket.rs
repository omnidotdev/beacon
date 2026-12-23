//! WebSocket handler for real-time chat

use std::sync::Arc;
use std::time::Duration;

use axum::{
    Router,
    extract::{
        Path, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    response::IntoResponse,
    routing::get,
};
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use synapse_client::SynapseClient;
use tokio::sync::mpsc;

use std::fmt::Write as _;

use super::ApiState;
use crate::agent::{AgentNotifyEvent, AgentRunConfig, run_agent_turn};
use crate::api::feedback::{FeedbackAnswer, FeedbackManager};
use crate::context::ContextBuilder;
use crate::events::{build_conversation_ended_event, publish};

/// Incoming WebSocket message from client
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WsIncoming {
    /// Send a chat message
    Chat {
        content: String,
        /// Override the active persona for this message
        #[serde(default)]
        persona_id: Option<String>,
        /// Override the model for this message
        #[serde(default)]
        model_override: Option<String>,
        /// Images sent with this message, checked and signed by the app
        #[serde(default)]
        images: Vec<crate::attachments::chat::ChatImage>,
        /// Files sent with this message, as their extracted text
        #[serde(default)]
        documents: Vec<crate::attachments::chat::ChatDocument>,
        /// The app's signature over the images it checked
        #[serde(default)]
        attachment_receipt: Option<String>,
    },
    /// Client answer to an `ask_user` / permission / `location_request` event
    AgentResponse {
        request_id: uuid::Uuid,
        /// For `ask_user`: selected option or typed text.
        /// For permission: "allow" | `"allow_session"` | "deny".
        /// For location: serialized coords JSON or "denied".
        answer: String,
    },
    /// Authenticate the connection: the first frame a client sends, carrying
    /// its access token (or none), so the token never travels in the URL
    Auth {
        #[serde(default)]
        token: Option<String>,
    },
    /// Ping to keep connection alive
    Ping,
}

/// Outgoing WebSocket message to client
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WsOutgoing {
    /// Chat response chunk (streamed)
    ChatChunk { content: String },
    /// Chat response complete
    ChatComplete { message_id: String },
    /// Tool invocation started — emitted immediately on dispatch
    ToolStart { tool_id: String, name: String },
    /// Tool invocation finished
    ToolResult {
        tool_id: String,
        name: String,
        /// Short display summary (command run, file path, etc.)
        invocation: String,
        output: String,
        is_error: bool,
    },
    /// Agent wants to ask the user a question
    AskUser {
        request_id: uuid::Uuid,
        question: String,
        /// Predefined options; absent = free-text input
        options: Option<Vec<String>>,
        multi_select: bool,
    },
    /// Agent requests permission for a tool action
    Permission {
        request_id: uuid::Uuid,
        tool_name: String,
        /// Human-readable action description
        action: String,
        /// Structured context (e.g., {command: "rm -rf"})
        context: serde_json::Value,
    },
    /// Agent requests the user's location
    LocationRequest {
        request_id: uuid::Uuid,
        purpose: String,
    },
    /// Background progress update
    Progress {
        label: String,
        /// 0–100, absent if indeterminate
        percent: Option<u8>,
    },
    /// Typing indicator
    Typing { active: bool },
    /// Error occurred
    Error { code: String, message: String },
    /// Pong response
    Pong,
    /// Connection established
    Connected { session_id: String },
}

/// Build WebSocket router
pub fn router(state: Arc<ApiState>) -> Router {
    Router::new()
        .route("/chat/{session_id}", get(ws_upgrade))
        .with_state(state)
}

/// Handle WebSocket upgrade request
async fn ws_upgrade(
    State(state): State<Arc<ApiState>>,
    Path(session_id): Path<String>,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    // The token comes in the first frame, never the URL (URLs land in proxy
    // and server logs), so a query string is ignored
    ws.on_upgrade(move |socket| handle_socket(socket, state, session_id))
}

/// How long a client has to send its `auth` frame after connecting
const AUTH_FRAME_TIMEOUT: Duration = Duration::from_secs(10);

/// What the first frame on a new connection brought
#[derive(Debug, PartialEq, Eq)]
enum FirstFrame {
    /// An `auth` frame, with its token if it carried one
    Auth(Option<String>),
    /// Any other text frame, to handle once the connection is set up
    Other(String),
    /// The client closed, went quiet, or sent something that is not text
    Gone,
}

/// Read a frame's text as the `auth` frame, or keep it for later
fn classify_first_frame(text: String) -> FirstFrame {
    match serde_json::from_str::<WsIncoming>(&text) {
        Ok(WsIncoming::Auth { token }) => FirstFrame::Auth(token.filter(|t| !t.is_empty())),
        _ => FirstFrame::Other(text),
    }
}

/// Wait for a new connection's first frame
async fn first_frame(receiver: &mut futures::stream::SplitStream<WebSocket>) -> FirstFrame {
    match tokio::time::timeout(AUTH_FRAME_TIMEOUT, receiver.next()).await {
        Ok(Some(Ok(Message::Text(text)))) => classify_first_frame(text.to_string()),
        _ => FirstFrame::Gone,
    }
}

/// Handle WebSocket connection
#[allow(clippy::too_many_lines)]
async fn handle_socket(socket: WebSocket, state: Arc<ApiState>, session_id: String) {
    let (mut sender, mut receiver) = socket.split();

    let feedback = Arc::new(FeedbackManager::new());

    // The client sends its token in its first frame (never in the URL). A
    // gateway that cannot check tokens takes whatever comes first as an
    // ordinary message
    let mut pending_first: Option<String> = None;
    let token = if state.jwt_cache.is_none() {
        None
    } else {
        match first_frame(&mut receiver).await {
            FirstFrame::Auth(token) => token,
            FirstFrame::Other(text) => {
                pending_first = Some(text);
                None
            }
            FirstFrame::Gone if state.cloud_mode => return,
            FirstFrame::Gone => None,
        }
    };

    tracing::info!(session_id = %session_id, "WebSocket connected");

    // Validate JWT if provided (resolve Gatekeeper user ID)
    let gatekeeper_user_id = if let Some(ref jwt_cache) = state.jwt_cache {
        if let Some(ref token) = token {
            match jwt_cache.validate(token).await {
                Ok(claims) => {
                    tracing::info!(user_id = %claims.sub, "authenticated via Gatekeeper JWT");
                    Some(claims.sub)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "JWT validation failed, using session identity");
                    None
                }
            }
        } else {
            tracing::debug!(session_id = %session_id, "no JWT token provided in WebSocket query");
            None
        }
    } else {
        tracing::debug!(session_id = %session_id, "no jwt_cache configured, skipping JWT validation");
        None
    };

    // Cloud mode: require valid JWT
    if state.cloud_mode && gatekeeper_user_id.is_none() {
        tracing::warn!(
            session_id = %session_id,
            token_provided = token.is_some(),
            jwt_cache_configured = state.jwt_cache.is_some(),
            "cloud mode: rejecting unauthenticated WebSocket"
        );
        let error = WsOutgoing::Error {
            code: "auth_required".to_string(),
            message: "Authentication required. Please sign in.".to_string(),
        };
        if let Ok(msg) = serde_json::to_string(&error) {
            let _ = sender.send(Message::Text(msg.into())).await;
        }
        return;
    }

    // Connected means authenticated (when the gateway requires it)
    let connected = WsOutgoing::Connected {
        session_id: session_id.clone(),
    };
    if let Ok(msg) = serde_json::to_string(&connected)
        && sender.send(Message::Text(msg.into())).await.is_err()
    {
        return;
    }

    // Check conversations limit when billing is enabled, against the
    // workspace the user's usage bills (their personal workspace). The user
    // entity is never metered instead: a token without the personal
    // workspace must sign in again
    if let (Some(billing_state), Some(user_id)) = (&state.billing_state, &gatekeeper_user_id) {
        let entity = match &token {
            Some(token) => billing_state.workspaces.resolve(user_id, token).await,
            None => billing_state.workspaces.resolve_user(user_id).await,
        };
        let entity = match entity {
            Ok(entity) => Some(entity),
            Err(crate::billing::WorkspaceError::ReauthRequired) => {
                let failure = super::managed::ManagedError::ReauthRequired;
                let error = WsOutgoing::Error {
                    code: failure.code().to_string(),
                    message: failure.user_message(),
                };
                if let Ok(msg) = serde_json::to_string(&error) {
                    let _ = sender.send(Message::Text(msg.into())).await;
                }
                return;
            }
            Err(crate::billing::WorkspaceError::Unavailable) => {
                // Fail closed: the conversations meter cannot be checked
                tracing::error!(
                    user_id = %user_id,
                    "personal workspace unavailable for conversations check, refusing"
                );
                send_billing_unavailable(&mut sender).await;
                return;
            }
        };
        if let Some(entity) = entity {
            match may_open_conversation(&state, billing_state, &entity, user_id, &session_id).await
            {
                ConversationCheck::Allowed => {}
                ConversationCheck::OverLimit => {
                    let error = WsOutgoing::Error {
                        code: "conversations_limit".to_string(),
                        message: "Conversation limit reached for your plan".to_string(),
                    };
                    if let Ok(msg) = serde_json::to_string(&error) {
                        let _ = sender.send(Message::Text(msg.into())).await;
                    }
                    return;
                }
                ConversationCheck::Unavailable => {
                    // Fail closed: an unchecked conversation could spend unbilled
                    send_billing_unavailable(&mut sender).await;
                    return;
                }
            }
        }
    }

    // Create channel for sending messages back to client
    let (tx, mut rx) = mpsc::channel::<WsOutgoing>(32);

    // Register sender for proactive ws_push delivery
    // Key: Gatekeeper user_id when authenticated, otherwise session_id
    let ws_push_key = gatekeeper_user_id
        .clone()
        .unwrap_or_else(|| session_id.clone());
    if let Some(ref senders) = state.ws_senders {
        senders
            .write()
            .await
            .insert(ws_push_key.clone(), tx.clone());
        tracing::debug!(key = %ws_push_key, "ws_push: registered sender");
    }

    // Spawn task to forward messages from channel to WebSocket
    let mut send_task = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if let Ok(text) = serde_json::to_string(&msg)
                && sender.send(Message::Text(text.into())).await.is_err()
            {
                break;
            }
        }
    });

    // Clone state for deregistration after tasks complete
    let state_for_cleanup = Arc::clone(&state);

    // Handle incoming messages
    let feedback_for_recv = Arc::clone(&feedback);
    let session_id_clone = session_id.clone();
    let gk_user_clone = gatekeeper_user_id.clone();
    let mut recv_task = tokio::spawn(async move {
        // A first frame that was not `auth` is handled like any other
        if let Some(text) = pending_first
            && let Err(e) = handle_message(
                &text,
                &state,
                &session_id_clone,
                tx.clone(),
                gk_user_clone.as_deref(),
                &feedback_for_recv,
            )
            .await
        {
            let _ = tx.send(internal_error(&e)).await;
        }
        while let Some(Ok(msg)) = receiver.next().await {
            match msg {
                Message::Text(text) => {
                    if let Err(e) = handle_message(
                        &text,
                        &state,
                        &session_id_clone,
                        tx.clone(),
                        gk_user_clone.as_deref(),
                        &feedback_for_recv,
                    )
                    .await
                    {
                        let _ = tx.send(internal_error(&e)).await;
                    }
                }
                Message::Ping(data) => {
                    // axum handles pong automatically, but we can log it
                    tracing::trace!(len = data.len(), "received ping");
                }
                Message::Close(_) => {
                    tracing::info!(session_id = %session_id_clone, "WebSocket closed by client");
                    break;
                }
                _ => {}
            }
        }
    });

    // Wait for either task to complete
    tokio::select! {
        _ = &mut send_task => recv_task.abort(),
        _ = &mut recv_task => send_task.abort(),
    }

    feedback.cancel_all();

    // Deregister sender on disconnect
    if let Some(ref senders) = state_for_cleanup.ws_senders {
        senders.write().await.remove(&ws_push_key);
        tracing::debug!(key = %ws_push_key, "ws_push: deregistered sender");
    }

    // Trigger end-of-conversation indexing (best-effort)
    if let Some(indexer) = state_for_cleanup.indexer.clone() {
        let sid = session_id.clone();
        let gk_user_id = gatekeeper_user_id.clone();
        let uid = web_user_id(gatekeeper_user_id.as_deref(), &session_id);
        let state = Arc::clone(&state_for_cleanup);
        tokio::spawn(async move {
            let Some(closed) = closed_conversation(&state.session_repo, &uid, &sid)
                .await
                .unwrap_or_default()
            else {
                return;
            };
            let Some(ai) = super::managed::memory_ai_for(&state, gk_user_id.as_deref(), None).await
            else {
                return;
            };
            if let Err(e) = indexer
                .index_conversation(
                    &ai,
                    &uid,
                    &closed.transcript,
                    Some(&closed.session_id),
                    Some("web"),
                )
                .await
            {
                tracing::warn!(error = %e, "end-of-conversation indexing failed");
            }
        });
    }

    // Publish conversation ended event (best-effort)
    // Derive org_id from authenticated user ID, falling back to session_id for unauthenticated sessions
    let ended_org_id = gatekeeper_user_id
        .as_deref()
        .unwrap_or(&session_id)
        .to_string();
    publish(build_conversation_ended_event(
        &session_id,
        "web",
        &ended_org_id,
    ));

    tracing::info!(session_id = %session_id, "WebSocket disconnected");
}

/// The user a web socket's turns run as: the Gatekeeper identity when signed
/// in, otherwise one derived from the app's conversation id
fn web_user_id(gatekeeper_user_id: Option<&str>, conversation_id: &str) -> String {
    gatekeeper_user_id.map_or_else(
        || {
            conversation_id.strip_prefix("web-").map_or_else(
                || conversation_id.to_string(),
                |suffix| format!("web-user-{suffix}"),
            )
        },
        std::string::ToString::to_string,
    )
}

/// A closed web conversation to extract memories from
#[derive(Debug, Default)]
struct ClosedConversation {
    /// The key its memories are stored under
    session_id: String,
    /// Its recent turns, one line per message
    transcript: String,
}

/// The closed web conversation `conversation_id` (the app's id) of `user_id`,
/// or `None` when it has too few turns to index
///
/// Its memories are keyed by the gateway's session, the same key turn by turn
/// indexing uses and the one deleting the chat or clearing all chats deletes
/// by, never by the app's id
async fn closed_conversation(
    session_repo: &crate::db::SessionRepo,
    user_id: &str,
    conversation_id: &str,
) -> crate::Result<Option<ClosedConversation>> {
    let Some(session) = session_repo
        .find_web_conversation(user_id, conversation_id)
        .await?
    else {
        return Ok(None);
    };
    let messages = session_repo.get_messages(&session.id, 50).await?;
    if messages.len() < 2 {
        return Ok(None);
    }
    let transcript = messages
        .iter()
        .map(|m| format!("{}: {}", m.role.as_display_str(), m.content))
        .collect::<Vec<_>>()
        .join("\n");
    Ok(Some(ClosedConversation {
        session_id: session.id,
        transcript,
    }))
}

/// Outcome of the plan's conversation cap check for a new socket
#[derive(Debug, PartialEq, Eq)]
enum ConversationCheck {
    /// The conversation may open
    Allowed,
    /// A new conversation would go past the plan's cap
    OverLimit,
    /// The cap could not be checked (fail closed)
    Unavailable,
}

/// Whether a user may open web conversation `session_id` under their plan's
/// conversation cap. Reopening one they already have is always allowed; a new
/// one must fit under the cap, counted from the conversations they keep (a
/// deleted conversation frees its place). A lookup that cannot be answered
/// refuses, like every other billing check
async fn may_open_conversation(
    state: &ApiState,
    billing: &crate::billing::BillingState,
    entity: &crate::providers::provisioner::BillingEntity,
    user_id: &str,
    session_id: &str,
) -> ConversationCheck {
    match state
        .session_repo
        .web_conversation_exists(user_id, session_id)
        .await
    {
        Ok(true) => return ConversationCheck::Allowed,
        Ok(false) => {}
        Err(e) => {
            tracing::error!(error = %e, "conversation lookup failed, refusing");
            return ConversationCheck::Unavailable;
        }
    }

    let limit = match billing.conversation_limit(entity).await {
        Ok(Some(limit)) => limit,
        Ok(None) => return ConversationCheck::Allowed,
        Err(e) => {
            tracing::error!(error = %e, "Aether unreachable for conversations check, refusing");
            return ConversationCheck::Unavailable;
        }
    };

    match state.session_repo.count_web_conversations(user_id).await {
        Ok(existing) if crate::billing::tier::may_start_conversation(Some(limit), existing) => {
            ConversationCheck::Allowed
        }
        Ok(_) => ConversationCheck::OverLimit,
        Err(e) => {
            tracing::error!(error = %e, "conversation count failed, refusing");
            ConversationCheck::Unavailable
        }
    }
}

/// Handle a single incoming message
async fn handle_message(
    text: &str,
    state: &Arc<ApiState>,
    session_id: &str,
    tx: mpsc::Sender<WsOutgoing>,
    gatekeeper_user_id: Option<&str>,
    feedback: &Arc<FeedbackManager>,
) -> crate::Result<()> {
    let incoming: WsIncoming = serde_json::from_str(text)
        .map_err(|e| crate::Error::Config(format!("invalid message: {e}")))?;

    match incoming {
        // Authentication happens once, in the first frame
        WsIncoming::Auth { .. } => {}
        WsIncoming::Ping => {
            tx.send(WsOutgoing::Pong)
                .await
                .map_err(|_| crate::Error::Config("channel closed".to_string()))?;
        }
        WsIncoming::Chat {
            content,
            persona_id,
            model_override,
            images,
            documents,
            attachment_receipt,
        } => {
            // Attachments are checked before anything else runs, so a refused
            // message reaches no model and is never charged
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let attachments = match crate::attachments::chat::check(
                &images,
                &documents,
                attachment_receipt.as_deref(),
                gatekeeper_user_id,
                crate::attachments::chat::secret(),
                state.cloud_mode,
                now,
            ) {
                Ok(attachments) => attachments,
                Err(refusal) => {
                    tracing::warn!(code = refusal.code, "chat attachments refused");
                    send_error(&tx, refusal.code, refusal.message.to_string()).await?;
                    return Ok(());
                }
            };
            // A message may carry only attachments
            let content = if content.trim().is_empty() && !attachments.is_empty() {
                "See the attached files.".to_string()
            } else {
                content
            };
            handle_chat_message(
                &content,
                persona_id,
                model_override,
                attachments,
                state,
                session_id,
                tx,
                gatekeeper_user_id,
                feedback,
            )
            .await?;
        }
        WsIncoming::AgentResponse { request_id, answer } => {
            let fb_answer = match answer.as_str() {
                "allow" => FeedbackAnswer::Allow,
                "allow_session" => FeedbackAnswer::AllowSession,
                "deny" | "denied" => FeedbackAnswer::Denied,
                "" => FeedbackAnswer::Cancelled,
                other => FeedbackAnswer::Text(other.to_string()),
            };
            feedback.respond(request_id, fb_answer);
        }
    }

    Ok(())
}

/// Handle a chat message and stream the response
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
async fn handle_chat_message(
    content: &str,
    persona_id_override: Option<String>,
    msg_model_override: Option<String>,
    attachments: crate::attachments::chat::TurnAttachments,
    state: &Arc<ApiState>,
    session_id: &str,
    tx: mpsc::Sender<WsOutgoing>,
    gatekeeper_user_id: Option<&str>,
    _feedback: &Arc<FeedbackManager>,
) -> crate::Result<()> {
    let user_id = web_user_id(gatekeeper_user_id, session_id);

    // Ensure user exists (creates if not found)
    let user = state
        .user_repo
        .find_or_create(&user_id)
        .await
        .map_err(|e| crate::Error::Database(e.to_string()))?;

    tracing::info!(
        session_id = %session_id,
        persona_id_override = ?persona_id_override,
        "handle_chat_message: resolving persona"
    );

    // Resolve persona: prefer per-message override, fall back to active persona
    let (active_persona_id, active_persona_name, active_system_prompt) = if let Some(
        ref override_id,
    ) = persona_id_override
    {
        // No-persona mode: skip system prompt entirely
        if override_id == crate::NO_PERSONA_ID {
            (override_id.clone(), String::new(), None)
        // Load the requested persona from cache or embedded defaults
        } else if let Some((info, system_prompt)) =
            super::health::load_full_persona(&state.persona_cache_dir, override_id).or_else(|| {
                crate::Config::load_embedded_persona(override_id)
                    .ok()
                    .map(|p| {
                        let prompt = p.system_prompt().map(String::from);
                        (super::health::persona_to_info(&p), prompt)
                    })
            })
        {
            (override_id.clone(), info.name, system_prompt)
        } else {
            tracing::warn!(persona_id = %override_id, "requested persona not found, using active");
            let active = state.active_persona.read().await;
            (
                active.id.clone(),
                active.name.clone(),
                active.system_prompt.clone(),
            )
        }
    } else {
        let active = state.active_persona.read().await;
        (
            active.id.clone(),
            active.name.clone(),
            active.system_prompt.clone(),
        )
    };

    // Ensure session exists (creates if not found)
    // For web clients, use session_id as channel_id
    let session = state
        .session_repo
        .find_or_create(&user_id, "web", session_id, &active_persona_id)
        .await
        .map_err(|e| crate::Error::Database(e.to_string()))?;

    tracing::info!(
        active_persona_id = %active_persona_id,
        has_persona_prompt = active_system_prompt.is_some(),
        static_system_prompt_len = state.system_prompt.len(),
        "handle_chat_message: building messages"
    );

    // Build context config with active persona
    let context_config =
        crate::api::ApiServer::context_config(&active_persona_id, active_system_prompt.clone());
    let context_builder = ContextBuilder::new(context_config);

    // Resolve Synapse client for this user (BYOK or product-scoped managed key)
    let (synapse_to_use, model_override) = if let (Some(gk_user_id), Some(resolver)) =
        (&gatekeeper_user_id, &state.key_resolver)
    {
        tracing::info!(
            user_id = %gk_user_id,
            cloud_mode = state.cloud_mode,
            "resolving synapse client for authenticated user"
        );
        match resolve_user_synapse(resolver, gk_user_id, state).await {
            Ok(Some((client, model))) => (Some(client), Some(model)),
            Ok(None) if state.cloud_mode => {
                // Cloud mode never falls back to the shared client
                let failure = super::managed::ManagedError::Unavailable;
                send_error(&tx, failure.code(), failure.user_message()).await?;
                return Ok(());
            }
            Ok(None) => (state.synapse.clone(), None),
            Err(failure) => {
                send_error(&tx, failure.code(), failure.user_message()).await?;
                return Ok(());
            }
        }
    } else if state.cloud_mode {
        tracing::warn!(
            gatekeeper_user_id = ?gatekeeper_user_id.is_some(),
            key_resolver = ?state.key_resolver.is_some(),
            "cloud mode: missing resolver or identity — check AUTH_BASE_URL and SYNAPSE_API_URL env vars"
        );
        let error = WsOutgoing::Error {
            code: "config_error".to_string(),
            message: "Service misconfigured. Please contact support.".to_string(),
        };
        tx.send(error)
            .await
            .map_err(|_| crate::Error::Config("channel closed".to_string()))?;
        return Ok(());
    } else {
        tracing::info!(
            gatekeeper_user_id = ?gatekeeper_user_id.is_some(),
            key_resolver = ?state.key_resolver.is_some(),
            "self-hosted mode: trying local key resolution"
        );
        // Self-hosted: try locally stored keys before falling back to shared client
        if let Some((client, model)) = resolve_local_key(state).await {
            (Some(client), Some(model))
        } else {
            (state.synapse.clone(), None)
        }
    };

    let Some(synapse) = synapse_to_use else {
        let error = WsOutgoing::Error {
            code: "no_agent".to_string(),
            message: "No LLM provider configured. Add your API key in settings".to_string(),
        };
        tx.send(error)
            .await
            .map_err(|_| crate::Error::Config("channel closed".to_string()))?;
        return Ok(());
    };

    // Memory AI for this turn runs through the gateway (the user's
    // product-scoped key in cloud mode); without it memory is keyword-only
    let memory_ai = super::managed::memory_ai_for(state, gatekeeper_user_id, Some(&synapse)).await;

    // Embed user message for semantic memory retrieval (best-effort)
    let query_embedding = if let Some(ref ai) = memory_ai {
        match ai.embed(content).await {
            Ok(emb) => Some(emb),
            Err(e) => {
                tracing::warn!(error = %e, "failed to embed user message for semantic retrieval");
                None
            }
        }
    } else {
        None
    };
    let mut built_context = context_builder
        .build_with_semantic_memory(
            &session.id,
            &user_id,
            user.life_json_path.as_deref(),
            &state.session_repo,
            &state.user_repo,
            Some(&state.memory_repo),
            query_embedding.as_deref(),
        )
        .await;

    // Inject knowledge based on conversation context + embeddings
    if let Ok(ref mut ctx) = built_context
        && !state.persona_knowledge.is_empty()
    {
        // Build multi-turn retrieval query from recent session history
        let prior_texts: Vec<String> = state
            .session_repo
            .get_messages(&session.id, 4)
            .await
            .unwrap_or_default()
            .into_iter()
            .rev()
            .filter(|m| m.role == crate::db::MessageRole::User)
            .skip(1) // skip current (already in `content`)
            .take(3)
            .map(|m| m.content)
            .collect();
        let prior_refs: Vec<&str> = prior_texts.iter().map(String::as_str).collect();
        let retrieval_query = agent_core::knowledge::build_retrieval_query_condensed(
            content,
            &prior_refs,
            3,
            state.condenser.as_deref().or_else(|| {
                memory_ai
                    .as_ref()
                    .map(|ai| ai as &dyn agent_core::knowledge::QueryCondenser)
            }),
        )
        .await;

        let max_knowledge_tokens = state.max_context_tokens / 4;
        let selected = if let Some(ref reranker) = state.reranker {
            agent_core::knowledge::select_knowledge_reranked(
                &state.persona_knowledge,
                &retrieval_query,
                query_embedding.as_deref(),
                reranker.as_ref(),
                max_knowledge_tokens,
            )
            .await
        } else {
            crate::knowledge::select_knowledge_with_embeddings(
                &state.persona_knowledge,
                &retrieval_query,
                query_embedding.as_deref(),
                max_knowledge_tokens,
            )
        };
        if !selected.is_empty() {
            ctx.knowledge_context = crate::knowledge::format_knowledge(&selected);
        }
    }

    // Build augmented prompt
    let augmented_prompt = built_context
        .as_ref()
        .map_or_else(|_| content.to_string(), |ctx| ctx.format_prompt(content));

    let model = msg_model_override
        .or(model_override)
        .unwrap_or_else(|| state.llm_model.clone());

    tracing::info!(
        model = %model,
        default = %state.llm_model,
        "handle_chat_message: resolved model"
    );

    // Resolve slash command if present
    let slash_action =
        crate::skills::resolve_slash_command(content, &state.skill_repo, gatekeeper_user_id)
            .await
            .unwrap_or(None);

    // Handle tool dispatch: execute tool directly and return result without LLM
    if let Some(crate::skills::SlashCommandAction::DispatchTool {
        tool_name,
        arguments,
        ..
    }) = &slash_action
    {
        let executor = crate::tools::executor::ToolExecutor::new(
            Arc::clone(&synapse),
            state.plugin_manager.clone(),
        )
        .with_exec_tool(Arc::new(crate::tools::BuiltinExecTool::default()));
        let result = executor
            .execute(tool_name, arguments)
            .await
            .unwrap_or_else(|e| format!("Error: {e}"));

        tx.send(WsOutgoing::ChatChunk { content: result })
            .await
            .map_err(|_| crate::Error::Config("channel closed".to_string()))?;

        let complete = WsOutgoing::ChatComplete {
            message_id: uuid::Uuid::new_v4().to_string(),
        };
        tx.send(complete)
            .await
            .map_err(|_| crate::Error::Config("channel closed".to_string()))?;

        return Ok(());
    }

    // Extract content and slash skill for prompt injection path
    let injected_remaining: Option<String>;
    let slash_skill;
    let content =
        if let Some(crate::skills::SlashCommandAction::InjectPrompt { skill, remaining }) =
            slash_action
        {
            slash_skill = Some(skill);
            injected_remaining = Some(remaining);
            injected_remaining.as_deref().unwrap()
        } else {
            slash_skill = None;
            content
        };

    // Build system prompt — skip in no-persona mode
    // Uses per-request skill loading to pick up newly installed/toggled skills
    let mut system_prompt = if active_persona_id == crate::NO_PERSONA_ID {
        String::new()
    } else {
        // Identity comes from the persona resolved for this message, not the
        // gateway's boot persona, so picking a persona actually changes who
        // replies
        state
            .system_prompt_for_persona(
                gatekeeper_user_id,
                &active_persona_name,
                active_system_prompt.as_deref(),
            )
            .await
    };

    // Append invoked slash skill to system prompt
    if let Some(ref skill) = slash_skill {
        let _ = write!(
            system_prompt,
            "\n\n<skill name=\"{}\" invoked=\"true\">\n{}\n</skill>",
            skill.skill.metadata.name, skill.skill.content
        );
    }

    // Bridge: forward AgentNotifyEvent → WsOutgoing::ToolStart/ToolResult to client
    let (notify_tx, mut notify_rx) = mpsc::channel::<AgentNotifyEvent>(32);
    let tx_notify = tx.clone();
    let notify_bridge = tokio::spawn(async move {
        while let Some(event) = notify_rx.recv().await {
            let ws_msg = match event {
                AgentNotifyEvent::ToolStart { tool_id, name } => {
                    WsOutgoing::ToolStart { tool_id, name }
                }
                AgentNotifyEvent::ToolResult {
                    tool_id,
                    name,
                    invocation,
                    output,
                    is_error,
                } => WsOutgoing::ToolResult {
                    tool_id,
                    name,
                    invocation,
                    output,
                    is_error,
                },
                AgentNotifyEvent::Typing { active } => WsOutgoing::Typing { active },
            };
            let _ = tx_notify.send(ws_msg).await;
        }
    });

    // The workspace a managed turn bills, for refunding the charges it could
    // not use. Provisioning the managed key just resolved it, so this is a
    // cache read; BYOK and self-hosted turns carry no charges
    let billed = match (&state.billing_state, gatekeeper_user_id) {
        (Some(billing), Some(gk_user_id)) if state.cloud_mode => {
            billing.workspaces.entity_for(gk_user_id).await
        }
        _ => None,
    };

    let agent_config = AgentRunConfig {
        prompt: augmented_prompt,
        system_prompt,
        model,
        max_tokens: state.llm_max_tokens,
        max_iterations: 10,
        session_id: session.id.clone(),
        user_id: user_id.clone(),
        notify: Some(notify_tx),
        synapse_override: Some(synapse),
        memory_ai: memory_ai.clone(),
        attachments: (!attachments.is_empty()).then_some(attachments),
        billed,
    };

    // Spawn keepalive heartbeat to prevent proxy timeout during LLM processing.
    // Reverse proxies (Railway/nginx) close idle connections after ~30-60s; sending
    // periodic Progress frames keeps the TCP connection alive.
    let tx_heartbeat = tx.clone();
    let heartbeat = tokio::spawn(async move {
        let mut interval = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(20),
            Duration::from_secs(20),
        );
        loop {
            interval.tick().await;
            if tx_heartbeat
                .send(WsOutgoing::Progress {
                    label: "thinking".to_string(),
                    percent: None,
                })
                .await
                .is_err()
            {
                break;
            }
        }
    });

    let agent_result = run_agent_turn(state, agent_config).await;
    heartbeat.abort();
    notify_bridge.abort();

    let full_response = match agent_result {
        Ok(text) => text,
        Err(e) => {
            tracing::error!(
                session_id = %session_id,
                error = %e,
                "agent turn failed"
            );
            // A gateway refusal (402 out of credits, 503 unavailable) gets a
            // dedicated outcome and is never retried on another model
            if let Some(failure) = crate::billing::gateway_error::classify(&e.to_string()) {
                if let Some(gk_user_id) = gatekeeper_user_id {
                    super::managed::note_gateway_failure(state, gk_user_id, failure).await;
                }
                send_error(&tx, failure.code(), failure.user_message()).await?;
                return Ok(());
            }
            // Any other failure gets a plain message the user can retry
            // from, never the error's internals
            let (code, message) = turn_failure_reply(&e);
            send_error(&tx, code, message.to_string()).await?;
            return Ok(());
        }
    };

    // Stream the full response as a single chunk so WS clients receive it
    if !full_response.is_empty() {
        tx.send(WsOutgoing::ChatChunk {
            content: full_response.clone(),
        })
        .await
        .map_err(|_| crate::Error::Config("channel closed".to_string()))?;
    }

    // Retrieve the stored assistant message ID for ChatComplete
    // run_agent_turn already stored both user and assistant messages; fetch the last one
    let message = state
        .session_repo
        .get_messages(&session.id, 1)
        .await
        .map_err(|e| crate::Error::Database(e.to_string()))
        .and_then(|msgs| {
            msgs.into_iter()
                .next()
                .ok_or_else(|| crate::Error::Database("no message stored".to_string()))
        })?;

    // Send completion message
    let complete = WsOutgoing::ChatComplete {
        message_id: message.id,
    };
    tx.send(complete)
        .await
        .map_err(|_| crate::Error::Config("channel closed".to_string()))?;

    // Post-turn background fact extraction — fire-and-forget, never blocks the response
    if let (Some(indexer), Some(ai)) = (state.indexer.clone(), memory_ai) {
        let uid = user_id.clone();
        let user_msg = content.to_string();
        let assistant_msg = full_response.clone();
        let sid = session.id.clone();
        tokio::spawn(async move {
            if let Err(e) = indexer
                .index_message(
                    &ai,
                    &uid,
                    &user_msg,
                    &assistant_msg,
                    Some(&sid),
                    Some("web"),
                )
                .await
            {
                tracing::warn!(error = %e, user_id = %uid, "post-turn indexing failed");
            }
        });
    }

    Ok(())
}

/// User-facing copy for a message that could not be handled
const INTERNAL_ERROR_MESSAGE: &str = "Something went wrong. Please try again.";

/// The error frame for a message that could not be handled: the detail is
/// logged here, and the client gets a plain message with no internals
fn internal_error(error: &crate::Error) -> WsOutgoing {
    tracing::error!(error = %error, "failed to handle WebSocket message");
    WsOutgoing::Error {
        code: "internal_error".to_string(),
        message: INTERNAL_ERROR_MESSAGE.to_string(),
    }
}

/// Error code sent for a turn that failed for a reason other than billing
const CODE_AGENT_ERROR: &str = "agent_error";

/// The error code and user-facing message for a turn that failed without a
/// gateway billing refusal: an unusable answer says why in plain words, and
/// anything else reads as a reply that could not be finished
const fn turn_failure_reply(error: &crate::Error) -> (&'static str, &'static str) {
    use crate::agent::answer::{ANSWER_FAILED_MESSAGE, CODE_ANSWER_FAILED};

    match error {
        crate::Error::UnusableAnswer(unusable) => (CODE_ANSWER_FAILED, unusable.user_message()),
        _ => (CODE_AGENT_ERROR, ANSWER_FAILED_MESSAGE),
    }
}

/// Resolve a provider client from the local `SQLite` key store (self-hosted path)
///
/// Checks providers in priority order (anthropic → openai → openrouter) and returns
/// a `SynapseClient` configured with the first stored key found.
///
/// Returns `None` if no local key store is configured or no keys are stored.
async fn resolve_local_key(state: &Arc<ApiState>) -> Option<(Arc<SynapseClient>, String)> {
    let store = state.local_key_store.as_ref()?;
    let synapse_base_url = state.synapse.as_ref().map_or_else(
        || "http://localhost:6000".to_string(),
        |c| c.base_url().to_string(),
    );

    for (provider, default_model) in &[
        ("anthropic", crate::daemon::DEFAULT_MODEL),
        ("openai", "gpt-4o"),
        ("openrouter", "gpt-4o"),
    ] {
        if let Ok(Some(stored)) = store.get(provider).await {
            let model = stored
                .model_preference
                .unwrap_or_else(|| (*default_model).to_string());
            if let Ok(client) = SynapseClient::new(&synapse_base_url) {
                let client = client.with_api_key(stored.api_key);
                tracing::debug!(provider, "resolved local provider key for chat");
                return Some((Arc::new(client), model));
            }
        }
    }
    None
}

/// Tell the client managed AI is temporarily unavailable (a billing check
/// could not be answered), in plain words with no internals
async fn send_billing_unavailable(sender: &mut futures::stream::SplitSink<WebSocket, Message>) {
    let error = WsOutgoing::Error {
        code: crate::billing::gateway_error::CODE_AI_UNAVAILABLE.to_string(),
        message: crate::billing::gateway_error::UNAVAILABLE_MESSAGE.to_string(),
    };
    if let Ok(msg) = serde_json::to_string(&error) {
        let _ = sender.send(Message::Text(msg.into())).await;
    }
}

/// Send a typed error frame to the client
async fn send_error(
    tx: &mpsc::Sender<WsOutgoing>,
    code: &str,
    message: String,
) -> crate::Result<()> {
    tx.send(WsOutgoing::Error {
        code: code.to_string(),
        message,
    })
    .await
    .map_err(|_| crate::Error::Config("channel closed".to_string()))
}

/// Resolve a per-user Synapse client based on their BYOK key or managed key
///
/// Resolution priority:
/// 1. User's preferred provider key (respects Synapse `defaultProvider` preference)
/// 2. Cloud mode: the user's product-scoped managed key, billed to the user
///    under Beacon's Aether app, with the plan-tier default model
/// 3. Self-hosted: `Ok(None)`, caller uses the local client
///
/// # Errors
///
/// In cloud mode, returns the managed failure when no product-scoped key can
/// be provisioned. There is no shared-key fallback for managed traffic
async fn resolve_user_synapse(
    resolver: &crate::providers::KeyResolver,
    user_id: &str,
    state: &Arc<ApiState>,
) -> Result<Option<(Arc<SynapseClient>, String)>, super::managed::ManagedError> {
    let synapse_base_url = state.synapse.as_ref().map_or_else(
        || "http://localhost:6000".to_string(),
        |c| c.base_url().to_string(),
    );

    // Step 1: Use user's preferred BYOK key (respects Synapse defaultProvider preference)
    // Priority: explicit defaultProvider → anthropic → openai → openrouter
    // Skip omni_credits here — it's a managed provider handled by step 2
    match resolver.resolve_preferred(user_id).await {
        Ok(Some((ref provider_name, ref resolved_key)))
            if resolved_key.is_user_key && provider_name != "omni_credits" =>
        {
            let model = resolved_key
                .model_override
                .clone()
                .unwrap_or_else(|| match provider_name.as_str() {
                    "anthropic" | "omni_credits" => crate::daemon::DEFAULT_MODEL.to_string(),
                    _ => "gpt-4o".to_string(),
                });

            tracing::info!(
                user_id = %user_id,
                provider = %provider_name,
                model = %model,
                "resolved BYOK key"
            );

            if let Ok(client) = SynapseClient::new(&synapse_base_url) {
                let client = client.with_api_key(resolved_key.api_key.clone());
                return Ok(Some((Arc::new(client), model)));
            }
            tracing::error!(url = %synapse_base_url, "failed to create SynapseClient for BYOK key");
        }
        Ok(Some(_)) => {
            tracing::info!(user_id = %user_id, "resolver returned env fallback key (not user key), skipping");
        }
        Ok(None) => {
            tracing::info!(user_id = %user_id, "no provider keys found for user");
        }
        Err(e) => {
            tracing::warn!(error = %e, user_id = %user_id, "resolve_preferred failed");
        }
    }

    // Step 2: Product-scoped managed key (cloud mode only)
    if !state.cloud_mode {
        tracing::debug!(user_id = %user_id, "non-cloud mode, skipping managed key");
        return Ok(None);
    }

    let managed = super::managed::managed_client(state, user_id).await?;
    tracing::info!(
        user_id = %user_id,
        model = %managed.default_model,
        "using product-scoped managed key"
    );
    Ok(Some((managed.client, managed.default_model)))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn conversation_store() -> crate::DbPool {
        let pool = crate::db::init_memory().await.unwrap();
        sqlx::query("INSERT INTO users (id) VALUES ('test-user'), ('other-user')")
            .execute(pool.pool())
            .await
            .unwrap();
        pool
    }

    #[tokio::test]
    async fn a_closed_conversations_memories_are_cleared_with_it() {
        use crate::db::{Memory, MemoryCategory, MemoryRepo, MessageRole, SessionRepo};

        let pool = conversation_store().await;
        let sessions = SessionRepo::new(pool.clone());
        let memories = MemoryRepo::new(pool.clone());

        // The app names the conversation; the gateway keeps it under its own session
        let session = sessions
            .find_or_create("test-user", "web", "conv-1", "orin")
            .await
            .unwrap();
        sessions
            .add_message(&session.id, MessageRole::User, "I drink tea every morning")
            .await
            .unwrap();
        sessions
            .add_message(&session.id, MessageRole::Assistant, "Noted, tea it is")
            .await
            .unwrap();

        let closed = closed_conversation(&sessions, "test-user", "conv-1")
            .await
            .unwrap()
            .expect("the conversation has turns to index");
        assert_eq!(closed.session_id, session.id);
        assert!(closed.transcript.contains("I drink tea every morning"));
        assert!(closed.transcript.contains("Noted, tea it is"));

        // Memories keyed the way indexing keys them go when the chat is cleared
        memories
            .add(
                &Memory::new(
                    "test-user".to_string(),
                    MemoryCategory::Preference,
                    "Drinks tea every morning".to_string(),
                )
                .with_source(closed.session_id, "web".to_string()),
            )
            .await
            .unwrap();
        sessions
            .delete_web_conversations(Some("test-user"), Some("conv-1"))
            .await
            .unwrap();
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM memories")
            .fetch_one(pool.pool())
            .await
            .unwrap();
        assert_eq!(left, 0);
    }

    #[tokio::test]
    async fn a_closed_conversation_is_only_its_owners() {
        use crate::db::{MessageRole, SessionRepo};

        let pool = conversation_store().await;
        let sessions = SessionRepo::new(pool);
        let theirs = sessions
            .find_or_create("other-user", "web", "conv-1", "orin")
            .await
            .unwrap();
        for content in ["hello", "hi there"] {
            sessions
                .add_message(&theirs.id, MessageRole::User, content)
                .await
                .unwrap();
        }

        // Another user's conversation with the same app id, or one named by
        // its server session id, is never read into this user's memories
        for id in ["conv-1", theirs.id.as_str()] {
            assert!(
                closed_conversation(&sessions, "test-user", id)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        // A socket that closes before any turn indexes nothing and opens no conversation
        assert!(
            closed_conversation(&sessions, "test-user", "conv-2")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            sessions.count_web_conversations("test-user").await.unwrap(),
            0
        );
    }

    #[test]
    fn a_signed_out_socket_indexes_as_the_user_its_turns_ran_as() {
        assert_eq!(web_user_id(None, "web-123"), "web-user-123");
        assert_eq!(web_user_id(None, "conv-1"), "conv-1");
        assert_eq!(web_user_id(Some("gk-user"), "web-123"), "gk-user");
    }

    #[test]
    fn an_unusable_answer_fails_with_its_own_code_and_plain_words() {
        use crate::agent::answer::UnusableAnswer;

        let (code, message) =
            turn_failure_reply(&crate::Error::UnusableAnswer(UnusableAnswer::Empty));
        assert_eq!(code, "answer_failed");
        assert_eq!(
            message,
            "Beacon couldn't finish that reply. Please try again."
        );

        let (code, message) =
            turn_failure_reply(&crate::Error::UnusableAnswer(UnusableAnswer::Refused));
        assert_eq!(code, "answer_failed");
        assert!(message.contains("can't help"));
    }

    #[test]
    fn other_turn_failures_never_show_their_internals() {
        let error = crate::Error::Agent("500 internal_error: upstream provider timeout".into());
        let (code, message) = turn_failure_reply(&error);
        assert_eq!(code, "agent_error");
        assert!(!message.contains("500"));
        assert!(!message.contains("provider"));

        let frame = internal_error(&crate::Error::Database("no message stored".into()));
        let json = serde_json::to_string(&frame).unwrap();
        assert!(json.contains("internal_error"));
        assert!(!json.contains("no message stored"));
    }

    #[test]
    fn tool_start_serializes() {
        let msg = WsOutgoing::ToolStart {
            tool_id: "abc".to_string(),
            name: "Bash".to_string(),
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"type\":\"tool_start\""));
        assert!(json.contains("\"tool_id\":\"abc\""));
    }

    #[test]
    fn ask_user_serializes() {
        let msg = WsOutgoing::AskUser {
            request_id: uuid::Uuid::nil(),
            question: "Which project?".to_string(),
            options: Some(vec!["A".to_string(), "B".to_string()]),
            multi_select: false,
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"type\":\"ask_user\""));
    }

    #[test]
    fn agent_response_deserializes() {
        let json = r#"{"type":"agent_response","request_id":"00000000-0000-0000-0000-000000000000","answer":"A"}"#;
        let msg: WsIncoming = serde_json::from_str(json).unwrap();
        assert!(matches!(msg, WsIncoming::AgentResponse { .. }));
    }

    #[test]
    fn feedback_manager_cancel_on_disconnect() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let mgr = crate::api::feedback::FeedbackManager::new();
            let id = uuid::Uuid::new_v4();
            let rx = mgr.register(id);
            mgr.cancel_all();
            let answer = rx.await.unwrap();
            assert!(matches!(
                answer,
                crate::api::feedback::FeedbackAnswer::Cancelled
            ));
        });
    }

    #[test]
    fn partitions_tool_batch_correctly() {
        use crate::tools::ToolKind;
        use crate::tools::executor::classify;

        let names = ["Read", "Bash", "Glob", "Write", "WebSearch"];
        let (reads, mutates): (Vec<&&str>, Vec<&&str>) =
            names.iter().partition(|n| classify(n) == ToolKind::Read);

        assert_eq!(reads, vec![&"Read", &"Glob", &"WebSearch"]);
        assert_eq!(mutates, vec![&"Bash", &"Write"]);
    }

    #[tokio::test]
    async fn ask_user_arguments_parse() {
        #[derive(serde::Deserialize)]
        struct AskArgs {
            question: String,
            options: Option<Vec<String>>,
            #[serde(default)]
            multi_select: bool,
        }

        let args = r#"{"question":"Which env?","options":["dev","prod"],"multi_select":false}"#;
        let parsed: AskArgs = serde_json::from_str(args).unwrap();
        assert_eq!(parsed.question, "Which env?");
        assert_eq!(parsed.options.unwrap().len(), 2);
        assert!(!parsed.multi_select);
    }
}

#[cfg(test)]
mod first_frame_tests {
    use super::{FirstFrame, classify_first_frame};

    #[test]
    fn reads_the_token_from_an_auth_frame() {
        assert_eq!(
            classify_first_frame(r#"{"type":"auth","token":"abc"}"#.to_string()),
            FirstFrame::Auth(Some("abc".to_string()))
        );
        assert_eq!(
            classify_first_frame(r#"{"type":"auth","token":""}"#.to_string()),
            FirstFrame::Auth(None)
        );
        assert_eq!(
            classify_first_frame(r#"{"type":"auth"}"#.to_string()),
            FirstFrame::Auth(None)
        );
    }

    #[test]
    fn keeps_any_other_first_frame_for_later() {
        let chat = r#"{"type":"chat","content":"hi"}"#.to_string();
        assert_eq!(classify_first_frame(chat.clone()), FirstFrame::Other(chat));
    }
}
