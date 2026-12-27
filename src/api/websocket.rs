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
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use std::fmt::Write as _;

use super::ApiState;
use super::turns::{Turn, TurnKey};
use crate::agent::{AgentNotifyEvent, AgentRunConfig, run_agent_turn};
use crate::api::feedback::{FeedbackAnswer, FeedbackManager};
use crate::context::ContextBuilder;
use crate::db::is_local_user;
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
        /// Names this message's turn, so a client that loses its connection
        /// can pick the reply up again with `resume`
        #[serde(default)]
        turn_id: Option<String>,
        /// Whether the client shows a reply as it is written, and so knows
        /// `chat_restart`
        #[serde(default)]
        live: bool,
        /// Answer the last message again: the id of its reply, which this
        /// turn's replaces
        #[serde(default)]
        replaces: Option<String>,
    },
    /// Pick up the reply to an earlier message in this conversation: what it
    /// has said so far, then the rest as it comes
    Resume { turn_id: String },
    /// Stop a reply being written, keeping what it has said
    Stop { turn_id: String },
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
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WsOutgoing {
    /// Chat response chunk (streamed)
    ChatChunk { content: String },
    /// The reply so far was discarded and starts over, sent only to a client
    /// that asked for a live reply
    ChatRestart,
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
    Connected {
        session_id: String,
        /// What this gateway can do beyond answering, so an app that is newer
        /// offers nothing it does not know
        features: &'static [&'static str],
    },
    /// A result the gateway delivered on its own (a scheduled run), never
    /// part of a reply. `conversation_id` names the conversation whose
    /// history holds it, absent when none does
    Pushed {
        conversation_id: Option<String>,
        content: String,
    },
}

/// What `connected` tells the app this gateway can do: stop a reply, and
/// answer a message again in place of its reply
const FEATURES: &[&str] = &["stop", "replace"];

impl WsOutgoing {
    /// Whether this frame is a turn's outcome, after which nothing follows
    pub(crate) const fn ends_turn(&self) -> bool {
        matches!(self, Self::ChatComplete { .. } | Self::Error { .. })
    }
}

/// The user a web chat socket's turns run as: the Gatekeeper identity when
/// signed in, otherwise the signed-out one for this gateway
fn chat_user_id(state: &ApiState, gatekeeper_user_id: Option<&str>, session_id: &str) -> String {
    gatekeeper_user_id.map_or_else(
        || signed_out_user_id(state.jwt_cache.is_some(), session_id),
        std::string::ToString::to_string,
    )
}

/// Prefix of a signed-out socket's identity on a gateway that checks tokens.
/// Gatekeeper user ids are UUIDs, so no signed-in user can own an id with it
const SIGNED_OUT_PREFIX: &str = "anon-";

/// Prefix for a signed-out socket whose path names a signed-in-shaped id on
/// a gateway that checks no tokens
const LOCAL_PREFIX: &str = "local-";

/// The user a signed-out socket's turns run as. It never acts as an id a
/// signed-in user could own, whatever its path names: where tokens are
/// checked its id gets a namespace of its own, and elsewhere a UUID path id
/// (the shape of a signed-in user's) does too. Otherwise `web-<n>` runs as
/// `web-user-<n>` and any other id as itself
pub(crate) fn signed_out_user_id(checks_tokens: bool, session_id: &str) -> String {
    if checks_tokens {
        return format!("{SIGNED_OUT_PREFIX}{session_id}");
    }
    if !is_local_user(session_id) {
        return format!("{LOCAL_PREFIX}{session_id}");
    }
    session_id.strip_prefix("web-").map_or_else(
        || session_id.to_string(),
        |suffix| format!("web-user-{suffix}"),
    )
}

/// What a signed-out socket registers for pushes and reports as under: its
/// path id, or its namespaced user id wherever [`signed_out_user_id`] gives
/// it one
fn signed_out_key(checks_tokens: bool, session_id: &str) -> String {
    if checks_tokens || !is_local_user(session_id) {
        signed_out_user_id(checks_tokens, session_id)
    } else {
        session_id.to_string()
    }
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
    headers: axum::http::HeaderMap,
    extensions: axum::http::Extensions,
    ws: Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>,
) -> axum::response::Response {
    // Browsers do not apply CORS to sockets, so a page on another site
    // could open this one unless the upgrade checks the origin
    if !super::exposure::socket_origin_allowed(
        state.cors_origins.as_deref(),
        &state.allowed_hosts,
        &headers,
    ) {
        return axum::http::StatusCode::FORBIDDEN.into_response();
    }
    let ws = match ws {
        Ok(ws) => ws,
        Err(rejection) => return rejection.into_response(),
    };
    // The keyed gateway guard marks an upgrade that sent the key in its
    // header; otherwise a keyed gateway wants it in the first frame
    let holds_key = extensions
        .get::<super::auth::AuthIdentity>()
        .is_some_and(|identity| identity.method == super::auth::AuthMethod::ApiKey);
    // The token comes in the first frame, never the URL (URLs land in proxy
    // and server logs), so a query string is ignored
    ws.on_upgrade(move |socket| handle_socket(socket, state, session_id, holds_key))
}

/// How long a client has to send its `auth` frame after connecting
const AUTH_FRAME_TIMEOUT: Duration = Duration::from_secs(10);

/// How long past its `exp` a token is still taken: the leeway the token check
/// at connect allows (`jsonwebtoken`'s default), so a socket is usable for
/// exactly as long as its token would still open one
const TOKEN_LEEWAY_SECS: u64 = 60;

/// How long a closing socket has to send its last frame
const FINAL_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

/// Copy for a socket whose account can no longer use it
const SIGN_IN_MESSAGE: &str = "Authentication required. Please sign in.";

/// Copy for a chat message sent after the socket's sign-in expired
const SIGN_IN_EXPIRED_MESSAGE: &str = "Your sign-in expired. Please try again.";

/// Tells the open chat sockets of a deleted account to close, whichever
/// conversation each has open (the push registry keeps only one per user)
#[derive(Clone)]
pub struct AccountClosures(broadcast::Sender<String>);

impl Default for AccountClosures {
    fn default() -> Self {
        Self(broadcast::channel(64).0)
    }
}

impl AccountClosures {
    /// Close every open chat socket signed in as Gatekeeper user `user_id`
    pub fn close(&self, user_id: &str) {
        // No socket listening is not an error
        let _ = self.0.send(user_id.to_string());
    }

    fn subscribe(&self) -> broadcast::Receiver<String> {
        self.0.subscribe()
    }
}

/// Resolve once Gatekeeper user `user_id`'s account is closed. A socket that
/// missed signals (lagged) asks the database whether its account was deleted
async fn account_closed(
    mut closures: broadcast::Receiver<String>,
    user_id: Option<String>,
    users: crate::db::UserRepo,
) {
    let Some(user_id) = user_id else {
        return std::future::pending().await;
    };
    loop {
        match closures.recv().await {
            Ok(closed) if closed == user_id => return,
            Ok(_) => {}
            Err(broadcast::error::RecvError::Lagged(_)) => {
                if users.is_deleted_identity(&user_id).await.unwrap_or(false) {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Closed) => return std::future::pending().await,
        }
    }
}

/// Seconds since the Unix epoch
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// When a socket signed in with a token expiring at `exp` stops taking chat
const fn sign_in_deadline(exp: u64) -> u64 {
    exp.saturating_add(TOKEN_LEEWAY_SECS)
}

/// Whether a socket with `deadline` (none for one not signed in with a
/// token) still takes chat messages at `now`
const fn sign_in_current(deadline: Option<u64>, now: u64) -> bool {
    match deadline {
        Some(deadline) => now < deadline,
        None => true,
    }
}

/// Resolve when the socket's sign-in expires, never without one
async fn sign_in_expired(deadline: Option<u64>) {
    match deadline {
        Some(deadline) => {
            tokio::time::sleep(Duration::from_secs(deadline.saturating_sub(unix_now()))).await;
        }
        None => std::future::pending().await,
    }
}

/// Whether a frame's text is a chat message
fn is_chat_frame(text: &str) -> bool {
    matches!(
        serde_json::from_str::<WsIncoming>(text),
        Ok(WsIncoming::Chat { .. })
    )
}

/// The `auth_required` error frame, which the app answers by signing in again
fn auth_required(message: &str) -> WsOutgoing {
    WsOutgoing::Error {
        code: "auth_required".to_string(),
        message: message.to_string(),
    }
}

/// Whether a frame stops a reply
fn is_stop_frame(frame: &Message) -> bool {
    matches!(frame, Message::Text(text) if matches!(
        serde_json::from_str::<WsIncoming>(text),
        Ok(WsIncoming::Stop { .. })
    ))
}

/// The replies a socket is waiting for, sent to it one after another. Going
/// away with the socket, which stops none of them
struct Replies {
    queue: mpsc::UnboundedSender<Arc<Turn>>,
    waiting: watch::Sender<usize>,
    _follower: tokio::task::JoinSet<()>,
}

impl Replies {
    fn new(client: mpsc::Sender<WsOutgoing>) -> Self {
        let (queue, mut asked) = mpsc::unbounded_channel::<Arc<Turn>>();
        let waiting = watch::Sender::new(0);
        let done = waiting.clone();
        let mut follower = tokio::task::JoinSet::new();
        follower.spawn(async move {
            while let Some(turn) = asked.recv().await {
                turn.follow(&client).await;
                drop(turn);
                done.send_modify(|waiting| *waiting -= 1);
            }
        });
        Self {
            queue,
            waiting,
            _follower: follower,
        }
    }

    /// Send the client a turn's reply after the ones before it
    fn follow(&self, turn: Option<Arc<Turn>>) {
        if let Some(turn) = turn {
            self.waiting.send_modify(|waiting| *waiting += 1);
            let _ = self.queue.send(turn);
        }
    }

    /// Wait until no reply is on its way
    async fn idle(&self) {
        let mut waiting = self.waiting.subscribe();
        let _ = waiting.wait_for(|waiting| *waiting == 0).await;
    }

    /// Whether a reply is still on its way
    fn busy(&self) -> bool {
        *self.waiting.borrow() > 0
    }
}

/// How a frame arriving at `now` ends the socket, if its sign-in expired.
/// Past the deadline any frame ends it, so one that keeps sending cannot
/// hold it open: a chat message is refused, anything else closes it quietly
fn expired_end(deadline: Option<u64>, now: u64, frame: &Message) -> Option<RecvEnd> {
    if sign_in_current(deadline, now) {
        return None;
    }
    Some(match frame {
        Message::Text(text) if is_chat_frame(text) => RecvEnd::ExpiredChat,
        _ => RecvEnd::Expired,
    })
}

/// Why a socket's incoming side stopped
#[derive(Debug, PartialEq, Eq)]
enum RecvEnd {
    /// The client closed or the connection dropped
    Closed,
    /// The sign-in expired: close it quietly, and the app reconnects with a
    /// fresh token
    Expired,
    /// A chat message came after the sign-in expired: refuse it
    ExpiredChat,
}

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
async fn handle_socket(
    socket: WebSocket,
    state: Arc<ApiState>,
    session_id: String,
    holds_key: bool,
) {
    let (mut sender, mut receiver) = socket.split();

    let feedback = Arc::new(FeedbackManager::new());

    // The client sends its token in its first frame (never in the URL). A
    // gateway that cannot check tokens takes whatever comes first as an
    // ordinary message
    // A keyed self-hosted gateway needs its key, in the upgrade's header or
    // as the first frame's token
    let key_required = !state.cloud_mode && state.api_key.is_some() && !holds_key;
    let mut pending_first: Option<String> = None;
    let token = if state.jwt_cache.is_none() && !key_required {
        None
    } else {
        match first_frame(&mut receiver).await {
            FirstFrame::Auth(token) => token,
            FirstFrame::Other(text) => {
                pending_first = Some(text);
                None
            }
            FirstFrame::Gone if state.cloud_mode || key_required => return,
            FirstFrame::Gone => None,
        }
    };
    let token = if key_required {
        let sent_key = token
            .as_deref()
            .zip(state.api_key.as_deref())
            .is_some_and(|(token, key)| crate::security::secret_matches(token, key));
        if !sent_key {
            tracing::warn!(session_id = %session_id, "keyed gateway: rejecting a socket without the key");
            let error = WsOutgoing::Error {
                code: "auth_required".to_string(),
                message: "This gateway needs its API key.".to_string(),
            };
            if let Ok(msg) = serde_json::to_string(&error) {
                let _ = sender.send(Message::Text(msg.into())).await;
            }
            return;
        }
        // The key is not a sign-in token, so it never reaches the JWT check
        None
    } else {
        token
    };

    tracing::info!(session_id = %session_id, "WebSocket connected");

    // Validate JWT if provided (resolve Gatekeeper user ID), remembering
    // when the token expires: the socket takes chat only until then
    let mut sign_in_deadline_at = None;
    let gatekeeper_user_id = if let Some(ref jwt_cache) = state.jwt_cache {
        if let Some(ref token) = token {
            match jwt_cache.validate(token).await {
                Ok(claims) => {
                    tracing::info!(user_id = %claims.sub, "authenticated via Gatekeeper JWT");
                    sign_in_deadline_at = Some(sign_in_deadline(claims.exp));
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
        if let Ok(msg) = serde_json::to_string(&auth_required(SIGN_IN_MESSAGE)) {
            let _ = sender.send(Message::Text(msg.into())).await;
        }
        return;
    }

    // Listen for the account being closed before checking it was not, so a
    // deletion landing in between still closes this socket
    let closures = state.account_closures.subscribe();
    if let Some(user_id) = &gatekeeper_user_id {
        // Fails closed: an unanswered check closes the socket too, with the
        // plain internal error rather than `auth_required`. A send waiting on
        // the socket retries once with a fresh token; otherwise the app stops
        // reconnecting this conversation until its next send opens a new
        // socket, which checks again
        let refusal = match state.user_repo.is_deleted_identity(user_id).await {
            Ok(false) => None,
            Ok(true) => Some(auth_required(SIGN_IN_MESSAGE)),
            Err(e) => Some(internal_error(&e)),
        };
        if let Some(refusal) = refusal {
            let _ = send_frame(&mut sender, &refusal).await;
            return;
        }
    }

    // Connected means authenticated (when the gateway requires it)
    let connected = WsOutgoing::Connected {
        session_id: session_id.clone(),
        features: FEATURES,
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
    // Key: Gatekeeper user_id when authenticated, otherwise the signed-out
    // socket's own id
    let ws_push_key = gatekeeper_user_id
        .clone()
        .unwrap_or_else(|| signed_out_key(state.jwt_cache.is_some(), &session_id));
    if let Some(ref senders) = state.ws_senders {
        let target = super::PushTarget {
            sender: tx.clone(),
            user_id: chat_user_id(&state, gatekeeper_user_id.as_deref(), &session_id),
            conversation_id: session_id.clone(),
        };
        senders.write().await.insert(ws_push_key.clone(), target);
        tracing::debug!(key = %ws_push_key, "ws_push: registered sender");
    }
    let own_sender = tx.clone();

    // Spawn task to forward messages from channel to WebSocket. A closing
    // socket hands it a last frame (if any): it sends what is queued, then
    // that frame, then closes
    let (final_tx, mut final_rx) = oneshot::channel::<Option<WsOutgoing>>();
    let mut send_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                last = &mut final_rx => {
                    if let Ok(last) = last {
                        while let Ok(msg) = rx.try_recv() {
                            if send_frame(&mut sender, &msg).await.is_err() {
                                return;
                            }
                        }
                        if let Some(last) = last {
                            let _ = send_frame(&mut sender, &last).await;
                        }
                        let _ = sender.send(Message::Close(None)).await;
                    }
                    return;
                }
                msg = rx.recv() => {
                    let Some(msg) = msg else { return };
                    if send_frame(&mut sender, &msg).await.is_err() {
                        return;
                    }
                }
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
        // Replies are followed one at a time, in the order they were asked
        // for, beside reading: a `stop` must get through while one is written
        let replies = Replies::new(tx.clone());
        let expired = async {
            sign_in_expired(sign_in_deadline_at).await;
            // The reply being written is let finish first
            replies.idle().await;
        };
        tokio::pin!(expired);
        // A first frame that was not `auth` is handled like any other
        if let Some(text) = pending_first {
            match handle_message(
                &text,
                &state,
                &session_id_clone,
                tx.clone(),
                gk_user_clone.as_deref(),
                &feedback_for_recv,
            )
            .await
            {
                Ok(turn) => replies.follow(turn),
                Err(e) => {
                    let _ = tx.send(internal_error(&e)).await;
                }
            }
        }
        loop {
            // A frame already waiting is read first, so a chat message sent
            // after the sign-in expired is refused rather than dropped
            let next = tokio::select! {
                biased;
                next = receiver.next() => next,
                () = &mut expired => return RecvEnd::Expired,
            };
            let Some(Ok(msg)) = next else {
                return RecvEnd::Closed;
            };
            if let Some(end) = expired_end(sign_in_deadline_at, unix_now(), &msg)
                && !(replies.busy() && is_stop_frame(&msg))
            {
                replies.idle().await;
                return end;
            }
            match msg {
                Message::Text(text) => {
                    match handle_message(
                        &text,
                        &state,
                        &session_id_clone,
                        tx.clone(),
                        gk_user_clone.as_deref(),
                        &feedback_for_recv,
                    )
                    .await
                    {
                        Ok(turn) => replies.follow(turn),
                        Err(e) => {
                            let _ = tx.send(internal_error(&e)).await;
                        }
                    }
                }
                Message::Ping(data) => {
                    // axum handles pong automatically, but we can log it
                    tracing::trace!(len = data.len(), "received ping");
                }
                Message::Close(_) => {
                    tracing::info!(session_id = %session_id_clone, "WebSocket closed by client");
                    return RecvEnd::Closed;
                }
                _ => {}
            }
        }
    });

    // Wait for either task to complete, or for the account to be closed
    let account_closed = account_closed(
        closures,
        gatekeeper_user_id.clone(),
        state_for_cleanup.user_repo.clone(),
    );
    tokio::pin!(account_closed);
    let last_frame = tokio::select! {
        _ = &mut send_task => {
            recv_task.abort();
            None
        }
        end = &mut recv_task => match end {
            Ok(RecvEnd::Expired) => {
                tracing::info!(session_id = %session_id, "sign-in expired, closing WebSocket");
                Some(None)
            }
            Ok(RecvEnd::ExpiredChat) => {
                tracing::info!(session_id = %session_id, "chat after sign-in expired, refusing");
                Some(Some(auth_required(SIGN_IN_EXPIRED_MESSAGE)))
            }
            Ok(RecvEnd::Closed) | Err(_) => {
                send_task.abort();
                None
            }
        },
        () = &mut account_closed => {
            tracing::info!(session_id = %session_id, "account deleted, closing WebSocket");
            recv_task.abort();
            Some(Some(auth_required(SIGN_IN_MESSAGE)))
        }
    };
    if let Some(last) = last_frame {
        let _ = final_tx.send(last);
        if tokio::time::timeout(FINAL_FRAME_TIMEOUT, &mut send_task)
            .await
            .is_err()
        {
            send_task.abort();
        }
    }

    feedback.cancel_all();

    // Deregister on disconnect, unless a newer socket for the same user has
    // taken the key since: its pushes must keep arriving
    if let Some(ref senders) = state_for_cleanup.ws_senders {
        let mut senders = senders.write().await;
        let own = senders
            .get(&ws_push_key)
            .is_some_and(|target| target.sender.same_channel(&own_sender));
        if own {
            senders.remove(&ws_push_key);
        }
        drop(senders);
        if own {
            tracing::debug!(key = %ws_push_key, "ws_push: deregistered sender");
        }
    }
    drop(own_sender);

    // A close extracts no memories: turn by turn indexing already covered
    // every exchange, keyed by the conversation's session so deleting the
    // chat deletes them, and a close never reads a conversation back

    // Publish conversation ended event (best-effort)
    // Derive org_id from authenticated user ID, falling back to session_id for unauthenticated sessions
    let ended_org_id = gatekeeper_user_id
        .clone()
        .unwrap_or_else(|| signed_out_key(state_for_cleanup.jwt_cache.is_some(), &session_id));
    publish(build_conversation_ended_event(
        &session_id,
        "web",
        &ended_org_id,
    ));

    tracing::info!(session_id = %session_id, "WebSocket disconnected");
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

/// Handle a single incoming message, returning the turn whose reply the
/// client asked for, if any
#[allow(clippy::too_many_lines)]
async fn handle_message(
    text: &str,
    state: &Arc<ApiState>,
    session_id: &str,
    tx: mpsc::Sender<WsOutgoing>,
    gatekeeper_user_id: Option<&str>,
    feedback: &Arc<FeedbackManager>,
) -> crate::Result<Option<Arc<Turn>>> {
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
            turn_id,
            live,
            replaces,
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
                    return Ok(None);
                }
            };
            // A message may carry only attachments
            let content = if content.trim().is_empty() && !attachments.is_empty() {
                "See the attached files.".to_string()
            } else {
                content
            };
            let key = TurnKey {
                user: chat_user_id(state, gatekeeper_user_id, session_id),
                conversation: session_id.to_string(),
                turn: turn_id
                    .filter(|id| valid_turn_id(id))
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            };
            let turn = {
                let state = Arc::clone(state);
                let session_id = session_id.to_string();
                let gatekeeper_user_id = gatekeeper_user_id.map(String::from);
                let feedback = Arc::clone(feedback);
                let turns = state.chat_turns.clone();
                turns.start(key, move |turn_tx, stop| async move {
                    if let Err(e) = handle_chat_message(
                        &content,
                        persona_id,
                        model_override,
                        attachments,
                        &state,
                        &session_id,
                        turn_tx.clone(),
                        gatekeeper_user_id.as_deref(),
                        &feedback,
                        ReplyOptions {
                            live,
                            replaces,
                            stop,
                        },
                    )
                    .await
                    {
                        let _ = turn_tx.send(internal_error(&e)).await;
                    }
                })
            };
            return Ok(Some(turn));
        }
        WsIncoming::Resume { turn_id } => {
            let key = TurnKey {
                user: chat_user_id(state, gatekeeper_user_id, session_id),
                conversation: session_id.to_string(),
                turn: turn_id,
            };
            let turn = state.chat_turns.find(&key);
            if turn.is_none() {
                send_error(&tx, CODE_TURN_NOT_FOUND, TURN_NOT_FOUND_MESSAGE.to_string()).await?;
            }
            return Ok(turn);
        }
        WsIncoming::Stop { turn_id } => {
            state.chat_turns.stop(&TurnKey {
                user: chat_user_id(state, gatekeeper_user_id, session_id),
                conversation: session_id.to_string(),
                turn: turn_id,
            });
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

    Ok(None)
}

/// How a chat message's reply is to be given
struct ReplyOptions {
    /// Send the text as it is written
    live: bool,
    /// The reply this one replaces
    replaces: Option<String>,
    /// Cancelled when the user stops the reply
    stop: CancellationToken,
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
    options: ReplyOptions,
) -> crate::Result<()> {
    // As the user sent it, which is what the history keeps
    let asked = content.to_string();
    let user_id = chat_user_id(state, gatekeeper_user_id, session_id);

    // Ensure user exists (creates if not found, never for a deleted account)
    let user = state.user_repo.find_or_create(&user_id).await?;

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

    // Answering again: the exchange it replaces goes before the history is read
    if let Some(reply_id) = &options.replaces
        && !state
            .session_repo
            .remove_last_exchange(&session.id, reply_id)
            .await?
    {
        tracing::info!(session_id = %session_id, "reply to replace is not the newest, keeping it");
    }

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
        .with_exec_tool(Arc::new(crate::tools::BuiltinExecTool::default()))
        .with_optional_mcp_manager(state.mcp_manager.as_ref());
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
        // The reply's text as the client has it
        let mut shown = String::new();
        while let Some(event) = notify_rx.recv().await {
            let ws_msg = match event {
                AgentNotifyEvent::Text(content) => {
                    shown.push_str(&content);
                    WsOutgoing::ChatChunk { content }
                }
                AgentNotifyEvent::TextRestart => {
                    shown.clear();
                    WsOutgoing::ChatRestart
                }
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
        shown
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
        asked: Some(asked),
        system_prompt,
        max_tokens: crate::config::synapse_bridge::reply_tokens(&model, state.llm_max_tokens),
        model,
        max_iterations: 10,
        session_id: session.id.clone(),
        channel: "web".to_string(),
        keep_turn: true,
        saved_memories: None,
        user_id: user_id.clone(),
        notify: Some(notify_tx),
        live_text: options.live,
        stop: options.stop,
        synapse_override: Some(synapse),
        memory_ai: memory_ai.clone(),
        attachments: (!attachments.is_empty()).then_some(attachments),
        billed,
        mcp_servers: None,
        // A self-hosted gateway's web chat can schedule runs that answer back
        // in this chat; a cloud one leaves scheduling to Vortex-backed
        // channels
        cron_caller: (!state.cloud_mode).then(|| crate::tools::CronCaller {
            user_id: user_id.clone(),
            channel: "ws_push".to_string(),
            channel_id: user_id.clone(),
        }),
    };

    let agent_result = run_agent_turn(state, agent_config).await;
    // The turn dropped its sender, so this ends once every event is passed on
    let shown = notify_bridge.await.unwrap_or_default();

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

    // Send what the client has not seen: all of a reply it did not follow
    // live, or a note added at the end
    for frame in rest_of_reply(&shown, &full_response) {
        tx.send(frame)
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

/// The frames that complete a reply for a client that has `shown` of it. When
/// the finished reply does not continue what was shown, it starts over
fn rest_of_reply(shown: &str, reply: &str) -> Vec<WsOutgoing> {
    let chunk = |content: &str| WsOutgoing::ChatChunk {
        content: content.to_string(),
    };
    match reply.strip_prefix(shown) {
        Some("") => vec![],
        Some(rest) => vec![chunk(rest)],
        None => vec![WsOutgoing::ChatRestart, chunk(reply)],
    }
}

/// Send one frame to the socket
async fn send_frame(
    sender: &mut futures::stream::SplitSink<WebSocket, Message>,
    frame: &WsOutgoing,
) -> Result<(), axum::Error> {
    match serde_json::to_string(frame) {
        Ok(text) => sender.send(Message::Text(text.into())).await,
        Err(_) => Ok(()),
    }
}

/// User-facing copy for a message that could not be handled
const INTERNAL_ERROR_MESSAGE: &str = "Something went wrong. Please try again.";

/// Error code for a turn a client asked to pick up that is not kept anymore
const CODE_TURN_NOT_FOUND: &str = "turn_not_found";

/// Copy for a reply that cannot be picked up anymore
const TURN_NOT_FOUND_MESSAGE: &str = "That reply was lost. Please send your message again.";

/// Turn ids are the app's (UUIDs)
fn valid_turn_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// The outcome of a turn that stopped before giving one
pub(crate) fn turn_broke_off() -> WsOutgoing {
    WsOutgoing::Error {
        code: "internal_error".to_string(),
        message: INTERNAL_ERROR_MESSAGE.to_string(),
    }
}

/// The error frame for a message that could not be handled: the detail is
/// logged here, and the client gets a plain message with no internals
fn internal_error(error: &crate::Error) -> WsOutgoing {
    // A deleted account's socket is being closed: it signs in again
    if matches!(error, crate::Error::AccountDeleted) {
        return auth_required(SIGN_IN_MESSAGE);
    }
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
    use crate::agent::answer::{
        ANSWER_FAILED_MESSAGE, CODE_ANSWER_FAILED, CODE_STOPPED, STOPPED_MESSAGE, UnusableAnswer,
    };

    match error {
        crate::Error::UnusableAnswer(UnusableAnswer::Stopped) => (CODE_STOPPED, STOPPED_MESSAGE),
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
mod live_reply_tests {
    use std::time::Duration;

    use axum::extract::ws::Message;
    use tokio::sync::mpsc;

    use super::{Replies, WsIncoming, WsOutgoing, is_stop_frame, rest_of_reply};
    use crate::api::turns::{ChatTurns, TurnKey};

    fn key(turn: &str) -> TurnKey {
        TurnKey {
            user: "u".to_string(),
            conversation: "c".to_string(),
            turn: turn.to_string(),
        }
    }

    fn complete() -> WsOutgoing {
        WsOutgoing::ChatComplete {
            message_id: "m".to_string(),
        }
    }

    fn frames(shown: &str, reply: &str) -> Vec<serde_json::Value> {
        rest_of_reply(shown, reply)
            .iter()
            .map(|frame| serde_json::to_value(frame).unwrap())
            .collect()
    }

    #[test]
    fn a_client_gets_only_what_it_has_not_seen() {
        assert!(frames("Hello", "Hello").is_empty());
        assert_eq!(frames("", "Hello")[0]["content"], "Hello");
        assert_eq!(frames("Hello", "Hello, cut off")[0]["content"], ", cut off");
    }

    #[test]
    fn a_reply_that_changed_starts_over() {
        let frames = frames("Hello", "Bye");
        assert_eq!(frames[0]["type"], "chat_restart");
        assert_eq!(frames[1]["content"], "Bye");
    }

    #[test]
    fn an_older_app_gets_no_live_text() {
        let chat = serde_json::from_str(r#"{"type":"chat","content":"hi"}"#).unwrap();
        let WsIncoming::Chat { live, replaces, .. } = chat else {
            panic!("not a chat");
        };
        assert!(!live && replaces.is_none());
    }

    #[test]
    fn only_a_stop_frame_is_one() {
        assert!(is_stop_frame(&Message::Text(
            r#"{"type":"stop","turn_id":"t"}"#.into()
        )));
        assert!(!is_stop_frame(&Message::Text(r#"{"type":"ping"}"#.into())));
    }

    #[tokio::test]
    async fn replies_come_one_after_another_and_can_be_stopped_meanwhile() {
        let turns = ChatTurns::default();
        let (tx, mut rx) = mpsc::channel(8);
        let replies = Replies::new(tx);
        let chunk = |content: &str| WsOutgoing::ChatChunk {
            content: content.to_string(),
        };
        let (first, second) = (chunk("first"), chunk("second"));
        replies.follow(Some(turns.start(key("1"), |tx, stop| async move {
            stop.cancelled().await;
            tx.send(first).await.unwrap();
            tx.send(complete()).await.unwrap();
        })));
        replies.follow(Some(turns.start(key("2"), |tx, _| async move {
            tx.send(second).await.unwrap();
            tx.send(complete()).await.unwrap();
        })));
        assert!(replies.busy());
        assert!(
            tokio::time::timeout(Duration::from_millis(20), replies.idle())
                .await
                .is_err()
        );

        turns.stop(&key("1"));
        replies.idle().await;
        for expected in ["first", "second"] {
            let frame = serde_json::to_value(rx.recv().await.unwrap()).unwrap();
            assert_eq!(frame["content"], expected);
            let frame = serde_json::to_value(rx.recv().await.unwrap()).unwrap();
            assert_eq!(frame["type"], "chat_complete");
        }
        assert!(!replies.busy());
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

#[cfg(test)]
mod sign_in_tests {
    use axum::extract::ws::Message;

    use super::{
        RecvEnd, TOKEN_LEEWAY_SECS, expired_end, is_chat_frame, sign_in_current, sign_in_deadline,
    };

    #[test]
    fn past_the_deadline_any_frame_ends_the_socket() {
        let chat = Message::Text(r#"{"type":"chat","content":"hi"}"#.into());
        let ping = Message::Text(r#"{"type":"ping"}"#.into());
        let binary = Message::Binary(vec![1].into());

        assert_eq!(expired_end(Some(100), 99, &chat), None);
        assert_eq!(expired_end(Some(100), 99, &ping), None);
        assert_eq!(expired_end(None, u64::MAX, &ping), None);

        assert_eq!(
            expired_end(Some(100), 100, &chat),
            Some(RecvEnd::ExpiredChat)
        );
        assert_eq!(expired_end(Some(100), 100, &ping), Some(RecvEnd::Expired));
        assert_eq!(expired_end(Some(100), 100, &binary), Some(RecvEnd::Expired));
    }

    #[test]
    fn a_sign_in_lasts_as_long_as_its_token_would_open_a_socket() {
        let deadline = sign_in_deadline(1_000);
        assert_eq!(deadline, 1_000 + TOKEN_LEEWAY_SECS);
        assert!(sign_in_current(Some(deadline), deadline - 1));
        assert!(!sign_in_current(Some(deadline), deadline));
        // A socket not signed in with a token never expires
        assert!(sign_in_current(None, u64::MAX));
    }

    #[test]
    fn only_chat_frames_are_refused_after_expiry() {
        assert!(is_chat_frame(r#"{"type":"chat","content":"hi"}"#));
        assert!(!is_chat_frame(r#"{"type":"ping"}"#));
        assert!(!is_chat_frame("not json"));
    }
}
