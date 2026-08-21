//! Pairing: code issuance, single-use claim, and the opaque message mailbox.
//!
//! The service never sees identities or the PAKE key. It relays `PairMsg`
//! bytes verbatim and only decodes the enum tag to learn when the transaction
//! finished, so it can record `(client, host)` and destroy the session.

use crate::auth::{authenticate, Device};
use crate::error::{ApiError, ApiResult};
use crate::state::{AppState, Mailbox};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::response::Response;
use axum::Json;
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use std::sync::Arc;
use std::time::Instant;
use stream_pairing::{ClaimError, PairMsg, PairingCode};
use stream_svc::{PairClaimReply, PairClaimRequest, PairStartReply, PeerSummary};
use tokio::sync::broadcast;

pub async fn start(State(state): State<Arc<AppState>>, device: Device) -> ApiResult<Json<PairStartReply>> {
    let rec = state.device(&device.hex).ok_or_else(|| ApiError::bad_request("register before pairing"))?;
    let (code, sid) = state.pairing.start(device.id, Instant::now());
    let session_id = hex16(&sid);
    let mailbox = Arc::new(Mailbox::new(Some(device.hex.clone()), None));
    // Replace any previous mailbox for this host (a new code voids the old one).
    state.mailboxes.retain(|_, m| m.host_device.lock().as_deref() != Some(device.hex.as_str()));
    state.mailboxes.insert(session_id.clone(), mailbox);
    let _ = rec;
    Ok(Json(PairStartReply {
        session_id,
        code: code.as_str().to_string(),
        expires_in_secs: stream_pairing::registry::CODE_TTL.as_secs(),
    }))
}

pub async fn claim(
    State(state): State<Arc<AppState>>,
    device: Device,
    Json(req): Json<PairClaimRequest>,
) -> ApiResult<Json<PairClaimReply>> {
    let code = PairingCode::parse(&req.code).ok_or_else(|| ApiError::bad_request("codes are six digits"))?;
    let session = match state.pairing.claim(&code, device.id, Instant::now()) {
        Ok(s) => s,
        // `WrongFlow` = the digits matched an enrollment code, which is not a
        // client's to claim. Reported as unknown so probing reveals nothing.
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
        .ok_or_else(|| ApiError::not_found("pairing session is gone"))?
        .clone();
    *mailbox.client_device.lock() = Some(device.hex.clone());
    let host_hex = session.host().expect("a claimed host code has a host").to_hex();
    let host_rec = state.device(&host_hex);
    Ok(Json(PairClaimReply {
        session_id,
        host: PeerSummary {
            device_id: host_hex.clone(),
            name: host_rec.as_ref().map(|d| d.name.clone()).unwrap_or_else(|| "Computer".into()),
            platform: host_rec.map(|d| d.platform).unwrap_or_default(),
        },
    }))
}

#[derive(Deserialize)]
pub struct RoleQuery {
    role: String,
}

pub async fn ws(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Query(q): Query<RoleQuery>,
    headers: axum::http::HeaderMap,
    upgrade: WebSocketUpgrade,
) -> ApiResult<Response> {
    let header = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| ApiError::unauthorized("missing Authorization header"))?;
    let device = authenticate(header, &state)?;
    let is_host = match q.role.as_str() {
        "host" => true,
        "client" => false,
        _ => return Err(ApiError::bad_request("role must be host or client")),
    };
    let mailbox = state
        .mailboxes
        .get(&session_id)
        .ok_or_else(|| ApiError::not_found("no such pairing session"))?
        .clone();
    // Only the two devices this session belongs to may attach, each in its own
    // role. A role whose device is not yet known authorizes nobody.
    if !mailbox.authorizes(&device.hex, is_host) {
        return Err(ApiError::forbidden("not a participant in this pairing"));
    }
    Ok(upgrade.on_upgrade(move |socket| pump(socket, state, session_id, mailbox, is_host)))
}

/// Relay bytes between the two roles; watch only for terminal tags.
async fn pump(socket: WebSocket, state: Arc<AppState>, session_id: String, mailbox: Arc<Mailbox>, is_host: bool) {
    let (mut sink, mut stream) = socket.split();
    // Inbound from this role goes to the *other* role's channel. Subscribe
    // before draining what was held for us, so a frame arriving in between
    // goes through the channel rather than into a buffer nobody reads again.
    let (out_tx, inbound_of_peer, my_pending, peer_pending) = if is_host {
        (mailbox.client_tx.clone(), mailbox.host_tx.subscribe(), &mailbox.host_pending, &mailbox.client_pending)
    } else {
        (mailbox.host_tx.clone(), mailbox.client_tx.subscribe(), &mailbox.client_pending, &mailbox.host_pending)
    };
    let mut inbound_of_peer = inbound_of_peer;

    // Whatever the peer sent before this role attached. Taken into a local
    // first: a guard in the `for` expression would be held across every await
    // in the loop body.
    let held: Vec<Vec<u8>> = std::mem::take(&mut *my_pending.lock());
    for bytes in held {
        if sink.send(Message::Binary(bytes.into())).await.is_err() {
            return;
        }
    }

    // `broadcast::send` fails exactly when the peer has no socket attached,
    // which is the signal to hold the frame rather than drop it.
    let relay = |bytes: Vec<u8>| {
        if let Err(broadcast::error::SendError(bytes)) = out_tx.send(bytes) {
            peer_pending.lock().push(bytes);
        }
    };

    loop {
        tokio::select! {
            msg = stream.next() => match msg {
                Some(Ok(Message::Binary(b))) => {
                    // Peek only at the tag: Done/Abort end the transaction.
                    match PairMsg::decode(&b) {
                        Ok(PairMsg::Done) => {
                            if is_host { *mailbox.host_done.lock() = true } else { *mailbox.client_done.lock() = true }
                            relay(b.to_vec());
                            if *mailbox.host_done.lock() && *mailbox.client_done.lock() {
                                // Both ends are known by now: each had to
                                // authenticate as its role to get this far.
                                let client = mailbox.client_device.lock().clone();
                                let host = mailbox.host_device.lock().clone();
                                if let (Some(client), Some(host)) = (client, host) {
                                    state.add_pairing(client, host);
                                }
                                finish(&state, &session_id);
                                break;
                            }
                        }
                        Ok(PairMsg::Abort { .. }) => {
                            relay(b.to_vec());
                            finish(&state, &session_id);
                            break;
                        }
                        _ => relay(b.to_vec()),
                    }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                _ => {}
            },
            peer = inbound_of_peer.recv() => match peer {
                Ok(bytes) => {
                    if sink.send(Message::Binary(bytes.into())).await.is_err() { break; }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            },
        }
    }
    let _ = sink.send(Message::Close(None)).await;
}

pub async fn cancel(State(state): State<Arc<AppState>>, device: Device, Path(session_id): Path<String>) -> ApiResult<axum::http::StatusCode> {
    if let Some(m) = state.mailboxes.get(&session_id) {
        if !m.authorizes(&device.hex, true) {
            return Err(ApiError::forbidden("not your pairing session"));
        }
    }
    state.pairing.cancel_for_initiator(device.id);
    finish(&state, &session_id);
    Ok(axum::http::StatusCode::NO_CONTENT)
}

pub(crate) fn finish(state: &AppState, session_id: &str) {
    if let Some(bytes) = from_hex16(session_id) {
        state.pairing.finish(bytes);
    }
    state.mailboxes.remove(session_id);
}

pub(crate) fn hex16(b: &[u8; 16]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub(crate) fn from_hex16(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}
