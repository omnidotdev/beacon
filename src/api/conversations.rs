//! Deleting web chat conversations
//!
//! The app keeps a person's conversations on their device; the gateway keeps
//! each one's text history (and the memories extracted from it) to answer in
//! context. Deleting a conversation in the app, or clearing all chats, deletes
//! that history here too

use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::delete,
};
use serde::Serialize;

use super::ApiState;
use super::auth::{AuthIdentity, AuthMethod};

/// How many conversations a delete removed
#[derive(Debug, Serialize)]
struct Deleted {
    deleted: u64,
}

/// Build the conversations router
pub fn router(state: Arc<ApiState>) -> Router {
    Router::new()
        .route("/", delete(delete_all))
        .route("/{id}", delete(delete_one))
        .with_state(state)
}

/// The user whose conversations a request may delete: the signed-in user,
/// or, on a self-hosted gateway with no signed-in user, every web
/// conversation (its one operator's). A cloud gateway takes only a signed-in
/// user, never the operator key, so one request never reaches everyone's
fn scope(state: &ApiState, identity: Option<&AuthIdentity>) -> Result<Option<String>, StatusCode> {
    match identity {
        Some(identity) if identity.method == AuthMethod::Jwt => Ok(Some(identity.user_id.clone())),
        _ if state.cloud_mode => Err(StatusCode::UNAUTHORIZED),
        _ => Ok(None),
    }
}

/// Conversation ids are the app's (UUIDs, or `web-` plus digits)
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Delete one conversation's history
async fn delete_one(
    State(state): State<Arc<ApiState>>,
    identity: Option<Extension<AuthIdentity>>,
    Path(id): Path<String>,
) -> Result<Json<Deleted>, StatusCode> {
    if !valid_id(&id) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let user = scope(&state, identity.as_deref())?;
    let deleted = state
        .session_repo
        .delete_web_conversations(user.as_deref(), Some(&id))
        .await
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
) -> Result<Json<Deleted>, StatusCode> {
    let user = scope(&state, identity.as_deref())?;
    let deleted = state
        .session_repo
        .delete_web_conversations(user.as_deref(), None)
        .await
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
