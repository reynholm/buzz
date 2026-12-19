//! Private accessory API. Conversation authority remains signed Nostr events.

mod activity;
mod auth;
mod handlers;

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
