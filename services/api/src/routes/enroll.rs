//! Enrollment: the pairing flow that starts on the phone.
//!
//! The client opens an enrollment and gets back a code plus the one-line
//! command that installs a host and hands it that code. The host claims the
//! code the first time it runs, and from there both sides meet in the same
//! mailbox as the six-digit flow and run the same PAKE transaction — the roles
//! in `stream_pairing::transaction` are fixed by device kind, not by who
//! issued the code, so nothing below this module knows which flow it is in.
//!
//! What differs from `pair::claim` is who is trusted with what. Here the
//! *host* is the unknown party, and the code is the only thing vouching for
//! it; the client's own identity is already in the session. That is why the
//! code is ~50 bits rather than six digits (see `stream_pairing::EnrollCode`)
//! and why the reply's host summary is explicitly not an authorization — it is
//! self-reported registration data, shown so the waiting UI can name the
//! machine, and it is the PAKE that decides whether the pairing stands.

use crate::error::{ApiError, ApiResult};
use crate::routes::pairing::{finish, from_hex16, hex16};
use crate::state::{AppState, Mailbox};
use axum::extract::{Path, Query, State};
use axum::Json;
use serde::Deserialize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use stream_pairing::registry::SessionState;
use stream_pairing::{ClaimError, EnrollCode, Flow};
use stream_svc::{DeviceKind, EnrollClaimReply, EnrollClaimRequest, EnrollStartReply, EnrollState, EnrollStatusReply, PeerSummary};

use crate::auth::Device;

/// Client: open an enrollment. Replaces any enrollment this client already has
/// open, so the command on screen is always the only one that works.
pub async fn start(State(state): State<Arc<AppState>>, device: Device) -> ApiResult<Json<EnrollStartReply>> {
    let rec = state.device(&device.hex).ok_or_else(|| ApiError::bad_request("register before enrolling"))?;
    if rec.kind != DeviceKind::Client {
        return Err(ApiError::forbidden("only a client can enroll a computer"));
    }
    let (code, sid) = state.pairing.start_enrollment(device.id, Instant::now());
    let enroll_id = hex16(&sid);
    let mailbox = Arc::new(Mailbox::new(None, Some(device.hex.clone())));
    state.mailboxes.retain(|_, m| m.client_device.lock().as_deref() != Some(device.hex.as_str()));
    state.mailboxes.insert(enroll_id.clone(), mailbox);
    Ok(Json(EnrollStartReply {
        install: state.install_commands(code.as_str()),
        enroll_id,
        code: code.as_str().to_string(),
        expires_in_secs: stream_pairing::registry::ENROLL_TTL.as_secs(),
    }))
}

#[derive(Deserialize)]
pub struct WaitQuery {
    #[serde(default)]
    wait: Option<u32>,
}

/// Client: where is my enrollment? Long-polls up to `wait` seconds so the
/// waiting screen updates the moment the installer on the other machine claims
/// the code, rather than a poll interval later.
pub async fn status(
    State(state): State<Arc<AppState>>,
    device: Device,
    Path(enroll_id): Path<String>,
    Query(q): Query<WaitQuery>,
) -> ApiResult<Json<EnrollStatusReply>> {
    let Some(sid) = from_hex16(&enroll_id) else {
        return Err(ApiError::bad_request("bad enrollment id"));
    };
    // Subscribe before the first look, or a claim landing in between would not
    // wake the wait and the client would block for the whole window.
    let mut changed = state.enroll_changed.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(q.wait.unwrap_or(0).min(60) as u64);
    loop {
        let now = Instant::now();
        match state.pairing.get(sid, now) {
            None => return Ok(Json(EnrollStatusReply { state: EnrollState::Expired, session_id: None, host: None })),
            Some(s) => {
                if s.flow != Flow::Enrollment || s.initiator != device.id {
                    // Not this device's enrollment. Indistinguishable from an
                    // id that never existed, so probing tells an attacker
                    // nothing about other people's enrollments.
                    return Err(ApiError::not_found("no such enrollment"));
                }
                if let SessionState::Claimed { peer } = s.state {
                    let host_hex = peer.to_hex();
                    let rec = state.device(&host_hex);
                    return Ok(Json(EnrollStatusReply {
                        state: EnrollState::Claimed,
                        session_id: Some(enroll_id),
                        host: Some(PeerSummary {
                            device_id: host_hex,
                            name: rec.as_ref().map(|d| d.name.clone()).unwrap_or_else(|| "Computer".into()),
                            platform: rec.map(|d| d.platform).unwrap_or_default(),
                        }),
                    }));
                }
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(Json(EnrollStatusReply { state: EnrollState::Waiting, session_id: None, host: None }));
        }
        // Any enrollment can wake us; re-checking ours is cheap.
        let _ = tokio::time::timeout_at(deadline, changed.recv()).await;
    }
}

/// Host: claim the enrollment code the installer was given.
pub async fn claim(
    State(state): State<Arc<AppState>>,
    device: Device,
    Json(req): Json<EnrollClaimRequest>,
) -> ApiResult<Json<EnrollClaimReply>> {
    let rec = state.device(&device.hex).ok_or_else(|| ApiError::bad_request("register before claiming"))?;
    if rec.kind != DeviceKind::Host {
        return Err(ApiError::forbidden("only a host can claim an enrollment code"));
    }
    let code = EnrollCode::parse(&req.code).ok_or_else(|| ApiError::bad_request("malformed enrollment code"))?;
    let session = match state.pairing.claim_enrollment(&code, device.id, Instant::now()) {
        Ok(s) => s,
        // `WrongFlow` means the secret matched something that is not an
        // enrollment for another device — from the host's side that is simply
        // not a code it can use, and saying more would confirm it exists.
        Err(ClaimError::UnknownOrExpired) | Err(ClaimError::WrongFlow) => {
            return Err(ApiError::not_found("that code is not valid (it may have expired)"))
        }
        Err(ClaimError::AlreadyClaimed) => return Err(ApiError::conflict("that code was already used")),
        Err(ClaimError::RateLimited) => return Err(ApiError::rate_limited("too many attempts; wait a minute")),
    };
    let session_id = hex16(&session.id);
    let mailbox = state
        .mailboxes
        .get(&session_id)
        .ok_or_else(|| ApiError::not_found("enrollment is gone"))?
        .clone();
    *mailbox.host_device.lock() = Some(device.hex.clone());
    let client_hex = session.client().expect("an enrollment always has its issuing client").to_hex();
    let client_rec = state.device(&client_hex);
    state.notify_enroll(&session_id);
    Ok(Json(EnrollClaimReply {
        session_id,
        client: PeerSummary {
            device_id: client_hex,
            name: client_rec.as_ref().map(|d| d.name.clone()).unwrap_or_else(|| "Phone".into()),
            platform: client_rec.map(|d| d.platform).unwrap_or_default(),
        },
    }))
}

/// Client: drop an enrollment, voiding the command still on screen.
pub async fn cancel(State(state): State<Arc<AppState>>, device: Device, Path(enroll_id): Path<String>) -> ApiResult<axum::http::StatusCode> {
    if let Some(m) = state.mailboxes.get(&enroll_id) {
        if !m.authorizes(&device.hex, false) {
            return Err(ApiError::forbidden("not your enrollment"));
        }
    }
    if let Some(sid) = from_hex16(&enroll_id) {
        state.pairing.finish(sid);
    }
    finish(&state, &enroll_id);
    state.notify_enroll(&enroll_id);
    Ok(axum::http::StatusCode::NO_CONTENT)
}
