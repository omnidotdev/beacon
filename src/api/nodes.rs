//! Node registry API endpoints
//!
//! WebSocket endpoint for node connections and REST endpoints
//! for listing nodes and invoking commands

use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::{
    Json, Router,
    extract::{
        ConnectInfo, Path, Query, State, WebSocketUpgrade,
        ws::rejection::WebSocketUpgradeRejection,
        ws::{Message, WebSocket},
    },
    http::{Extensions, HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
};
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::api::exposure;
use crate::nodes::policy::is_command_allowed;
use crate::nodes::registry::Refused;
use crate::nodes::{InvokeResult, NodeRegistration, NodeRegistry, NodeSession};

/// Shared node registry state
pub type SharedNodeRegistry = Arc<Mutex<NodeRegistry>>;

/// How long a new socket has to register
const REGISTER_TIMEOUT: Duration = Duration::from_secs(10);

/// How often the gateway pings a registered node
const PING_INTERVAL: Duration = Duration::from_secs(30);

/// How long a registered node may stay silent (no frame, not even a pong)
/// before its socket is closed and its slot freed
const IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// State for the node socket
#[derive(Clone)]
struct SocketState {
    registry: SharedNodeRegistry,
    /// Browser origins that may open the socket, `None` for the defaults
    origins: Option<Arc<[String]>>,
    /// Host names a same-origin page may open it under
    hosts: Arc<[String]>,
    /// The key a self-hosted gateway wants from a socket that did not send
    /// it in the upgrade's header, `None` when it wants none
    api_key: Option<Arc<str>>,
}

/// Query parameters for node WebSocket connection
#[derive(Debug, Deserialize)]
struct NodeWsQuery {
    device_id: Option<String>,
}

/// Outgoing message from gateway to node
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(dead_code)]
enum GatewayToNode {
    /// Registration accepted
    Registered { node_id: String },
    /// Invoke a command on the node
    Invoke {
        correlation_id: String,
        command: String,
        params: serde_json::Value,
    },
    /// Error message
    Error { code: String, message: String },
}

/// Incoming message from node to gateway
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum NodeToGateway {
    /// Registration message
    Register(NodeRegistration),
    /// Response to an invocation
    InvokeResponse {
        correlation_id: String,
        ok: bool,
        payload: Option<serde_json::Value>,
        error: Option<String>,
    },
    /// Keepalive ping
    Ping,
    /// The first frame of a socket that could not send the gateway's key in
    /// a header (a browser), carrying it instead
    Auth {
        #[serde(default)]
        token: Option<String>,
    },
}

/// REST response for listing nodes
#[derive(Serialize)]
pub struct NodeResponse {
    pub node_id: String,
    pub device_id: String,
    pub display_name: Option<String>,
    pub platform: String,
    pub device_family: Option<String>,
    pub caps: Vec<String>,
    pub commands: Vec<String>,
    pub connected_at: String,
}

impl From<&NodeSession> for NodeResponse {
    fn from(session: &NodeSession) -> Self {
        Self {
            node_id: session.node_id.clone(),
            device_id: session.device_id.clone(),
            display_name: session.display_name.clone(),
            platform: session.platform.clone(),
            device_family: session.device_family.clone(),
            caps: session.caps.clone(),
            commands: session.commands.clone(),
            connected_at: session.connected_at.to_rfc3339(),
        }
    }
}

/// REST request for invoking a command
#[derive(Deserialize)]
pub struct InvokeBody {
    pub command: String,
    pub params: serde_json::Value,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    pub idempotency_key: Option<String>,
}

const fn default_timeout_ms() -> u64 {
    30_000
}

/// REST response for invoke result
#[derive(Serialize)]
pub struct InvokeResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Build node routes
pub fn router(registry: SharedNodeRegistry) -> Router {
    Router::new()
        .route("/", get(list_nodes))
        .route("/{node_id}", get(get_node))
        .route("/{node_id}/invoke", post(invoke_node))
        .with_state(registry)
}

/// Build node WebSocket router; browsers may open it only from `origins`
/// (the defaults when `None`), or same-origin under one of `hosts`, an IP
/// address or `localhost`
///
/// With `api_key` set, a socket that did not send the key in its upgrade's
/// header must send it in its first frame
pub fn ws_router(
    registry: SharedNodeRegistry,
    origins: Option<Vec<String>>,
    hosts: Vec<String>,
    api_key: Option<String>,
) -> Router {
    Router::new()
        .route("/node", get(ws_upgrade))
        .with_state(SocketState {
            registry,
            origins: origins.map(Into::into),
            hosts: hosts.into(),
            api_key: api_key.map(Into::into),
        })
}

/// Handle WebSocket upgrade for node connections
async fn ws_upgrade(
    State(state): State<SocketState>,
    query: Query<NodeWsQuery>,
    headers: HeaderMap,
    extensions: Extensions,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> axum::response::Response {
    // Checked before the upgrade itself, so a refused origin learns nothing
    if !exposure::socket_origin_allowed(state.origins.as_deref(), &state.hosts, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let ws = match ws {
        Ok(ws) => ws,
        Err(rejection) => return rejection.into_response(),
    };
    let remote_ip = extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(address)| address.ip());
    let device_id = query.0.device_id;
    // The keyed gateway guard marks an upgrade that sent the key in its
    // header; otherwise the key has to come in the first frame
    let holds_key = extensions
        .get::<super::auth::AuthIdentity>()
        .is_some_and(|identity| identity.method == super::auth::AuthMethod::ApiKey);
    let required_key = state.api_key.filter(|_| !holds_key);
    ws.on_upgrade(move |socket| {
        handle_node_socket(socket, state.registry, device_id, remote_ip, required_key)
    })
}

/// Whether the next frame from `frames`, within `wait`, is an `auth` frame
/// carrying `key`
async fn sent_the_key<S, E>(frames: &mut S, key: &str, wait: Duration) -> bool
where
    S: futures::Stream<Item = Result<Message, E>> + Unpin,
{
    matches!(
        tokio::time::timeout(wait, frames.next()).await,
        Ok(Some(Ok(Message::Text(text)))) if auth_frame_holds(&text, key)
    )
}

/// Whether the frame `text` is an `auth` frame carrying `key`
fn auth_frame_holds(text: &str, key: &str) -> bool {
    matches!(
        serde_json::from_str::<NodeToGateway>(text),
        Ok(NodeToGateway::Auth { token: Some(token) })
            if crate::security::secret_matches(&token, key)
    )
}

/// Send `message` to the node, ignoring a closed socket
async fn send_to_node(
    sender: &mut futures::stream::SplitSink<WebSocket, Message>,
    message: &GatewayToNode,
) -> bool {
    match serde_json::to_string(message) {
        Ok(json) => sender.send(Message::Text(json.into())).await.is_ok(),
        Err(_) => false,
    }
}

/// Send an error frame with `code` and `message`
async fn send_error(
    sender: &mut futures::stream::SplitSink<WebSocket, Message>,
    code: &str,
    message: &str,
) {
    let error = GatewayToNode::Error {
        code: code.to_string(),
        message: message.to_string(),
    };
    send_to_node(sender, &error).await;
}

/// Handle a connected node WebSocket
#[allow(clippy::too_many_lines)]
async fn handle_node_socket(
    socket: WebSocket,
    registry: SharedNodeRegistry,
    device_id: Option<String>,
    remote_ip: Option<IpAddr>,
    required_key: Option<Arc<str>>,
) {
    let (mut sender, mut receiver) = socket.split();

    // A keyed gateway's socket opened without the key in its header must
    // send it first, before anything reaches the registry
    if let Some(key) = required_key
        && !sent_the_key(&mut receiver, &key, REGISTER_TIMEOUT).await
    {
        tracing::warn!(device_id = ?device_id, "keyed gateway: rejecting a node socket without the key");
        send_error(
            &mut sender,
            "auth_required",
            "This gateway needs its API key.",
        )
        .await;
        let _ = sender.send(Message::Close(None)).await;
        return;
    }

    tracing::info!(device_id = ?device_id, "node WebSocket connected, awaiting registration");

    // Wait for the registration message, for a little while at most
    let registration = tokio::time::timeout(REGISTER_TIMEOUT, async {
        while let Some(Ok(msg)) = receiver.next().await {
            let Message::Text(text) = msg else {
                continue;
            };
            match serde_json::from_str::<NodeToGateway>(&text) {
                Ok(NodeToGateway::Register(registration)) => return Some(registration),
                // An `auth` frame a gateway did not ask for changes nothing
                Ok(NodeToGateway::Ping | NodeToGateway::Auth { .. }) => {}
                Ok(NodeToGateway::InvokeResponse { .. }) => {
                    send_error(
                        &mut sender,
                        "invalid_message",
                        "must register before sending other messages",
                    )
                    .await;
                }
                Err(_) => {
                    send_error(
                        &mut sender,
                        "invalid_message",
                        "expected registration message",
                    )
                    .await;
                }
            }
        }
        None
    })
    .await;
    let Ok(Some(registration)) = registration else {
        tracing::warn!("node disconnected or went quiet before registration");
        return;
    };

    let registered = registry.lock().await.try_register(registration, remote_ip);
    let registered = match registered {
        Ok(registered) => registered,
        Err(refused) => {
            tracing::warn!(?refused, "node registration refused");
            let message = match refused {
                Refused::Full => "this gateway has as many nodes as it takes",
                Refused::AddressFull => "too many nodes are connected from this address",
            };
            send_error(&mut sender, "too_many_nodes", message).await;
            let _ = sender.send(Message::Close(None)).await;
            return;
        }
    };
    let node_id = registered.node_id;
    let mut superseded = registered.superseded;
    if let Some(old) = &registered.replaced {
        tracing::info!(node_id = %node_id, replaced = %old, "node reconnected, old session closed");
    }

    let ack = GatewayToNode::Registered {
        node_id: node_id.clone(),
    };
    if !send_to_node(&mut sender, &ack).await {
        registry.lock().await.unregister(&node_id);
        return;
    }
    tracing::info!(node_id = %node_id, "node registered");

    // Handle ongoing messages (invoke responses), pinging the node and
    // closing the socket when it goes quiet or reconnects elsewhere
    let mut ping = tokio::time::interval(PING_INTERVAL);
    ping.tick().await;
    let idle = tokio::time::sleep(IDLE_TIMEOUT);
    tokio::pin!(idle);
    loop {
        tokio::select! {
            msg = receiver.next() => {
                let Some(Ok(msg)) = msg else { break };
                idle.as_mut().reset(tokio::time::Instant::now() + IDLE_TIMEOUT);
                match msg {
                    Message::Text(text) => {
                        let Ok(incoming) = serde_json::from_str::<NodeToGateway>(&text) else {
                            continue;
                        };
                        match incoming {
                            NodeToGateway::InvokeResponse {
                                correlation_id,
                                ok,
                                payload,
                                error,
                            } => {
                                let result = InvokeResult { ok, payload, error };
                                let resolved = registry.lock().await.handle_response(&node_id, &correlation_id, result);
                                if !resolved {
                                    tracing::warn!(
                                        correlation_id = %correlation_id,
                                        "no pending invocation for correlation ID"
                                    );
                                }
                            }
                            NodeToGateway::Ping | NodeToGateway::Auth { .. } => {}
                            NodeToGateway::Register(_) => {
                                tracing::warn!(node_id = %node_id, "duplicate registration ignored");
                            }
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            _ = ping.tick() => {
                if sender.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
            () = &mut idle => {
                tracing::info!(node_id = %node_id, "node went quiet, closing its socket");
                break;
            }
            _ = &mut superseded => {
                let _ = sender.send(Message::Close(None)).await;
                return;
            }
        }
    }

    // Cleanup on disconnect
    let _ = sender.send(Message::Close(None)).await;
    registry.lock().await.unregister(&node_id);
    tracing::info!(node_id = %node_id, "node disconnected and unregistered");
}

/// List all connected nodes
async fn list_nodes(State(registry): State<SharedNodeRegistry>) -> Json<Vec<NodeResponse>> {
    let nodes: Vec<NodeResponse> = registry
        .lock()
        .await
        .list()
        .iter()
        .map(|n| NodeResponse::from(*n))
        .collect();
    Json(nodes)
}

/// Get a specific node
async fn get_node(
    State(registry): State<SharedNodeRegistry>,
    Path(node_id): Path<String>,
) -> Result<Json<NodeResponse>, StatusCode> {
    let reg = registry.lock().await;
    reg.get(&node_id)
        .map(|n| Json(NodeResponse::from(n)))
        .ok_or(StatusCode::NOT_FOUND)
}

/// Invoke a command on a node
async fn invoke_node(
    State(registry): State<SharedNodeRegistry>,
    Path(node_id): Path<String>,
    Json(body): Json<InvokeBody>,
) -> Result<Json<InvokeResponse>, (StatusCode, Json<InvokeResponse>)> {
    let err = |code: StatusCode, msg: &str| {
        (
            code,
            Json(InvokeResponse {
                ok: false,
                payload: None,
                error: Some(msg.to_string()),
            }),
        )
    };

    // Check command policy
    let (platform, declared_commands) = {
        let reg = registry.lock().await;
        let node = reg.get(&node_id).ok_or_else(|| {
            err(
                StatusCode::NOT_FOUND,
                &format!("node '{node_id}' not found"),
            )
        })?;
        let result = (node.platform.clone(), node.commands.clone());
        drop(reg);
        result
    };

    let deny_list = HashSet::new();
    if !is_command_allowed(&platform, &declared_commands, &deny_list, &body.command) {
        return Err(err(
            StatusCode::FORBIDDEN,
            &format!(
                "command '{}' not allowed for platform '{platform}'",
                body.command
            ),
        ));
    }

    // Prepare the invocation
    let (_correlation_id, rx) = {
        let mut reg = registry.lock().await;
        reg.prepare_invoke(&node_id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?
    };

    // TODO: send invoke message to node via WebSocket sender
    // For now, we wait for the response with a timeout
    let timeout = tokio::time::Duration::from_millis(body.timeout_ms);
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(result)) => Ok(Json(InvokeResponse {
            ok: result.ok,
            payload: result.payload,
            error: result.error,
        })),
        Ok(Err(_)) => Err(err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "invocation channel closed unexpectedly",
        )),
        Err(_) => Err(err(StatusCode::GATEWAY_TIMEOUT, "invocation timed out")),
    }
}

#[cfg(test)]
mod auth_frame_tests {
    use std::time::Duration;

    use axum::extract::ws::Message;
    use futures::stream;

    use super::{auth_frame_holds, sent_the_key};

    /// A stream of `frames` the way a socket yields them
    fn frames(frames: &[&str]) -> impl futures::Stream<Item = Result<Message, ()>> + Unpin {
        let frames: Vec<_> = frames
            .iter()
            .map(|text| Ok(Message::Text((*text).into())))
            .collect();
        stream::iter(frames)
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_that_sends_nothing_in_time_is_refused() {
        let mut silent = stream::pending::<Result<Message, ()>>();
        assert!(!sent_the_key(&mut silent, "key", Duration::from_secs(10)).await);
    }

    #[tokio::test]
    async fn the_first_frame_has_to_carry_the_key() {
        let wait = Duration::from_secs(10);
        let auth = r#"{"type":"auth","token":"key"}"#;
        let register = r#"{"type":"register"}"#;
        assert!(sent_the_key(&mut frames(&[auth]), "key", wait).await);
        assert!(!sent_the_key(&mut frames(&[register, auth]), "key", wait).await);
        assert!(!sent_the_key(&mut frames(&[]), "key", wait).await);
    }

    #[test]
    fn only_an_auth_frame_with_the_key_counts() {
        assert!(auth_frame_holds(r#"{"type":"auth","token":"key"}"#, "key"));
        assert!(!auth_frame_holds(
            r#"{"type":"auth","token":"wrong"}"#,
            "key"
        ));
        assert!(!auth_frame_holds(r#"{"type":"auth","token":""}"#, "key"));
        assert!(!auth_frame_holds(r#"{"type":"auth"}"#, "key"));
        assert!(!auth_frame_holds(r#"{"type":"ping"}"#, "key"));
        assert!(!auth_frame_holds("not json", "key"));
    }
}
