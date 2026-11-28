//! Webhook endpoints for channel integrations

use std::sync::Arc;

use axum::{Router, routing::post};

use super::ApiState;

pub mod google_chat;
pub mod idp;
pub mod teams;
pub mod telegram;
pub mod vortex;

/// Build webhooks router
pub fn router(state: Arc<ApiState>) -> Router {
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
