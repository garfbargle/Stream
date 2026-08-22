//! Command/event bridge between the webview UI and `stream-clientcore`.
//!
//! Video path: `SessionIo` video receiver → binary `tauri::ipc::Channel` → JS
//! `VideoDecoder` (WebCodecs, hardware-backed) → canvas. Input path: DOM
//! events → `send_input` command → Input channel (never behind video). Frame
//! acks flow back via `ack_decoded` / `ack_presented`, closing the
//! interaction-latency loop.

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use stream_clientcore::{Client, ClientCommand, ClientConfig, ClientEvent, CursorOut, SessionControl, SessionIo, VideoFrameOut};
use stream_protocol::input::{InputEvent, Modifiers, MouseButton, TouchPhase};
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{AppHandle, Emitter, State};
use tokio::sync::mpsc;

#[derive(Default)]
pub struct AppState {
    client: Mutex<Option<Arc<Client>>>,
    commands: Mutex<Option<mpsc::Sender<ClientCommand>>>,
    /// Session delivered by the core, waiting for the UI to open its stream.
    pending_io: Arc<Mutex<Option<SessionIo>>>,
    /// Active session control surface.
    session: Mutex<Option<SessionControl>>,
}

fn api_base() -> String {
    std::env::var("STREAM_API").unwrap_or_else(|_| "http://127.0.0.1:8080".into())
}

fn device_name() -> String {
    std::env::var("STREAM_DEVICE_NAME")
        .ok()
        .or_else(|| std::env::var("HOSTNAME").ok())
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().trim_end_matches(".local").to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "Desktop".into())
}

#[derive(Serialize, Clone)]
pub struct UiEvent {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}
impl UiEvent {
    fn simple(kind: &str, text: &str) -> Self {
        Self { kind: kind.into(), text: Some(text.into()), data: None }
    }
    fn json(kind: &str, data: serde_json::Value) -> Self {
        Self { kind: kind.into(), text: None, data: Some(data) }
    }
}

/// Start the client core; events reach the UI as the `client-event` event.
#[tauri::command]
pub async fn start(app: AppHandle, state: State<'_, AppState>) -> Result<String, String> {
    if let Some(c) = state.client.lock().clone() {
        return Ok(c.device_id().to_hex());
    }
    let dirs = directories::ProjectDirs::from("com", "stream", "client").ok_or("no data dir")?;
    let config = ClientConfig { api_base: api_base(), device_name: device_name(), data_dir: dirs.data_local_dir().to_path_buf(), bind: ClientConfig::default_bind(), allow_direct: true, stun_servers: ClientConfig::default_stun_servers() };
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    let client = Client::new(config, ev_tx).map_err(|e| e.to_string())?;
    let (cmd_tx, cmd_rx) = mpsc::channel(16);
    *state.client.lock() = Some(client.clone());
    *state.commands.lock() = Some(cmd_tx);
    let id = client.device_id().to_hex();
    tokio::spawn(client.clone().run(cmd_rx));
    let pending = state.pending_io.clone();
    tokio::spawn(async move {
        while let Some(ev) = ev_rx.recv().await {
            let ui = match ev {
                ClientEvent::SessionReady { device_id, io } => {
                    *pending.lock() = Some(io);
                    UiEvent::simple("session-ready", &device_id)
                }
                ClientEvent::Computers(list) => UiEvent::json("computers", serde_json::to_value(&list).unwrap_or_default()),
                ClientEvent::Registered { device_id } => UiEvent::simple("registered", &device_id.to_hex()),
                ClientEvent::Paired { host } => UiEvent::simple("paired", &host.name),
                ClientEvent::PairingFailed(e) => UiEvent::simple("pairing-failed", &e),
                // The desktop client has no enrollment UI yet; surface the
                // events rather than drop them, so the flow is visible if it
                // is ever driven from here.
                ClientEvent::EnrollmentOpened { enroll_id, code, install, expires_in_secs } => UiEvent::json(
                    "enrollment-opened",
                    serde_json::json!({
                        "enroll_id": enroll_id, "code": code,
                        "install": {"unix": install.unix, "windows": install.windows},
                        "expires": expires_in_secs,
                    }),
                ),
                ClientEvent::EnrollmentClaimed { name, platform } => {
                    UiEvent::json("enrollment-claimed", serde_json::json!({"name": name, "platform": platform}))
                }
                ClientEvent::EnrollmentFailed(e) => UiEvent::simple("enrollment-failed", &e),
                ClientEvent::SessionState { device_id, state } => {
                    UiEvent::json("session-state", serde_json::json!({"device_id": device_id, "state": state}))
                }
                ClientEvent::SessionEnded { device_id, reason } => {
                    UiEvent::json("session-ended", serde_json::json!({"device_id": device_id, "reason": reason}))
                }
                ClientEvent::Error(e) => UiEvent::simple("error", &e),
            };
            let _ = app.emit("client-event", ui);
        }
    });
    Ok(id)
}

async fn send_cmd(state: &State<'_, AppState>, cmd: ClientCommand) -> Result<(), String> {
    let tx = state.commands.lock().clone().ok_or("not started")?;
    tx.send(cmd).await.map_err(|_| "client stopped".to_string())
}

#[tauri::command]
pub async fn pair(state: State<'_, AppState>, code: String) -> Result<(), String> {
    send_cmd(&state, ClientCommand::Pair { code }).await
}

#[tauri::command]
pub async fn connect(state: State<'_, AppState>, device_id: String, max_width: u16, max_height: u16) -> Result<(), String> {
    send_cmd(&state, ClientCommand::Connect { device_id, max_width, max_height }).await
}

#[tauri::command]
pub async fn forget(state: State<'_, AppState>, device_id: String) -> Result<(), String> {
    send_cmd(&state, ClientCommand::Forget { device_id }).await
}

#[tauri::command]
pub async fn refresh(state: State<'_, AppState>) -> Result<(), String> {
    send_cmd(&state, ClientCommand::RefreshComputers).await
}

/// Video message framing on the binary channel:
/// `[kind: u8][frame_id: u32][echo: u32][keyframe: u8][w: u16][h: u16][payload…]` LE.
/// kind 0 = config (payload = avcC extradata), 1 = frame, 2 = reset.
fn frame_msg(kind: u8, frame_id: u32, echo: u32, keyframe: bool, w: u16, h: u16, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(14 + payload.len());
    v.push(kind);
    v.extend_from_slice(&frame_id.to_le_bytes());
    v.extend_from_slice(&echo.to_le_bytes());
    v.push(keyframe as u8);
    v.extend_from_slice(&w.to_le_bytes());
    v.extend_from_slice(&h.to_le_bytes());
    v.extend_from_slice(payload);
    v
}

/// Claim the pending session and pump video/cursor into the UI's channels.
#[tauri::command]
pub async fn open_session_stream(
    state: State<'_, AppState>,
    video: Channel<InvokeResponseBody>,
    cursor: Channel<serde_json::Value>,
) -> Result<(), String> {
    let io = state.pending_io.lock().take().ok_or("no pending session")?;
    let (mut video_rx, mut cursor_rx, control) = io.split();
    *state.session.lock() = Some(control);
    tokio::spawn(async move {
        while let Some(f) = video_rx.recv().await {
            let msg = match f {
                VideoFrameOut::Config { width, height, extradata, .. } => frame_msg(0, 0, 0, false, width, height, &extradata),
                VideoFrameOut::Frame { frame_id, keyframe, data, echo, width, height } => {
                    frame_msg(1, frame_id, echo, keyframe, width, height, &data)
                }
                VideoFrameOut::Reset => frame_msg(2, 0, 0, false, 0, 0, &[]),
            };
            if video.send(InvokeResponseBody::Raw(msg)).is_err() {
                return;
            }
        }
    });
    tokio::spawn(async move {
        while let Some(c) = cursor_rx.recv().await {
            let msg = match c {
                CursorOut::Position { x_norm, y_norm, visible, shape_id } => {
                    serde_json::json!({"kind": "pos", "x": x_norm, "y": y_norm, "visible": visible, "shape": shape_id})
                }
                CursorOut::Shape { id, width, height, hotspot_x, hotspot_y, rgba } => {
                    use base64::Engine;
                    serde_json::json!({
                        "kind": "shape", "id": id, "w": width, "h": height,
                        "hx": hotspot_x, "hy": hotspot_y,
                        "rgba": base64::engine::general_purpose::STANDARD.encode(rgba),
                    })
                }
            };
            if cursor.send(msg).is_err() {
                return;
            }
        }
    });
    Ok(())
}

fn with_session<T>(state: &State<'_, AppState>, f: impl FnOnce(&SessionControl) -> T) -> Result<T, String> {
    let g = state.session.lock();
    let s = g.as_ref().ok_or("no session")?;
    Ok(f(s))
}

/// Input events arrive pre-translated by the UI (HID usage codes from
/// `KeyboardEvent.code` via the shared table exposed in `ui/keymap.js`,
/// normalized coordinates from the canvas).
#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum UiInput {
    Move { x: u16, y: u16 },
    Rel { dx: i16, dy: i16 },
    Button { button: u8, down: bool },
    Wheel { dx: i16, dy: i16, precise: bool },
    Key { code: u16, down: bool, repeat: bool, mods: u8 },
    Text { text: String },
    Touch { id: u8, phase: u8, x: u16, y: u16 },
    ReleaseAll,
}

#[tauri::command]
pub fn send_input(state: State<'_, AppState>, ev: UiInput) -> Result<u32, String> {
    let event = match ev {
        UiInput::Move { x, y } => InputEvent::MouseMove { x, y },
        UiInput::Rel { dx, dy } => InputEvent::MouseRel { dx, dy },
        UiInput::Button { button, down } => InputEvent::MouseButton {
            button: MouseButton::from_u8(button).ok_or("bad button")?,
            down,
        },
        UiInput::Wheel { dx, dy, precise } => InputEvent::Wheel { dx, dy, precise },
        UiInput::Key { code, down, repeat, mods } => InputEvent::Key { code, down, repeat, mods: Modifiers(mods) },
        UiInput::Text { text } => InputEvent::Text { text },
        UiInput::Touch { id, phase, x, y } => InputEvent::Touch {
            id,
            phase: TouchPhase::from_u8(phase).ok_or("bad phase")?,
            x,
            y,
            pressure: 128,
        },
        UiInput::ReleaseAll => InputEvent::ReleaseAll,
    };
    with_session(&state, |s| s.send_input(event))
}

#[tauri::command]
pub fn ack_decoded(state: State<'_, AppState>, frame_id: u32, queue: u8, decode_us: u32) -> Result<(), String> {
    with_session(&state, |s| s.ack_decoded(frame_id, queue, decode_us))
}

#[tauri::command]
pub fn ack_presented(state: State<'_, AppState>, frame_id: u32, echo: u32) -> Result<(), String> {
    with_session(&state, |s| s.ack_presented(frame_id, echo))
}

#[tauri::command]
pub fn request_repair(state: State<'_, AppState>, last_good: u32) -> Result<(), String> {
    with_session(&state, |s| s.request_repair(last_good))
}

#[tauri::command]
pub fn session_resize(state: State<'_, AppState>, max_width: u16, max_height: u16) -> Result<(), String> {
    with_session(&state, |s| s.resize(max_width, max_height))
}

#[tauri::command]
pub fn switch_display(state: State<'_, AppState>, surface_id: u64) -> Result<(), String> {
    with_session(&state, |s| s.switch_display(surface_id))
}

#[tauri::command]
pub fn session_stats(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    with_session(&state, |s| serde_json::to_value(s.stats()).unwrap_or_default())
}

#[tauri::command]
pub fn send_clipboard(state: State<'_, AppState>, text: String) -> Result<(), String> {
    let client = state.client.lock().clone().ok_or("not started")?;
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    with_session(&state, |s| s.send_clipboard_text(text, client.device_id(), seq))
}

#[tauri::command]
pub fn disconnect(state: State<'_, AppState>, reason: Option<String>) -> Result<(), String> {
    let s = state.session.lock().take().ok_or("no session")?;
    s.disconnect(reason.as_deref().unwrap_or("user disconnected"));
    Ok(())
}
