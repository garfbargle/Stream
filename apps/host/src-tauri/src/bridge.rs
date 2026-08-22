//! Bridge between the host UI and `stream-hostcore`.

use parking_lot::Mutex;
use serde::Serialize;
use std::sync::Arc;
use stream_hostcore::{Host, HostCommand, HostConfig, HostEvent};
use tauri::{AppHandle, Emitter, State};
use tokio::sync::mpsc;

#[derive(Default)]
pub struct HostState {
    host: Mutex<Option<Arc<Host>>>,
    commands: Mutex<Option<mpsc::Sender<HostCommand>>>,
}

#[derive(Serialize, Clone)]
pub struct UiEvent {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

fn ev(kind: &str, text: Option<String>, data: Option<serde_json::Value>) -> UiEvent {
    UiEvent { kind: kind.into(), text, data }
}

fn api_base() -> String {
    std::env::var("STREAM_API").unwrap_or_else(|_| "http://127.0.0.1:8080".into())
}

fn device_name() -> String {
    std::env::var("STREAM_DEVICE_NAME")
        .ok()
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().trim_end_matches(".local").to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "This computer".into())
}

#[tauri::command]
pub async fn start(app: AppHandle, state: State<'_, HostState>) -> Result<String, String> {
    if let Some(h) = state.host.lock().clone() {
        return Ok(h.device_id().to_hex());
    }
    let dirs = directories::ProjectDirs::from("com", "stream", "host").ok_or("no data dir")?;
    let config = HostConfig {
        api_base: api_base(),
        device_name: device_name(),
        data_dir: dirs.data_local_dir().to_path_buf(),
        require_pairing_approval: true,
        bind: HostConfig::default_bind(),
        allow_direct: true,
        stun_servers: HostConfig::default_stun_servers(),
    };
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    let host = Host::new(config, ev_tx).map_err(|e| e.to_string())?;
    let (cmd_tx, cmd_rx) = mpsc::channel(16);
    *state.host.lock() = Some(host.clone());
    *state.commands.lock() = Some(cmd_tx);
    let id = host.device_id().to_hex();
    tokio::spawn(host.clone().run(cmd_rx));
    tokio::spawn(async move {
        while let Some(e) = ev_rx.recv().await {
            let ui = match e {
                HostEvent::Registered { device_id } => ev("registered", Some(device_id.to_hex()), None),
                HostEvent::PresenceUp => ev("presence", Some("online".into()), None),
                HostEvent::PresenceDown => ev("presence", Some("offline".into()), None),
                HostEvent::PairingCode { code, expires_in_secs } => ev(
                    "pairing-code",
                    None,
                    Some(serde_json::json!({"code": code, "expires": expires_in_secs})),
                ),
                HostEvent::PairingPrompt(p) => ev(
                    "pairing-prompt",
                    None,
                    Some(serde_json::json!({"name": p.name, "platform": p.platform, "device_id": p.device_id.to_hex()})),
                ),
                HostEvent::Paired(d) => ev("paired", Some(d.name), None),
                HostEvent::PairingFailed(r) => ev("pairing-failed", Some(r), None),
                // The tray app never claims an enrollment code — that flow
                // belongs to `stream-hostd`, which is installed headless — but
                // the event exists on the shared `Host`, so report it rather
                // than swallow it.
                HostEvent::Enrolling { name, platform } => ev(
                    "enrolling",
                    None,
                    Some(serde_json::json!({"name": name, "platform": platform})),
                ),
                HostEvent::EnrollmentFailed { message, .. } => ev("pairing-failed", Some(message), None),
                HostEvent::PairedListChanged(list) => {
                    let devices: Vec<_> = list
                        .into_iter()
                        .map(|d| {
                            serde_json::json!({
                                "device_id": d.id.to_hex(), "name": d.name, "platform": d.platform,
                                "paired_at": d.paired_at, "last_seen": d.last_seen,
                            })
                        })
                        .collect();
                    ev("devices", None, Some(serde_json::json!(devices)))
                }
                HostEvent::SessionStarted { client, name } => ev(
                    "session-started",
                    None,
                    Some(serde_json::json!({"device_id": client.to_hex(), "name": name})),
                ),
                HostEvent::SessionEnded { client, reason } => ev(
                    "session-ended",
                    None,
                    Some(serde_json::json!({"device_id": client.to_hex(), "reason": reason})),
                ),
                HostEvent::PermissionMissing { what } => ev("permission-missing", Some(what.into()), None),
                HostEvent::Error(e) => ev("error", Some(e), None),
            };
            let _ = app.emit("host-event", ui);
        }
    });
    Ok(id)
}

async fn send(state: &State<'_, HostState>, cmd: HostCommand) -> Result<(), String> {
    let tx = state.commands.lock().clone().ok_or("not started")?;
    tx.send(cmd).await.map_err(|_| "host stopped".to_string())
}

#[tauri::command]
pub async fn start_pairing(state: State<'_, HostState>) -> Result<(), String> {
    send(&state, HostCommand::StartPairing).await
}

#[tauri::command]
pub async fn cancel_pairing(state: State<'_, HostState>) -> Result<(), String> {
    send(&state, HostCommand::CancelPairing).await
}

#[tauri::command]
pub async fn resolve_pairing(state: State<'_, HostState>, approve: bool) -> Result<(), String> {
    send(&state, HostCommand::ResolvePairing { approve }).await
}

#[tauri::command]
pub async fn revoke(state: State<'_, HostState>, device_id: String) -> Result<(), String> {
    let id = stream_protocol::DeviceId::from_hex(&device_id).ok_or("bad device id")?;
    send(&state, HostCommand::Revoke(id)).await
}

#[tauri::command]
pub async fn disconnect_client(state: State<'_, HostState>, device_id: String) -> Result<(), String> {
    let id = stream_protocol::DeviceId::from_hex(&device_id).ok_or("bad device id")?;
    send(&state, HostCommand::Disconnect(id)).await
}

#[derive(Serialize)]
pub struct Permissions {
    pub screen: bool,
    pub input: bool,
    pub platform_supported: bool,
}

#[tauri::command]
pub fn permissions() -> Permissions {
    match stream_capture::host_platform() {
        Ok(p) => Permissions {
            screen: p.capturer.permission_granted(),
            input: p.injector.permission_granted(),
            platform_supported: true,
        },
        Err(_) => Permissions { screen: false, input: false, platform_supported: false },
    }
}

#[tauri::command]
pub fn request_permission(which: String) -> Result<(), String> {
    let p = stream_capture::host_platform().map_err(|e| e.to_string())?;
    match which.as_str() {
        "screen" => p.capturer.request_permission(),
        "input" => p.injector.request_permission(),
        _ => return Err("unknown permission".into()),
    }
    Ok(())
}

#[tauri::command]
pub async fn set_autostart(app: AppHandle, enabled: bool) -> Result<(), String> {
    use tauri_plugin_autostart::ManagerExt;
    let m = app.autolaunch();
    if enabled { m.enable().map_err(|e| e.to_string()) } else { m.disable().map_err(|e| e.to_string()) }
}
