//! Signaling: a client asks to reach a paired, online host. The service issues
//! two short-lived relay grants (one per role), pushes an offer to the host's
//! presence socket, and long-polls the host's answer back to the client. It
//! never sees session keys or content.

use crate::auth::Device;
use crate::error::{ApiError, ApiResult};
use crate::state::{AppState, SignalSession};
use axum::extract::{Path, Query, State};
use axum::Json;
use base64::Engine;
use serde::Deserialize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use stream_crypto::token::{GrantRole, RelayGrant};
use stream_protocol::{DeviceId, SessionId};
use stream_svc::{
    Computer, ComputersReply, PeerSummary, PresenceMsg, RelayInfo, SessionAnswerState, SessionCreateReply, SessionCreateRequest, SessionGetReply,
};

const GRANT_TTL_SECS: u64 = 60;
const SESSION_TTL: Duration = Duration::from_secs(120);

pub fn relay_info(state: &AppState) -> RelayInfo {
    RelayInfo {
        addr: state.relay_addr.clone(),
        server_name: state.relay_server_name.clone(),
        cert_pin_der: state.relay_cert_pin_b64.clone(),
        service_public: state.identity.public().to_base64(),
    }
}

pub async fn info(State(state): State<Arc<AppState>>, _device: Device) -> Json<RelayInfo> {
    Json(relay_info(&state))
}

#[derive(Deserialize)]
pub struct WaitQuery {
    #[serde(default)]
    wait: Option<u64>,
}

pub async fn computers(State(state): State<Arc<AppState>>, device: Device, Query(q): Query<WaitQuery>) -> ApiResult<Json<ComputersReply>> {
    let initial: Vec<Computer> = state.computers_for(&device.hex);
    let Some(wait) = q.wait.filter(|w| *w > 0) else {
        return Ok(Json(ComputersReply { computers: initial }));
    };
    // Long-poll: return early when any presence changes, otherwise on timeout.
    let mut rx = state.presence_changed.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(wait.min(60));
    loop {
        let changed = tokio::time::timeout_at(deadline, rx.recv()).await;
        match changed {
            Ok(Ok(())) => {
                let now = state.computers_for(&device.hex);
                if now.iter().map(|c| (&c.device_id, c.online)).ne(initial.iter().map(|c| (&c.device_id, c.online))) {
                    return Ok(Json(ComputersReply { computers: now }));
                }
            }
            Ok(Err(_)) | Err(_) => return Ok(Json(ComputersReply { computers: state.computers_for(&device.hex) })),
        }
    }
}

pub async fn create(
    State(state): State<Arc<AppState>>,
    device: Device,
    Json(req): Json<SessionCreateRequest>,
) -> ApiResult<Json<SessionCreateReply>> {
    let host_hex = req.host;
    if !state.is_paired(&device.hex, &host_hex) {
        return Err(ApiError::forbidden("not paired with that computer"));
    }
    let host_id = DeviceId::from_hex(&host_hex).ok_or_else(|| ApiError::bad_request("bad host id"))?;
    let presence = state
        .presence
        .get(&host_hex)
        .ok_or_else(|| ApiError::conflict("that computer is offline"))?
        .clone();

    sweep_sessions(&state);
    let sid: [u8; 16] = rand::random();
    let session_id = SessionId(sid).to_hex();
    let exp = crate::state::unix_now() + GRANT_TTL_SECS;
    let client_grant = RelayGrant::issue(&state.identity, SessionId(sid), device.id, GrantRole::Client, exp);
    let host_grant = RelayGrant::issue(&state.identity, SessionId(sid), host_id, GrantRole::Host, exp);
    let b64 = |g: &RelayGrant| base64::engine::general_purpose::STANDARD.encode(g.encode());

    state.sessions.insert(
        session_id.clone(),
        SignalSession {
            id: session_id.clone(),
            client: device.hex.clone(),
            host: host_hex.clone(),
            client_candidates: req.candidates.clone(),
            host_candidates: None,
            accepted: None,
            created: Instant::now(),
        },
    );

    let client_rec = state.device(&device.hex);
    let offer = PresenceMsg::Offer {
        session_id: session_id.clone(),
        client: PeerSummary {
            device_id: device.hex.clone(),
            name: client_rec.as_ref().map(|d| d.name.clone()).unwrap_or_else(|| "Device".into()),
            platform: client_rec.map(|d| d.platform).unwrap_or_default(),
        },
        candidates: req.candidates,
        relay: Some(relay_info(&state)),
        grant: Some(b64(&host_grant)),
    };
    presence
        .tx
        .send(offer)
        .await
        .map_err(|_| ApiError::conflict("that computer just went offline"))?;

    Ok(Json(SessionCreateReply { session_id, relay: Some(relay_info(&state)), grant: Some(b64(&client_grant)) }))
}

pub async fn get(
    State(state): State<Arc<AppState>>,
    device: Device,
    Path(id): Path<String>,
    Query(q): Query<WaitQuery>,
) -> ApiResult<Json<SessionGetReply>> {
    let session = state.sessions.get(&id).map(|s| s.clone()).ok_or_else(|| ApiError::not_found("no such session"))?;
    if session.client != device.hex && session.host != device.hex {
        return Err(ApiError::forbidden("not a participant in that session"));
    }
    if let Some(reply) = answer_of(&session) {
        return Ok(Json(reply));
    }
    let Some(wait) = q.wait.filter(|w| *w > 0) else {
        return Ok(Json(SessionGetReply { state: SessionAnswerState::Pending, host_candidates: None }));
    };
    let mut rx = state.session_changed.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(wait.min(30));
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Ok(changed)) if changed == id => {
                if let Some(s) = state.sessions.get(&id) {
                    if let Some(reply) = answer_of(&s) {
                        return Ok(Json(reply));
                    }
                }
            }
            Ok(Ok(_)) => continue,
            Ok(Err(_)) | Err(_) => return Ok(Json(SessionGetReply { state: SessionAnswerState::Pending, host_candidates: None })),
        }
    }
}

fn answer_of(s: &SignalSession) -> Option<SessionGetReply> {
    match s.accepted {
        Some(true) => Some(SessionGetReply { state: SessionAnswerState::Answered, host_candidates: s.host_candidates.clone() }),
        Some(false) => Some(SessionGetReply { state: SessionAnswerState::Rejected, host_candidates: None }),
        None => None,
    }
}

fn sweep_sessions(state: &AppState) {
    state.sessions.retain(|_, s| s.created.elapsed() < SESSION_TTL);
}
