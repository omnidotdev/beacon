//! Microsoft Teams webhook handler
//!
//! Receives Bot Framework activities from Microsoft Teams. Each delivery
//! carries a Bot Framework token for this bot's app ID, and the bot replies
//! to the activity's `serviceUrl` with its own access token, so an activity
//! is only taken when the token is good, names that same `serviceUrl`, and
//! the URL is a Bot Framework host

use std::sync::Arc;

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use serde::{Deserialize, Serialize};

use super::bearer::{KeySource, Verifier};
use crate::api::ApiState;
use crate::channels::TeamsActivity;
use crate::context::ContextBuilder;
use crate::db::MessageRole;

/// Teams webhook response
#[derive(Serialize)]
pub struct WebhookResponse {
    pub ok: bool,
}

/// Where Bot Framework publishes the keys it signs deliveries with
pub const METADATA_URL: &str = "https://login.botframework.com/v1/.well-known/openidconfiguration";

/// The issuer of the tokens on Bot Framework deliveries
pub const ISSUER: &str = "https://api.botframework.com";

/// Hosts Bot Framework sends from and takes replies at, by suffix, in the
/// public cloud: the only cloud whose [`ISSUER`] is accepted, so a delivery
/// from a government cloud is refused before its `serviceUrl` is looked at
const SERVICE_HOST_SUFFIXES: &[&str] = &[".botframework.com", ".teams.microsoft.com"];

/// The Teams service host, which no suffix above covers
const TEAMS_SERVICE_HOST: &str = "smba.trafficmanager.net";

/// A verifier for deliveries to the bot with app ID `app_id`
#[must_use]
pub fn verifier(app_id: &str) -> Verifier {
    Verifier::new(
        KeySource::Metadata(METADATA_URL.to_string()),
        &[ISSUER],
        app_id,
    )
}

/// The claims of a delivery token this handler reads
#[derive(Deserialize)]
struct DeliveryClaims {
    /// The `serviceUrl` the token was issued for
    #[serde(alias = "serviceUrl")]
    serviceurl: Option<String>,
}

/// Whether replies may go to `url`: HTTPS on a Bot Framework host
#[must_use]
pub fn official_service_url(url: &str) -> bool {
    let Ok(uri) = url.parse::<axum::http::Uri>() else {
        return false;
    };
    let Some(host) = uri.host().map(str::to_ascii_lowercase) else {
        return false;
    };
    uri.scheme_str() == Some("https")
        && (host == TEAMS_SERVICE_HOST
            || SERVICE_HOST_SUFFIXES
                .iter()
                .any(|suffix| host.ends_with(suffix)))
}

/// Whether two service URLs are the same, ignoring case and a trailing slash
fn same_service_url(a: &str, b: &str) -> bool {
    a.trim_end_matches('/')
        .eq_ignore_ascii_case(b.trim_end_matches('/'))
}

/// Check a delivery before anything in it is acted on
///
/// # Errors
///
/// Returns the status to refuse the delivery with
async fn authorize(
    state: &ApiState,
    headers: &HeaderMap,
    activity: &TeamsActivity,
) -> Result<(), StatusCode> {
    let Some(verifier) = &state.webhook_auth.teams else {
        tracing::warn!("Teams delivery refused: TEAMS_CLIENT_ID not set");
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    let delivery = verifier
        .verify::<DeliveryClaims>(headers)
        .await
        .map_err(|refusal| {
            tracing::warn!(reason = %refusal, "Teams delivery refused");
            refusal.status()
        })?;
    // Bot Framework endorses each signing key for the channels it may sign
    // for, so a key must vouch for the activity's channel
    let endorsed = activity.channel_id.as_deref().is_some_and(|channel| {
        delivery
            .endorsements
            .as_ref()
            .is_some_and(|endorsements| endorsements.iter().any(|e| e == channel))
    });
    if !endorsed {
        tracing::warn!(
            "Teams delivery refused: signing key not endorsed for the activity's channel"
        );
        return Err(StatusCode::FORBIDDEN);
    }
    let claims = delivery.claims;
    let trusted = match (
        activity.service_url.as_deref(),
        claims.serviceurl.as_deref(),
    ) {
        (Some(url), Some(claimed)) => same_service_url(url, claimed) && official_service_url(url),
        _ => false,
    };
    if !trusted {
        tracing::warn!("Teams delivery refused: serviceUrl is not the signed Bot Framework one");
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(())
}

/// Handle incoming Teams Bot Framework activity
#[allow(clippy::too_many_lines)]
pub async fn handle_activity(
    State(state): State<Arc<ApiState>>,
    headers: HeaderMap,
    Json(activity): Json<TeamsActivity>,
) -> (StatusCode, Json<WebhookResponse>) {
    if let Err(status) = authorize(&state, &headers, &activity).await {
        return (status, Json(WebhookResponse { ok: false }));
    }

    tracing::debug!(
        activity_type = %activity.activity_type,
        id = ?activity.id,
        "received Teams activity"
    );

    // Only handle message activities
    if activity.activity_type != "message" {
        return (StatusCode::OK, Json(WebhookResponse { ok: true }));
    }

    let Some(text) = &activity.text else {
        return (StatusCode::OK, Json(WebhookResponse { ok: true }));
    };

    let Some(conversation) = &activity.conversation else {
        tracing::warn!("Teams activity without conversation");
        return (StatusCode::OK, Json(WebhookResponse { ok: true }));
    };

    let Some(service_url) = &activity.service_url else {
        tracing::warn!("Teams activity without serviceUrl");
        return (StatusCode::OK, Json(WebhookResponse { ok: true }));
    };

    let Some(from) = &activity.from else {
        tracing::warn!("Teams activity without from");
        return (StatusCode::OK, Json(WebhookResponse { ok: true }));
    };

    // Check if we have Synapse configured
    let Some(synapse) = &state.synapse else {
        tracing::warn!("no Synapse client configured for Teams webhook");
        return (StatusCode::OK, Json(WebhookResponse { ok: true }));
    };

    // Check if Teams channel is configured
    let Some(teams) = &state.teams else {
        tracing::warn!("no Teams client configured");
        return (StatusCode::OK, Json(WebhookResponse { ok: true }));
    };

    // Skip bot's own messages
    if from.id == teams.bot_id() {
        return (StatusCode::OK, Json(WebhookResponse { ok: true }));
    }

    let sender_id = from.id.clone();
    let sender_name = from.name.clone().unwrap_or_else(|| sender_id.clone());

    tracing::info!(
        conversation_id = %conversation.id,
        from = %sender_name,
        text = %text,
        "Teams message received"
    );

    // Find or create user and session
    let user = match state.user_repo.find_or_create(&sender_id).await {
        Ok(u) => u,
        Err(e) => {
            tracing::error!(error = %e, "failed to find/create user");
            return (StatusCode::OK, Json(WebhookResponse { ok: true }));
        }
    };

    let channel_id = conversation.id.clone();
    let session = match state
        .session_repo
        .find_or_create(&user.id, "teams", &channel_id, &state.persona_id)
        .await
    {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(error = %e, "failed to find/create session");
            return (StatusCode::OK, Json(WebhookResponse { ok: true }));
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

    // Send response via Teams using the service URL from the activity
    let outgoing = crate::channels::OutgoingMessage::reply(
        conversation.id.clone(),
        response,
        activity.id.clone().unwrap_or_default(),
    );
    if let Err(e) = teams
        .send_to_conversation(service_url, &conversation.id, &outgoing)
        .await
    {
        tracing::error!(error = %e, "failed to send Teams response");
    }

    (StatusCode::OK, Json(WebhookResponse { ok: true }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_only_go_to_bot_framework_hosts_over_https() {
        for url in [
            "https://smba.trafficmanager.net/amer/",
            "https://smba.trafficmanager.net/teams",
            "https://europe.webchat.botframework.com/",
            "https://smba.infra.gcc.teams.microsoft.com/",
        ] {
            assert!(official_service_url(url), "{url}");
        }
        for url in [
            "http://smba.trafficmanager.net/amer/",
            "https://evil.example/",
            "https://botframework.com.evil.example/",
            "https://evilbotframework.com/",
            "https://smba.trafficmanager.net.evil.example/",
            "https://smba.infra.gov.teams.microsoft.us/",
            "not a url",
        ] {
            assert!(!official_service_url(url), "{url}");
        }
    }

    #[test]
    fn service_urls_match_without_case_or_trailing_slash() {
        assert!(same_service_url(
            "https://smba.trafficmanager.net/amer/",
            "https://SMBA.trafficmanager.net/amer"
        ));
        assert!(!same_service_url(
            "https://smba.trafficmanager.net/amer/",
            "https://smba.trafficmanager.net/emea/"
        ));
    }
}
