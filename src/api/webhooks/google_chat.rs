//! Google Chat webhook handler
//!
//! Receives events from Google Chat via HTTP push. Google signs each one
//! with a bearer token for the audience set in the Chat app's settings, and
//! an event is only taken when that token checks out

use std::sync::Arc;

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use serde::{Deserialize, Serialize};

use super::bearer::{KeySource, Refusal, Verifier};
use crate::api::ApiState;
use crate::channels::GoogleChatEvent;
use crate::context::ContextBuilder;
use crate::db::MessageRole;

/// Google Chat webhook response
#[derive(Serialize)]
pub struct WebhookResponse {
    /// Response text (Google Chat expects this for synchronous replies)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// The account Google Chat signs deliveries as
pub const CHAT_ISSUER: &str = "chat@system.gserviceaccount.com";

/// The keys Google Chat signs project-number tokens with
const CHAT_KEYS: &str =
    "https://www.googleapis.com/service_accounts/v1/jwk/chat@system.gserviceaccount.com";

/// The keys Google signs ID tokens with
const GOOGLE_KEYS: &str = "https://www.googleapis.com/oauth2/v3/certs";

/// The issuers of Google ID tokens
const GOOGLE_ISSUERS: &[&str] = &["https://accounts.google.com", "accounts.google.com"];

/// Checks the bearer token on a Google Chat delivery
///
/// With the project number as audience, Google Chat signs the token itself,
/// as [`CHAT_ISSUER`]. With the endpoint URL as audience, the token is a
/// Google ID token, and it must be for [`CHAT_ISSUER`]'s verified email, or
/// for the Workspace add-on account of the configured project when the
/// Chat app is built as a Workspace add-on
#[derive(Debug)]
pub struct ChatAuth {
    verifier: Verifier,
    /// The emails an ID token may be for, empty with a project number
    /// audience, whose tokens are not ID tokens
    signers: Vec<String>,
}

/// The claims of a Google ID token this handler reads
#[derive(Deserialize)]
struct IdTokenClaims {
    email: Option<String>,
    email_verified: Option<bool>,
}

/// The account Google signs a project's Workspace add-on requests as
fn addon_signer(project_number: &str) -> String {
    format!("service-{project_number}@gcp-sa-gsuiteaddons.iam.gserviceaccount.com")
}

/// The signers an endpoint audience takes: Google Chat, and the Workspace
/// add-on account of `addon_project` when it is a project number
fn id_token_signers(addon_project: Option<&str>) -> Vec<String> {
    let mut signers = vec![CHAT_ISSUER.to_string()];
    match addon_project
        .map(str::trim)
        .filter(|number| !number.is_empty())
    {
        Some(number) if number.bytes().all(|b| b.is_ascii_digit()) => {
            signers.push(addon_signer(number));
        }
        Some(_) => tracing::warn!(
            "GOOGLE_CHAT_PROJECT_NUMBER is not a project number, Workspace add-on deliveries refused"
        ),
        None => {}
    }
    signers
}

impl ChatAuth {
    /// Checks for deliveries signed for `audience`: a project number, or the
    /// endpoint URL (anything starting with `https://` or `http://`).
    /// `addon_project` (`GOOGLE_CHAT_PROJECT_NUMBER`) also lets that
    /// project's Workspace add-on account sign for an endpoint audience
    #[must_use]
    pub fn new(audience: &str, addon_project: Option<&str>) -> Self {
        let audience = audience.trim();
        if is_url(audience) {
            Self {
                verifier: Verifier::new(
                    KeySource::Jwks(GOOGLE_KEYS.to_string()),
                    GOOGLE_ISSUERS,
                    audience,
                ),
                signers: id_token_signers(addon_project),
            }
        } else {
            Self {
                verifier: Verifier::new(
                    KeySource::Jwks(CHAT_KEYS.to_string()),
                    &[CHAT_ISSUER],
                    audience,
                ),
                signers: Vec::new(),
            }
        }
    }

    /// Check the delivery's bearer token
    ///
    /// # Errors
    ///
    /// Returns why the delivery was refused
    pub async fn check(&self, headers: &HeaderMap) -> Result<(), Refusal> {
        if self.signers.is_empty() {
            return self
                .verifier
                .verify::<serde_json::Value>(headers)
                .await
                .map(drop);
        }
        let claims: IdTokenClaims = self.verifier.verify(headers).await?.claims;
        let signer = claims
            .email
            .as_deref()
            .is_some_and(|email| self.signers.iter().any(|signer| signer == email));
        if signer && claims.email_verified == Some(true) {
            Ok(())
        } else {
            Err(Refusal::Invalid(
                "ID token is not Google Chat's".to_string(),
            ))
        }
    }
}

fn is_url(audience: &str) -> bool {
    audience.starts_with("https://") || audience.starts_with("http://")
}

#[cfg(test)]
impl ChatAuth {
    /// Checks for `audience` that hold the test key instead of Google's
    #[must_use]
    pub fn with_test_key(audience: &str, addon_project: Option<&str>) -> Self {
        let id_token = is_url(audience);
        let issuers: &[&str] = if id_token {
            GOOGLE_ISSUERS
        } else {
            &[CHAT_ISSUER]
        };
        Self {
            verifier: Verifier::with_test_key(issuers, audience),
            signers: if id_token {
                id_token_signers(addon_project)
            } else {
                Vec::new()
            },
        }
    }
}

/// Handle incoming Google Chat event
#[allow(clippy::too_many_lines)]
pub async fn handle_event(
    State(state): State<Arc<ApiState>>,
    headers: HeaderMap,
    Json(event): Json<GoogleChatEvent>,
) -> (StatusCode, Json<WebhookResponse>) {
    let Some(auth) = &state.webhook_auth.google_chat else {
        tracing::warn!("Google Chat delivery refused: GOOGLE_CHAT_AUDIENCE not set");
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(WebhookResponse { text: None }),
        );
    };
    if let Err(refusal) = auth.check(&headers).await {
        tracing::warn!(reason = %refusal, "Google Chat delivery refused");
        return (refusal.status(), Json(WebhookResponse { text: None }));
    }

    tracing::debug!(
        event_type = %event.event_type,
        "received Google Chat event"
    );

    // Handle ADDED_TO_SPACE event
    if event.event_type == "ADDED_TO_SPACE" {
        let space_name = event.space.as_ref().map_or("unknown", |s| &s.name);
        tracing::info!(space = %space_name, "Bot added to Google Chat space");
        return (
            StatusCode::OK,
            Json(WebhookResponse {
                text: Some("Hello! I'm ready to help.".to_string()),
            }),
        );
    }

    // Only handle MESSAGE events
    if event.event_type != "MESSAGE" {
        return (StatusCode::OK, Json(WebhookResponse { text: None }));
    }

    let Some(message) = &event.message else {
        return (StatusCode::OK, Json(WebhookResponse { text: None }));
    };

    let Some(text) = &message.text else {
        return (StatusCode::OK, Json(WebhookResponse { text: None }));
    };

    let Some(space) = &event.space else {
        tracing::warn!("Google Chat event without space");
        return (StatusCode::OK, Json(WebhookResponse { text: None }));
    };

    // Skip bot messages
    if let Some(sender) = &message.sender
        && sender.user_type.as_deref() == Some("BOT")
    {
        return (StatusCode::OK, Json(WebhookResponse { text: None }));
    }

    // Check if we have Synapse configured
    let Some(synapse) = &state.synapse else {
        tracing::warn!("no Synapse client configured for Google Chat webhook");
        return (StatusCode::OK, Json(WebhookResponse { text: None }));
    };

    let sender = message.sender.as_ref();
    let sender_id = sender.map_or_else(String::new, |s| s.name.clone());
    let sender_name = sender
        .and_then(|s| s.display_name.clone())
        .unwrap_or_else(|| sender_id.clone());

    tracing::info!(
        space = %space.name,
        from = %sender_name,
        text = %text,
        "Google Chat message received"
    );

    // Find or create user and session
    let user = match state.user_repo.find_or_create(&sender_id).await {
        Ok(u) => u,
        Err(e) => {
            tracing::error!(error = %e, "failed to find/create user");
            return (StatusCode::OK, Json(WebhookResponse { text: None }));
        }
    };

    let channel_id = space.name.clone();
    let session = match state
        .session_repo
        .find_or_create(&user.id, "google_chat", &channel_id, &state.persona_id)
        .await
    {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(error = %e, "failed to find/create session");
            return (StatusCode::OK, Json(WebhookResponse { text: None }));
        }
    };

    // Store user message
    if let Err(e) = state
        .session_repo
        .add_message(&session.id, MessageRole::User, text)
        .await
    {
        tracing::warn!(error = %e, "failed to store user message");
    }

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
            Some((&state.memory_repo, text)),
        )
        .await;

    if let Ok(ctx) = &built_context {
        tracing::debug!(
            session = %session.id,
            estimated_tokens = ctx.estimated_tokens,
            message_count = ctx.messages.len(),
            "built conversation context"
        );
    }

    // Build augmented prompt with context and history
    let augmented_prompt = built_context
        .as_ref()
        .map_or_else(|_| text.clone(), |ctx| ctx.format_prompt(text));

    // Process with Synapse
    let request = synapse_client::ChatRequest {
        model: state.llm_model.clone(),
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

    let response = match synapse.chat_completion(&request).await {
        Ok(resp) => crate::agent::answer::completion_reply(&resp),
        Err(e) => {
            tracing::error!(error = %e, "synapse error");
            crate::billing::gateway_error::channel_reply(&e.to_string())
        }
    };

    // Store assistant response
    if let Err(e) = state
        .session_repo
        .add_message(&session.id, MessageRole::Assistant, &response)
        .await
    {
        tracing::warn!(error = %e, "failed to store assistant message");
    }

    // Return synchronous response (Google Chat supports this)
    (
        StatusCode::OK,
        Json(WebhookResponse {
            text: Some(response),
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::webhooks::bearer::test_keys::{at, sign};

    fn bearer(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        headers
    }

    #[tokio::test]
    async fn a_project_number_audience_takes_tokens_google_chat_signed() {
        let auth = ChatAuth::with_test_key("123456789", None);
        let good = sign(&serde_json::json!({
            "iss": CHAT_ISSUER, "aud": "123456789", "exp": at(600),
        }));
        assert!(auth.check(&bearer(&good)).await.is_ok());

        let other_project = sign(&serde_json::json!({
            "iss": CHAT_ISSUER, "aud": "987654321", "exp": at(600),
        }));
        assert!(auth.check(&bearer(&other_project)).await.is_err());

        let not_chat = sign(&serde_json::json!({
            "iss": "someone@example.iam.gserviceaccount.com", "aud": "123456789", "exp": at(600),
        }));
        assert!(auth.check(&bearer(&not_chat)).await.is_err());
    }

    #[tokio::test]
    async fn an_endpoint_audience_takes_only_google_chats_id_tokens() {
        let url = "https://beacon.example.com/api/webhooks/google-chat";
        let auth = ChatAuth::with_test_key(url, Some("123456789"));
        let token = |email: &str, verified: bool| {
            sign(&serde_json::json!({
                "iss": "https://accounts.google.com", "aud": url, "exp": at(600),
                "email": email, "email_verified": verified,
            }))
        };
        assert!(auth.check(&bearer(&token(CHAT_ISSUER, true))).await.is_ok());
        assert!(
            auth.check(&bearer(&token(CHAT_ISSUER, false)))
                .await
                .is_err()
        );
        assert!(
            auth.check(&bearer(&token("someone@example.com", true)))
                .await
                .is_err()
        );

        // The configured project's Workspace add-on account, and no other's
        let addon = |project: &str| token(&addon_signer(project), true);
        assert!(auth.check(&bearer(&addon("123456789"))).await.is_ok());
        assert!(auth.check(&bearer(&addon("987654321"))).await.is_err());
        let no_project = ChatAuth::with_test_key(url, None);
        assert!(
            no_project
                .check(&bearer(&addon("123456789")))
                .await
                .is_err()
        );
        let not_a_number = ChatAuth::with_test_key(url, Some("123*"));
        assert!(not_a_number.check(&bearer(&addon("123*"))).await.is_err());

        // A token Google Chat signed itself is not an ID token
        let self_signed = sign(&serde_json::json!({
            "iss": CHAT_ISSUER, "aud": url, "exp": at(600),
            "email": CHAT_ISSUER, "email_verified": true,
        }));
        assert!(auth.check(&bearer(&self_signed)).await.is_err());
    }
}
