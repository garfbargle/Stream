//! Tauri desktop client shell. Thin: all session logic is in
//! `stream-clientcore`; this file adapts commands/events to the webview and
//! streams video frames to the JS decoder (WebCodecs → hardware decode) over a
//! binary Tauri channel.

mod bridge;

use bridge::AppState;
use tauri::Manager;

pub fn run() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    tauri::Builder::default()
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            bridge::start,
            bridge::pair,
            bridge::connect,
            bridge::forget,
            bridge::refresh,
            bridge::open_session_stream,
            bridge::send_input,
            bridge::ack_decoded,
            bridge::ack_presented,
            bridge::request_repair,
            bridge::session_resize,
            bridge::session_stats,
            bridge::switch_display,
            bridge::send_clipboard,
            bridge::disconnect,
        ])
        .setup(|app| {
            let _ = app.get_webview_window("main");
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running stream client");
}
