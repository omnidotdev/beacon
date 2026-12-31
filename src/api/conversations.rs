//! Listing, reading and deleting web chat conversations
//!
//! The app keeps a person's conversations on their device; the gateway keeps
//! each one's text history (and the memories extracted from it) to answer in
//! context. A signed-in user can list and read theirs, so the app shows them
//! on every device. Deleting a conversation in the app, or clearing all chats,
//! deletes that history here too

use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{delete, get},
};
use serde::Serialize;

use super::ApiState;
use super::auth::{AuthIdentity, RequestScope, request_scope};
use crate::db::MessageRole;

/// How many conversations a delete removed
#[derive(Debug, Serialize)]
struct Deleted {
    deleted: u64,
}

/// A conversation in the list
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ConversationSummary {
    id: String,
    /// The start of its first message, or none when it holds no message
    first_message: Option<String>,
    /// Unix milliseconds
    updated_at: i64,
}

/// A user's conversations, newest first
#[derive(Debug, Serialize)]
struct ConversationList {
    conversations: Vec<ConversationSummary>,
}

/// One message of a conversation
#[derive(Debug, Serialize)]
struct ConversationMessage {
    id: String,
    role: &'static str,
    content: String,
    /// Unix milliseconds
    timestamp: i64,
}

/// A conversation's messages, oldest first
#[derive(Debug, Serialize)]
struct ConversationMessages {
    messages: Vec<ConversationMessage>,
}

/// Build the conversations router
pub fn router(state: Arc<ApiState>) -> Router {
    Router::new()
        .route("/", get(list).delete(delete_all))
        .route("/{id}", delete(delete_one))
        .route("/{id}/messages", get(messages))
        .with_state(state)
}

/// Whose conversations a request may reach: the signed-in user's, or on a
/// self-hosted gateway, the local person's (the operator key counts as
/// theirs). A cloud gateway takes only a signed-in user, never the operator
/// key. No request ever reaches everyone's
async fn scope(
    state: &ApiState,
    identity: Option<&AuthIdentity>,
    headers: &HeaderMap,
) -> Result<Owner, StatusCode> {
    match request_scope(state, identity, headers).await? {
        RequestScope::User(user_id) => Ok(Owner::User(user_id)),
        RequestScope::Operator if state.cloud_mode => Err(StatusCode::UNAUTHORIZED),
        RequestScope::Operator | RequestScope::Local => Ok(Owner::Local),
    }
}

/// Who owns the conversations a request reaches
enum Owner {
    User(String),
    /// The local person on a gateway with no signed-in users of its own
    Local,
}

/// Conversation ids are the app's (UUIDs, or `web-` plus digits)
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// List the signed-in user's conversations. A gateway with no signed-in user
/// lists none: its local chats are kept by the device they were held on, and
/// it cannot tell who is asking
async fn list(
    State(state): State<Arc<ApiState>>,
    identity: Option<Extension<AuthIdentity>>,
    headers: HeaderMap,
) -> Result<Json<ConversationList>, StatusCode> {
    let conversations = match scope(&state, identity.as_deref(), &headers).await? {
        Owner::User(user_id) => state
            .session_repo
            .list_web_conversations(&user_id)
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "could not list conversations");
                StatusCode::INTERNAL_SERVER_ERROR
            })?,
        Owner::Local => Vec::new(),
    };
    Ok(Json(ConversationList {
        conversations: conversations
            .into_iter()
            .map(|conversation| ConversationSummary {
                id: conversation.id,
                first_message: conversation.first_message,
                updated_at: conversation.updated_at.timestamp_millis(),
            })
            .collect(),
    }))
}

/// Read one of the signed-in user's conversations. Someone else's, or one
/// that does not exist, reads as empty
async fn messages(
    State(state): State<Arc<ApiState>>,
    identity: Option<Extension<AuthIdentity>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<ConversationMessages>, StatusCode> {
    if !valid_id(&id) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let messages = match scope(&state, identity.as_deref(), &headers).await? {
        Owner::User(user_id) => state
            .session_repo
            .get_web_conversation_messages(&user_id, &id)
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "could not read a conversation");
                StatusCode::INTERNAL_SERVER_ERROR
            })?,
        Owner::Local => Vec::new(),
    };
    Ok(Json(ConversationMessages {
        messages: messages
            .into_iter()
            .filter_map(|message| {
                Some(ConversationMessage {
                    role: match message.role {
                        MessageRole::User => "user",
                        MessageRole::Assistant => "assistant",
                        // A summary kept for the model, never shown
                        MessageRole::System => return None,
                    },
                    id: message.id,
                    content: message.content,
                    timestamp: message.created_at.timestamp_millis(),
                })
            })
            .collect(),
    }))
}

/// Delete one conversation's history
async fn delete_one(
    State(state): State<Arc<ApiState>>,
    identity: Option<Extension<AuthIdentity>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Deleted>, StatusCode> {
    if !valid_id(&id) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let deleted = match scope(&state, identity.as_deref(), &headers).await? {
        Owner::User(user_id) => {
            state
                .chat_turns
                .forget(|user, conversation| user == user_id && conversation == id);
            state
                .session_repo
                .delete_web_conversations(&user_id, Some(&id))
                .await
        }
        // The local chat is the one a signed-out socket on it runs as, or a
        // legacy one kept under its own id
        Owner::Local => {
            let user = super::websocket::signed_out_user_id(state.jwt_cache.is_some(), &id);
            state
                .chat_turns
                .forget(|owner, conversation| owner == user && conversation == id);
            state
                .session_repo
                .delete_local_web_conversation(&user, &id)
                .await
        }
    }
    .map_err(|e| {
        tracing::error!(error = %e, "could not delete a conversation's history");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    Ok(Json(Deleted { deleted }))
}

/// Delete every web conversation's history (the app's Clear all chats)
async fn delete_all(
    State(state): State<Arc<ApiState>>,
    identity: Option<Extension<AuthIdentity>>,
    headers: HeaderMap,
) -> Result<Json<Deleted>, StatusCode> {
    let deleted = match scope(&state, identity.as_deref(), &headers).await? {
        Owner::User(user_id) => {
            state.chat_turns.forget(|user, _| user == user_id);
            state
                .session_repo
                .delete_web_conversations(&user_id, None)
                .await
        }
        Owner::Local => {
            state
                .chat_turns
                .forget(|user, _| crate::db::is_local_user(user));
            state.session_repo.delete_local_web_conversations().await
        }
    }
    .map_err(|e| {
        tracing::error!(error = %e, "could not delete conversation history");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    Ok(Json(Deleted { deleted }))
}

#[cfg(test)]
mod tests {
    use super::valid_id;

    #[test]
    fn takes_only_app_conversation_ids() {
        assert!(valid_id("95624051-4a7d-45ad-bfbe-56110878be91"));
        assert!(valid_id("web-1795892033344"));
        assert!(!valid_id(""));
        assert!(!valid_id("a' OR 1=1"));
        assert!(!valid_id(&"a".repeat(129)));
    }
}
