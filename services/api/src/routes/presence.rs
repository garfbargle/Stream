//! Host presence socket: online/offline state, candidate exchange, and the
//! push half of signaling (offers out, answers in).

use crate::auth::authenticate;
use crate::error::{ApiError, ApiResult};
use crate::state::{AppState, PresenceEntry};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::response::Response;
use futures::{SinkExt, StreamExt};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use stream_svc::PresenceMsg;
use tokio::sync::mpsc;

pub async fn ws(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: axum::http::HeaderMap,
    upgrade: WebSocketUpgrade,
) -> ApiResult<Response> {
    let header = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| ApiError::unauthorized("missing Authorization header"))?;
    let device = authenticate(header, &state)?;
    let rec = state.device(&device.hex).ok_or_else(|| ApiError::bad_request("register before connecting presence"))?;
    Ok(upgrade.on_upgrade(move |socket| run(socket, state, device.hex, rec.name, rec.platform, peer)))
}

async fn run(socket: WebSocket, state: Arc<AppState>, device_hex: String, name: String, platform: String, peer: SocketAddr) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::channel::<PresenceMsg>(32);
    state.presence.insert(
        device_hex.clone(),
        Arc::new(PresenceEntry {
            tx: tx.clone(),
            name,
            platform,
            caps: serde_json::Value::Null,
            candidates: Default::default(),
            remote_ip: Some(peer.ip().to_string()),
        }),
    );
    state.notify_presence();
    tracing::info!(device = %&device_hex[..8], "presence online");

    // A host that stops sending pings within 3 intervals is treated as gone.
    let mut idle = tokio::time::interval(Duration::from_secs(70));
    idle.tick().await;
    let mut alive = true;

    loop {
        tokio::select! {
            outbound = rx.recv() => match outbound {
                Some(m) => {
                    let Ok(txt) = serde_json::to_string(&m) else { continue };
                    if sink.send(Message::Text(txt.into())).await.is_err() { break; }
                }
                None => break,
            },
            inbound = stream.next() => match inbound {
                Some(Ok(Message::Text(t))) => {
                    alive = true;
                    let Ok(msg) = serde_json::from_str::<PresenceMsg>(&t) else { continue };
                    match msg {
                        PresenceMsg::Hello { name, platform, caps, candidates } => {
                            state.presence.insert(
                                device_hex.clone(),
                                Arc::new(PresenceEntry {
                                    tx: tx.clone(),
                                    name,
                                    platform,
                                    caps,
                                    candidates,
                                    remote_ip: Some(peer.ip().to_string()),
                                }),
                            );
                            state.notify_presence();
                        }
                        PresenceMsg::Ping => {
                            let _ = tx.try_send(PresenceMsg::Pong { reflexive: Some(peer.to_string()) });
                        }
                        PresenceMsg::Answer { session_id, accept, candidates } => {
                            if let Some(mut s) = state.sessions.get_mut(&session_id) {
                                if s.host == device_hex {
                                    s.accepted = Some(accept);
                                    s.host_candidates = candidates;
                                    let _ = state.session_changed.send(session_id);
                                }
                            }
                        }
                        PresenceMsg::Revoke { device_id } => {
                            state.remove_pairing(&device_id, &device_hex);
                            state.notify_presence();
                        }
                        _ => {}
                    }
                }
                Some(Ok(Message::Ping(p))) => {
                    alive = true;
                    let _ = sink.send(Message::Pong(p)).await;
                }
                Some(Ok(Message::Pong(_))) => alive = true,
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                _ => {}
            },
            _ = idle.tick() => {
                if !alive { break; }
                alive = false;
            }
        }
    }

    state.presence.remove(&device_hex);
    state.notify_presence();
    state.touch_device(&device_hex);
    tracing::info!(device = %&device_hex[..8], "presence offline");
}
