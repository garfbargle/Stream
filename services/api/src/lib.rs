//! Stream control plane: device registry, pairing mailbox, presence, and
//! signaling. One process, one JSON file, no session content ever.
//! See docs/service-api.md.
//!
//! The binary in `main.rs` is a thin CLI over this library; tests drive the
//! same `router` in-process.

pub mod auth;
pub mod error;
pub mod routes;
pub mod state;

use axum::routing::{delete, get, post};
use axum::Router;
use state::AppState;
use std::sync::Arc;

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/v1/devices/register", post(routes::devices::register))
        .route("/v1/devices/me", get(routes::devices::me).delete(routes::devices::unregister))
        .route("/v1/enroll/start", post(routes::enroll::start))
        .route("/v1/enroll/claim", post(routes::enroll::claim))
        .route("/v1/enroll/{enroll_id}", get(routes::enroll::status).delete(routes::enroll::cancel))
        .route("/v1/pair/start", post(routes::pairing::start))
        .route("/v1/pair/claim", post(routes::pairing::claim))
        .route("/v1/pair/{session_id}/ws", get(routes::pairing::ws))
        .route("/v1/pair/{session_id}", delete(routes::pairing::cancel))
        .route("/v1/presence/ws", get(routes::presence::ws))
        .route("/v1/computers", get(routes::sessions::computers))
        .route("/v1/relay/info", get(routes::sessions::info))
        .route("/v1/sessions", post(routes::sessions::create))
        .route("/v1/sessions/{id}", get(routes::sessions::get))
        .route("/healthz", get(|| async { "ok" }))
        .layer(tower_http::trace::TraceLayer::new_for_http())
        .with_state(state)
}
