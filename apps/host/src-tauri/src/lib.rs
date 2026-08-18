//! Stream Host shell: a small always-running app. Tray-first; the window
//! shows pairing codes, paired devices, permission state, and activity.
//! Autostart is registered through the OS-appropriate mechanism
//! (Launch Agent / registry Run key / .desktop autostart) via the Tauri
//! autostart plugin.

mod bridge;

use tauri::Manager;
use tauri_plugin_autostart::MacosLauncher;

pub fn run() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    tauri::Builder::default()
        .plugin(tauri_plugin_autostart::init(MacosLauncher::LaunchAgent, None))
        .manage(bridge::HostState::default())
        .invoke_handler(tauri::generate_handler![
            bridge::start,
            bridge::start_pairing,
            bridge::cancel_pairing,
            bridge::resolve_pairing,
            bridge::revoke,
            bridge::disconnect_client,
            bridge::permissions,
            bridge::request_permission,
            bridge::set_autostart,
        ])
        .setup(|app| {
            // Keep running when the window is closed (host must stay up).
            if let Some(w) = app.get_webview_window("main") {
                let handle = app.handle().clone();
                w.on_window_event(move |e| {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = e {
                        api.prevent_close();
                        if let Some(w) = handle.get_webview_window("main") {
                            let _ = w.hide();
                        }
                    }
                });
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running stream host");
}
