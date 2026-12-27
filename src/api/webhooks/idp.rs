//! Identity provider webhooks: account lifecycle events from Gatekeeper
//!
//! Delivered by a Vortex subscription in the flat shape
//! `{ "eventType": ..., "userId": ... }` and signed `x-idp-signature`
//! (hex HMAC-SHA256 of the raw body under `IDP_WEBHOOK_SECRET`)
//!
//! `user.deleted` deletes everything the gateway keeps for the account,
//! records it as deleted so no later token creates it again, and closes its
//! open chat sockets. Other events are acknowledged and ignored

use std::sync::Arc;

use axum::{
    Json,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;

use crate::api::ApiState;

/// Env var holding the signing secret Vortex uses for this subscription
pub const SECRET_VAR: &str = "IDP_WEBHOOK_SECRET";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IdpEvent {
    event_type: Option<String>,
    user_id: Option<String>,
}

/// The signing secret, read once from the environment
#[must_use]
pub fn secret() -> Option<&'static str> {
    static SECRET: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    SECRET
        .get_or_init(|| super::signature::secret_from_env(SECRET_VAR))
        .as_deref()
}

/// Ids Gatekeeper issues; anything else is refused before touching data
fn valid_user_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// What a delivery is answered with, and whether it may change data
fn verify(
    headers: &HeaderMap,
    body: &[u8],
    secret: Option<&str>,
) -> Result<Option<String>, (StatusCode, &'static str)> {
    // Deleting accounts is never done unsigned, on any gateway
    super::signature::verify(headers, "x-idp-signature", body, secret)?;
    let event: IdpEvent =
        serde_json::from_slice(body).map_err(|_| (StatusCode::BAD_REQUEST, "invalid body"))?;
    if event.event_type.as_deref() != Some("user.deleted") {
        return Ok(None);
    }
    match event.user_id {
        Some(id) if valid_user_id(&id) => Ok(Some(id)),
        _ => Err((StatusCode::BAD_REQUEST, "invalid userId")),
    }
}

/// End a deleted account on this gateway
///
/// Closes its open chat sockets, deletes everything kept for it and records
/// it as deleted, then closes any socket that opened meanwhile and deletes
/// once more. Sockets are closed first so no turn in flight writes for the
/// account while it is deleted, and the deletion runs again after the second
/// close so a `users` row a racing first chat inserted does not outlive it
///
/// # Errors
///
/// Returns error if either deletion fails; the sockets are closed regardless
pub async fn end_account(state: &ApiState, user_id: &str) -> crate::Result<()> {
    state.account_closures.close(user_id);
    state.chat_turns.end_user(user_id);
    let deleted = state.user_repo.delete_account(user_id).await;
    state.account_closures.close(user_id);
    state.chat_turns.end_user(user_id);
    // Idempotent, so running it again is harmless
    let swept = state.user_repo.delete_account(user_id).await;
    deleted.and(swept)
}

/// Handle an identity event. A failure is answered with an error so Vortex
/// retries; deletion is idempotent, so a retry or duplicate is harmless
pub async fn handle_idp_event(
    State(state): State<Arc<ApiState>>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<serde_json::Value>) {
    let user_id = match verify(&headers, &body, secret()) {
        Ok(Some(user_id)) => user_id,
        Ok(None) => {
            return (
                StatusCode::OK,
                Json(serde_json::json!({ "received": true })),
            );
        }
        Err((status, error)) => {
            tracing::warn!(%status, error, "identity webhook refused");
            return (status, Json(serde_json::json!({ "error": error })));
        }
    };

    match end_account(&state, &user_id).await {
        Ok(()) => {
            tracing::info!(user_id = %user_id, "deleted a deleted account's data");
            (
                StatusCode::OK,
                Json(serde_json::json!({ "received": true })),
            )
        }
        Err(e) => {
            tracing::error!(error = %e, "could not delete a deleted account's data, will retry");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "internal error" })),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hmac::{Hmac, Mac};
    use sha2::Sha256;

    type HmacSha256 = Hmac<Sha256>;

    fn signed(body: &str, secret: &str) -> HeaderMap {
        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body.as_bytes());
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-idp-signature",
            hex::encode(mac.finalize().into_bytes()).parse().unwrap(),
        );
        headers
    }

    #[test]
    fn takes_a_signed_user_deleted() {
        let body =
            r#"{"eventType":"user.deleted","userId":"0d85be29-2249-4f8a-9966-64c6ea3a572a"}"#;
        assert_eq!(
            verify(&signed(body, "s"), body.as_bytes(), Some("s")).unwrap(),
            Some("0d85be29-2249-4f8a-9966-64c6ea3a572a".to_string())
        );
    }

    #[test]
    fn refuses_unsigned_wrongly_signed_or_unconfigured() {
        let body = r#"{"eventType":"user.deleted","userId":"u1"}"#;
        assert_eq!(
            verify(&HeaderMap::new(), body.as_bytes(), Some("s"))
                .unwrap_err()
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            verify(&signed(body, "other"), body.as_bytes(), Some("s"))
                .unwrap_err()
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            verify(&signed(body, "s"), body.as_bytes(), None)
                .unwrap_err()
                .0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[test]
    fn ignores_other_events_and_refuses_bad_ids() {
        let other = r#"{"eventType":"organization.deleted","organizationId":"o1"}"#;
        assert_eq!(
            verify(&signed(other, "s"), other.as_bytes(), Some("s")).unwrap(),
            None
        );
        let bad = r#"{"eventType":"user.deleted","userId":"a b; drop"}"#;
        assert_eq!(
            verify(&signed(bad, "s"), bad.as_bytes(), Some("s"))
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );
    }
}
