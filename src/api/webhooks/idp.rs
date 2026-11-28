//! Identity provider webhooks: account lifecycle events from Gatekeeper
//!
//! Delivered by a Vortex subscription in the flat shape
//! `{ "eventType": ..., "userId": ... }` and signed `x-idp-signature`
//! (hex HMAC-SHA256 of the raw body under `IDP_WEBHOOK_SECRET`)
//!
//! `user.deleted` deletes everything the gateway keeps for the account. Other
//! events are acknowledged and ignored

use std::sync::Arc;

use axum::{
    Json,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::Sha256;

use crate::api::ApiState;
use crate::db::UserRepo;

type HmacSha256 = Hmac<Sha256>;

/// Env var holding the signing secret Vortex uses for this subscription
pub const SECRET_VAR: &str = "IDP_WEBHOOK_SECRET";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IdpEvent {
    event_type: Option<String>,
    user_id: Option<String>,
}

/// The signing secret, read once from the environment
fn secret() -> Option<&'static str> {
    static SECRET: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    SECRET
        .get_or_init(|| std::env::var(SECRET_VAR).ok().filter(|s| !s.is_empty()))
        .as_deref()
}

/// Whether `signature` (hex) is the HMAC of `body` under `secret`, compared in
/// constant time
fn signature_valid(body: &[u8], signature: &str, secret: &str) -> bool {
    let Ok(signature) = hex::decode(signature) else {
        return false;
    };
    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&signature).is_ok()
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
    let Some(secret) = secret else {
        return Err((StatusCode::SERVICE_UNAVAILABLE, "webhook not configured"));
    };
    let signature = headers
        .get("x-idp-signature")
        .and_then(|v| v.to_str().ok())
        .ok_or((StatusCode::UNAUTHORIZED, "missing signature"))?;
    if !signature_valid(body, signature, secret) {
        return Err((StatusCode::UNAUTHORIZED, "invalid signature"));
    }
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

    match UserRepo::new(state.db.clone()).delete(&user_id).await {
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
