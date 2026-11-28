//! Aether entitlement middleware
//!
//! Enforces feature entitlements before processing AI requests. Skips checks
//! for unauthenticated or non-JWT requests.
//!
//! Fails closed: when Aether or the personal workspace lookup cannot answer,
//! the request is refused with 503 rather than let through unchecked
//!
//! Spend is bounded by credits, which the Synapse gateway checks (402 before
//! spend) and deducts for every managed request, so there is no message or
//! request quota here

use std::sync::Arc;

use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use super::gateway_error::UNAVAILABLE_MESSAGE;
use super::{BillingState, CachedEntitlement, CachedUsage, WorkspaceError};
use crate::api::jwt::JwksCache;
use crate::api::managed::REAUTH_MESSAGE;

const FEATURE_KEY_API_ACCESS: &str = "api_access";
const FEATURE_KEY_VOICE_ENABLED: &str = "voice_enabled";
const METER_KEY_CONVERSATIONS: &str = "conversations";

/// Extract a Bearer token from the Authorization header
fn extract_bearer(req: &Request) -> Option<String> {
    req.headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(String::from)
}

/// Enforce Aether entitlements.
///
/// 1. Extracts and validates the Bearer JWT.
/// 2. Resolves the personal workspace the user's usage bills → 401 when the
///    token names none (the user signs in again).
/// 3. Checks `api_access` entitlement → 403 if denied.
/// 4. Checks `voice_enabled` for voice endpoints → 403 if denied.
/// 5. Passes through if all checks pass.
///
/// Refuses with 503 when Aether or the workspace lookup is unreachable.
///
/// Skips checks when:
/// - No Authorization header is present (unauthenticated route)
/// - JWT validation fails (other middleware will reject the request)
pub async fn billing_middleware(
    billing: BillingState,
    jwt_cache: Arc<JwksCache>,
    request: Request,
    next: Next,
) -> Response {
    // Extract bearer token — skip if absent (public or non-JWT path)
    let Some(token) = extract_bearer(&request) else {
        return next.run(request).await;
    };

    // Skip billing for marketplace management and plan lookups, no AI
    // consumption (the plan lookup must work even without AI access)
    let path = request.uri().path().to_owned();
    if path.starts_with("/api/skills")
        || path.starts_with("/api/personas/marketplace")
        || path.starts_with("/api/billing")
    {
        return next.run(request).await;
    }

    // Validate JWT and extract user ID from sub claim
    let sub = match jwt_cache.validate(&token).await {
        Ok(claims) => claims.sub,
        Err(e) => {
            tracing::debug!(error = %e, "JWT validation failed, skipping billing checks");
            return next.run(request).await;
        }
    };

    match check_access(&billing, &sub, &token, &path).await {
        Ok(()) => next.run(request).await,
        Err(refusal) => refusal.into_response(),
    }
}

/// Check that the user `sub` may use `path`, refusing with the response to
/// send when not. Any billing lookup that cannot answer refuses (fail closed)
async fn check_access(
    billing: &BillingState,
    sub: &str,
    token: &str,
    path: &str,
) -> Result<(), Refusal> {
    // Entitlements belong to the workspace the user's usage bills (their
    // personal workspace), learned here from their own token. The user entity
    // is never checked instead: a token without the personal workspace must
    // sign in again, and a failed lookup refuses
    let entity = match billing.workspaces.resolve(sub, token).await {
        Ok(entity) => entity,
        Err(WorkspaceError::ReauthRequired) => {
            return Err(Refusal::Reauth);
        }
        Err(WorkspaceError::Unavailable) => {
            tracing::error!("personal workspace unavailable, refusing request (fail closed)");
            return Err(Refusal::Unavailable);
        }
    };
    let entity_type = entity.kind();
    let entity_id = entity.entity_id.as_str();

    // Check api_access entitlement → 403 if denied
    match check_entitlement(billing, entity_type, entity_id).await {
        Ok(true) => {}
        Ok(false) => {
            return Err(Refusal::Forbidden(
                "API access not granted for this account",
            ));
        }
        Err(e) => return Err(aether_unreachable(&e)),
    }

    // Check voice entitlement for voice endpoints → 403 if denied
    if path.starts_with("/api/voice/transcribe") || path.starts_with("/api/voice/synthesize") {
        match check_voice_entitlement(billing, entity_type, entity_id).await {
            Ok(true) => {}
            Ok(false) => {
                return Err(Refusal::Forbidden(
                    "voice features not available on your plan",
                ));
            }
            Err(e) => return Err(aether_unreachable(&e)),
        }
    }

    Ok(())
}

/// Check the `api_access` entitlement, using cache when available
async fn check_entitlement(
    state: &BillingState,
    entity_type: &str,
    entity_id: &str,
) -> Result<bool, synapse_billing::BillingError> {
    // Check cache first
    if let Some(cached) =
        state
            .cache
            .get_entitlement(entity_type, entity_id, FEATURE_KEY_API_ACCESS)
    {
        return Ok(cached.has_access);
    }

    // Cache miss — call Aether
    let response = state
        .client
        .check_entitlement(entity_type, entity_id, FEATURE_KEY_API_ACCESS)
        .await?;

    state.cache.put_entitlement(
        entity_type,
        entity_id,
        FEATURE_KEY_API_ACCESS,
        CachedEntitlement {
            has_access: response.has_access,
        },
    );

    Ok(response.has_access)
}

/// Check the `voice_enabled` entitlement, using cache when available
async fn check_voice_entitlement(
    state: &BillingState,
    entity_type: &str,
    entity_id: &str,
) -> Result<bool, synapse_billing::BillingError> {
    // Check cache first
    if let Some(cached) =
        state
            .cache
            .get_entitlement(entity_type, entity_id, FEATURE_KEY_VOICE_ENABLED)
    {
        return Ok(cached.has_access);
    }

    // Cache miss — call Aether
    let response = state
        .client
        .check_entitlement(entity_type, entity_id, FEATURE_KEY_VOICE_ENABLED)
        .await?;

    state.cache.put_entitlement(
        entity_type,
        entity_id,
        FEATURE_KEY_VOICE_ENABLED,
        CachedEntitlement {
            has_access: response.has_access,
        },
    );

    Ok(response.has_access)
}

/// Check the `conversations` usage meter, using cache when available.
///
/// Used by callers (e.g. WebSocket handler) to gate new conversation creation.
///
/// # Errors
///
/// Returns an error if the billing service cannot be reached or rejects the usage check.
pub async fn check_conversations_usage(
    state: &BillingState,
    entity_type: &str,
    entity_id: &str,
) -> Result<bool, synapse_billing::BillingError> {
    // Check cache first
    if let Some(cached) = state
        .cache
        .get_usage(entity_type, entity_id, METER_KEY_CONVERSATIONS)
    {
        return Ok(cached.allowed);
    }

    // Cache miss — call Aether
    let response = state
        .client
        .check_usage(entity_type, entity_id, METER_KEY_CONVERSATIONS, 1.0)
        .await?;

    state.cache.put_usage(
        entity_type,
        entity_id,
        METER_KEY_CONVERSATIONS,
        CachedUsage {
            allowed: response.allowed,
        },
    );

    Ok(response.allowed)
}

/// Why a request was refused
#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    /// The token names no personal workspace, so the user signs in again
    Reauth,
    /// A billing check could not be answered (fail closed)
    Unavailable,
    /// The workspace's plan does not grant the feature
    Forbidden(&'static str),
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        match self {
            Self::Reauth => (StatusCode::UNAUTHORIZED, REAUTH_MESSAGE).into_response(),
            // Plain words with no internals
            Self::Unavailable => {
                (StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE_MESSAGE).into_response()
            }
            Self::Forbidden(message) => (StatusCode::FORBIDDEN, message).into_response(),
        }
    }
}

/// Log an Aether error and refuse the request (fail closed)
fn aether_unreachable(error: &synapse_billing::BillingError) -> Refusal {
    tracing::error!(error = %error, "Aether unreachable, refusing request (fail closed)");
    Refusal::Unavailable
}

#[cfg(test)]
mod tests {
    use secrecy::SecretString;

    use super::*;
    use crate::billing::BillingConfig;

    const USER: &str = "0b9f5e3c-6a1d-4c2e-9f3a-1b2c3d4e5f60";
    const PERSONAL: &str = "7c1e2d3f-4a5b-4c6d-8e9f-0a1b2c3d4e5f";

    /// Billing pointed at a closed local port, so every Aether and
    /// Gatekeeper call fails to connect
    fn billing_down() -> BillingState {
        BillingState::from_config(BillingConfig {
            base_url: "http://127.0.0.1:9/".parse().unwrap(),
            service_api_key: SecretString::from("svc-key"),
            cache_ttl_secs: 60,
            auth_base_url: Some("http://127.0.0.1:9".to_string()),
            gatekeeper_service_key: None,
        })
        .unwrap()
    }

    async fn refusal_body(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn refuses_when_the_workspace_lookup_is_down() {
        let refusal = check_access(&billing_down(), USER, "token", "/api/chat")
            .await
            .unwrap_err();
        assert_eq!(refusal, Refusal::Unavailable);
        let response = refusal.into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(refusal_body(response).await, UNAVAILABLE_MESSAGE);
    }

    #[tokio::test]
    async fn refuses_when_aether_is_down() {
        let billing = billing_down();
        billing.workspaces.remember(USER, PERSONAL).await;

        let refusal = check_access(&billing, USER, "token", "/api/chat")
            .await
            .unwrap_err();
        assert_eq!(refusal, Refusal::Unavailable);
    }

    #[tokio::test]
    async fn the_conversations_check_errors_when_aether_is_down() {
        let billing = billing_down();
        let checked = check_conversations_usage(&billing, "organization", PERSONAL).await;
        assert!(checked.is_err());
    }
}
