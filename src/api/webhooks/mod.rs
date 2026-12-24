//! Webhook endpoints for channel integrations
//!
//! Webhooks take no API key: each one verifies its sender. Vortex and the
//! identity service sign the body, Telegram sends the secret the gateway
//! registered, and Teams and Google Chat send a signed bearer token

use std::sync::Arc;

use axum::{Router, routing::post};

use super::ApiState;

pub mod bearer;
pub mod google_chat;
pub mod idp;
pub mod signature;
pub mod teams;
pub mod telegram;
pub mod vortex;

/// How the Teams and Google Chat webhooks check their senders, `None` where
/// the channel is not set up, which refuses every delivery
#[derive(Debug, Clone, Default)]
pub struct WebhookAuth {
    /// Bot Framework tokens for the Teams bot's app ID
    pub teams: Option<Arc<bearer::Verifier>>,
    /// Google Chat tokens for the configured audience
    pub google_chat: Option<Arc<google_chat::ChatAuth>>,
}

impl WebhookAuth {
    /// Checks for the Teams bot `teams_app_id` (`TEAMS_CLIENT_ID`), the
    /// Google Chat audience `google_chat_audience` (`GOOGLE_CHAT_AUDIENCE`)
    /// and the project whose Workspace add-on may sign Google Chat
    /// deliveries (`GOOGLE_CHAT_PROJECT_NUMBER`), a blank value counting as
    /// unset
    #[must_use]
    pub fn new(
        teams_app_id: Option<&str>,
        google_chat_audience: Option<&str>,
        google_chat_project: Option<&str>,
    ) -> Self {
        Self {
            teams: set(teams_app_id).map(|app_id| Arc::new(teams::verifier(app_id))),
            google_chat: set(google_chat_audience).map(|audience| {
                Arc::new(google_chat::ChatAuth::new(
                    audience,
                    set(google_chat_project),
                ))
            }),
        }
    }
}

/// `value` trimmed, `None` when blank
fn set(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// Build webhooks router
pub fn router(state: Arc<ApiState>) -> Router {
    // Built once at boot: say which signed webhooks refuse everything
    if vortex::secret().is_none() {
        tracing::warn!(
            "{} not set, Vortex callbacks (scheduled reminders, check-ins, agent runs) refused",
            vortex::SECRET_VAR
        );
    }
    if idp::secret().is_none() {
        tracing::warn!(
            "{} not set, account deletion deliveries refused",
            idp::SECRET_VAR
        );
    }
    if state.webhook_auth.teams.is_none() {
        tracing::warn!("TEAMS_CLIENT_ID not set, Teams deliveries refused");
    }
    if state.webhook_auth.google_chat.is_none() {
        tracing::warn!("GOOGLE_CHAT_AUDIENCE not set, Google Chat deliveries refused");
    }
    if state.telegram_config.is_some()
        && crate::config::set_telegram_webhook_secret(
            std::env::var("TELEGRAM_WEBHOOK_SECRET").ok().as_deref(),
        )
        .is_none()
    {
        tracing::info!(
            "TELEGRAM_WEBHOOK_SECRET not set, using a secret made at boot (gateways that share a bot must set it)"
        );
    }
    Router::new()
        .route("/telegram", post(telegram::handle_update))
        .route(
            "/telegram/{account_id}",
            post(telegram::handle_account_update),
        )
        .route("/teams", post(teams::handle_activity))
        .route("/google-chat", post(google_chat::handle_event))
        .route("/vortex", post(vortex::handle_vortex_callback))
        .route("/idp", post(idp::handle_idp_event))
        .with_state(state)
}
