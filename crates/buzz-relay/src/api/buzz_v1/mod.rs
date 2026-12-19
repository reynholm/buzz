//! Private accessory API. Conversation authority remains signed Nostr events.

mod activity;
mod auth;
mod handlers;
mod signal;

use crate::state::AppState;
use axum::{
    routing::{get, post},
    Router,
};
use std::sync::Arc;

/// Public accessory prefix, shared by routing and capability discovery.
pub const BASE_PATH: &str = "/buzz/v1";

/// Read-only activity list and mentions alongside the original sidebar.
pub const ACTIVITY_READ_EXTENSION: &str = "buzz-v1-activity-read";

/// Additional per-message and carryover intents, advertised after writer rollout.
pub const ACTIVITY_WRITE_EXTENSION: &str = "buzz-v1-activity-write";

/// Thread follow intents through the activity writer.
pub const THREAD_FOLLOW_EXTENSION: &str = "buzz-v1-thread-follow";

/// The `supported_extensions` name of the optional read-state signal (`docs/buzz-v1-activity.md`, Read-state signal). Discovery lists it
/// only where `buzz_v1` is served and only when
/// `BUZZ_V1_READ_STATE_SIGNAL_ENABLED` is set.
pub const READ_STATE_SIGNAL_EXTENSION: &str = "buzz-v1-read-state-signal";

/// Narrow versioned router; unknown accessory paths never return SPA HTML.
pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/me/sidebar", get(handlers::sidebar))
        .route("/me/activity", get(activity::activity))
        .route("/me/mentions", get(activity::mentions))
        .route("/me/read-state", post(handlers::write))
        .fallback(|| async { auth::Error::new(axum::http::StatusCode::NOT_FOUND, "not_found") })
        .with_state(state)
}

#[cfg(test)]
mod postgres_tests;
