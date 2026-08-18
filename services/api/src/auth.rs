//! Device authentication: `Authorization: Device <base64url(cbor(DeviceAuth))>`.
//! An Ed25519 signature over a fresh timestamp+nonce. No passwords, no bearer
//! tokens to leak — the device key *is* the credential (docs/security.md).

use crate::error::ApiError;
use crate::state::{unix_now, AppState};
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use std::sync::Arc;
use stream_crypto::token::DeviceAuth;
use stream_protocol::DeviceId;

const MAX_SKEW_SECS: u64 = 60;

/// The authenticated caller.
#[derive(Debug, Clone)]
pub struct Device {
    pub id: DeviceId,
    pub hex: String,
}

impl FromRequestParts<Arc<AppState>> for Device {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &Arc<AppState>) -> Result<Self, Self::Rejection> {
        let header = parts
            .headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| ApiError::unauthorized("missing Authorization header"))?;
        authenticate(header, state)
    }
}

/// Shared by the HTTP extractor and the WebSocket upgrade paths.
pub fn authenticate(header: &str, state: &AppState) -> Result<Device, ApiError> {
    let encoded = header
        .strip_prefix("Device ")
        .ok_or_else(|| ApiError::unauthorized("expected `Device <token>` authorization"))?;
    let auth = DeviceAuth::from_header(encoded).map_err(|_| ApiError::unauthorized("malformed device token"))?;
    let id = auth
        .verify(unix_now(), MAX_SKEW_SECS)
        .map_err(|_| ApiError::unauthorized("invalid or stale device signature"))?;
    state.check_nonce(auth.nonce)?;
    Ok(Device { hex: id.to_hex(), id })
}
