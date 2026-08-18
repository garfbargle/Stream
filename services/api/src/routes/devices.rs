use crate::auth::Device;
use crate::error::{ApiError, ApiResult};
use crate::state::{unix_now, AppState, DeviceRecord};
use axum::extract::State;
use axum::Json;
use std::sync::Arc;
use stream_svc::{RegisterReply, RegisterRequest};

pub async fn register(
    State(state): State<Arc<AppState>>,
    device: Device,
    Json(req): Json<RegisterRequest>,
) -> ApiResult<Json<RegisterReply>> {
    if req.name.trim().is_empty() || req.name.len() > 128 {
        return Err(ApiError::bad_request("device name must be 1–128 characters"));
    }
    let existing = state.device(&device.hex);
    state.upsert_device(DeviceRecord {
        id: device.hex.clone(),
        name: req.name,
        platform: req.platform,
        kind: req.kind,
        version: req.version,
        registered_at: existing.map(|d| d.registered_at).unwrap_or_else(unix_now),
        last_seen: unix_now(),
    });
    Ok(Json(RegisterReply { device_id: device.hex }))
}

pub async fn me(State(state): State<Arc<AppState>>, device: Device) -> ApiResult<Json<DeviceRecord>> {
    state.device(&device.hex).map(Json).ok_or_else(|| ApiError::not_found("device not registered"))
}

pub async fn unregister(State(state): State<Arc<AppState>>, device: Device) -> ApiResult<axum::http::StatusCode> {
    state.remove_device(&device.hex);
    state.presence.remove(&device.hex);
    state.notify_presence();
    Ok(axum::http::StatusCode::NO_CONTENT)
}
