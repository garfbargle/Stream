//! One xdg-desktop-portal session, shared by capture, input and clipboard.
//!
//! The portal is the only sanctioned way to capture a Wayland screen, and the
//! only way to inject input into one without root. Both live on the *same*
//! session handle: `RemoteDesktop.CreateSession`, then `ScreenCast.SelectSources`
//! and `RemoteDesktop.SelectDevices` against it, then a single
//! `RemoteDesktop.Start` that raises one consent dialog and returns both the
//! PipeWire streams and the granted device types.
//!
//! One dialog matters more than it sounds. With `PersistMode::ExplicitlyRevoked`
//! the portal hands back a restore token, and a host that saved that token
//! starts silently from then on. That is what lets a host survive a reboot
//! with nobody sitting at its keyboard — the Linux equivalent of granting
//! Screen Recording once on macOS.
//!
//! Portal calls are async (zbus) while `Capturer`/`Injector` are sync, so the
//! session lives on its own thread with a current-thread Tokio runtime, driven
//! by commands. Input is *posted*, never awaited: a D-Bus round trip must not
//! appear in `Injector::inject`, which sits on the session's input path
//! (docs/streaming.md — input never waits behind anything).
//!
//! The session is deliberately never torn down while the host runs. Closing it
//! between client connections would buy nothing — the restore token already
//! makes a restart silent — and on some compositors each `Start` shows a
//! "screen is being shared" notification, so churning the session is worse
//! than holding it. It dies with the D-Bus connection at process exit.
//!
//! There is deliberately no watcher on the session's `Closed` signal. ashpd's
//! `Session` is not clonable, so a watcher would have to own the session the
//! command loop needs; and the signal is redundant anyway — when the user hits
//! "Stop sharing" the PipeWire stream ends, which the capture side already
//! reports as `TargetGone`.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::mpsc as stdmpsc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use ashpd::desktop::clipboard::{Clipboard as ClipboardPortal, RequestClipboardOptions, SetSelectionOptions};
use ashpd::desktop::remote_desktop::{Axis, DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions};
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{CreateSessionOptions, PersistMode, Session};
use parking_lot::Mutex;

use crate::{CaptureError, Result};

/// How long a portal round trip may take before we call it a failure. The
/// first `Start` can legitimately block on a human clicking a picker, so it
/// gets its own, much longer budget.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);
const CONSENT_TIMEOUT: Duration = Duration::from_secs(180);

pub(crate) const MIME_TEXT: &str = "text/plain;charset=utf-8";
pub(crate) const MIME_PNG: &str = "image/png";

/// What the portal granted us.
#[derive(Debug, Clone)]
pub(crate) struct SessionInfo {
    pub streams: Vec<StreamInfo>,
    pub keyboard: bool,
    pub pointer: bool,
    pub touch: bool,
    pub clipboard: bool,
    /// False when the compositor offers ScreenCast but no RemoteDesktop, in
    /// which case injection falls back to XTest or uinput.
    pub input_via_portal: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct StreamInfo {
    pub node_id: u32,
    /// Position in the compositor's logical desktop, if the portal said.
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub is_monitor: bool,
}

/// Pointer/keyboard notifications in portal terms. Translation from the wire
/// protocol's HID usages happens in `input.rs`; this module only speaks D-Bus.
#[derive(Debug)]
pub(crate) enum InputCmd {
    /// Relative pointer motion, logical pixels.
    MotionRel { dx: f64, dy: f64 },
    /// Absolute position within a stream, in that stream's pixel coordinates.
    MotionAbs { node_id: u32, x: f64, y: f64 },
    /// evdev `BTN_*` code.
    Button { button: i32, down: bool },
    /// Continuous scroll, logical pixels.
    Axis { dx: f64, dy: f64 },
    /// Detented scroll, whole steps.
    AxisDiscrete { axis: Axis, steps: i32 },
    /// evdev `KEY_*` code.
    Key { keycode: i32, down: bool },
    /// X keysym, for committed text that no physical key maps to.
    Keysym { keysym: i32, down: bool },
    TouchDown { node_id: u32, slot: u32, x: f64, y: f64 },
    TouchMotion { node_id: u32, slot: u32, x: f64, y: f64 },
    TouchUp { slot: u32 },
}

enum Cmd {
    /// Create (or reuse) the session. Blocks the caller until the portal
    /// answers, which may include a consent dialog.
    Ensure(stdmpsc::Sender<Result<Arc<SessionInfo>>>),
    /// A fresh PipeWire remote fd for a capture start.
    OpenPipewire(stdmpsc::Sender<Result<OwnedFd>>),
    Input(InputCmd),
    ClipboardRead(stdmpsc::Sender<Result<Option<Vec<u8>>>>, &'static str),
    ClipboardOffer(&'static str),
}

/// Clipboard contents we have offered to the desktop, kept so the portal's
/// `SelectionTransfer` pump can answer a paste whenever it is asked.
pub(crate) type Offered = Arc<Mutex<HashMap<&'static str, Vec<u8>>>>;

pub(crate) struct Portal {
    tx: tokio::sync::mpsc::UnboundedSender<Cmd>,
    offered: Offered,
    /// Bumped whenever the desktop selection changes owner, so the session
    /// driver can poll a counter instead of the clipboard itself.
    clipboard_changes: Arc<AtomicU64>,
}

static PORTAL: OnceLock<Arc<Portal>> = OnceLock::new();

/// The process-wide portal session. Capture and injection must share one:
/// two sessions would mean two consent dialogs and, worse, absolute pointer
/// coordinates addressed at a stream the capturer is not reading.
pub(crate) fn portal() -> Arc<Portal> {
    PORTAL
        .get_or_init(|| {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let offered: Offered = Arc::new(Mutex::new(HashMap::new()));
            let clipboard_changes = Arc::new(AtomicU64::new(0));
            let thread_offered = offered.clone();
            let thread_changes = clipboard_changes.clone();
            std::thread::Builder::new()
                .name("stream-portal".into())
                .spawn(move || run(rx, thread_offered, thread_changes))
                .expect("spawn portal thread");
            Arc::new(Portal { tx, offered, clipboard_changes })
        })
        .clone()
}

impl Portal {
    /// Start the session if it is not running, and describe what we got.
    pub fn ensure(&self) -> Result<Arc<SessionInfo>> {
        let (tx, rx) = stdmpsc::channel();
        self.tx.send(Cmd::Ensure(tx)).map_err(|_| dead())?;
        // The consent budget, not the call budget: a human may be looking at
        // a picker dialog.
        rx.recv_timeout(CONSENT_TIMEOUT).map_err(|_| CaptureError::Platform("portal did not answer".into()))?
    }

    /// A PipeWire remote fd for the running session.
    pub fn open_pipewire(&self) -> Result<OwnedFd> {
        let (tx, rx) = stdmpsc::channel();
        self.tx.send(Cmd::OpenPipewire(tx)).map_err(|_| dead())?;
        rx.recv_timeout(CALL_TIMEOUT).map_err(|_| CaptureError::Platform("portal did not answer".into()))?
    }

    /// Post an input event. Never blocks and never waits for D-Bus.
    pub fn post_input(&self, cmd: InputCmd) {
        let _ = self.tx.send(Cmd::Input(cmd));
    }

    pub fn read_clipboard(&self, mime: &'static str) -> Result<Option<Vec<u8>>> {
        let (tx, rx) = stdmpsc::channel();
        self.tx.send(Cmd::ClipboardRead(tx, mime)).map_err(|_| dead())?;
        rx.recv_timeout(CALL_TIMEOUT).map_err(|_| CaptureError::Platform("portal did not answer".into()))?
    }

    /// Publish `bytes` as the desktop selection for `mime`. The bytes are
    /// cached here and handed over when the portal asks for them.
    pub fn offer_clipboard(&self, mime: &'static str, bytes: Vec<u8>) {
        self.offered.lock().insert(mime, bytes);
        let _ = self.tx.send(Cmd::ClipboardOffer(mime));
    }

    pub fn clipboard_change_count(&self) -> u64 {
        self.clipboard_changes.load(Ordering::Relaxed)
    }
}

/// Whether a previous session left a restore token, i.e. whether starting
/// capture will be silent rather than raising a consent dialog.
pub(crate) fn has_restore_token() -> bool {
    load_token().is_some()
}

fn dead() -> CaptureError {
    CaptureError::Platform("portal thread is gone".into())
}

/// Where the restore token lives. Same convention as the rest of the host
/// (`directories::ProjectDirs::from("com", "stream", "host")`).
fn token_path() -> Option<PathBuf> {
    let dirs = directories::ProjectDirs::from("com", "stream", "host")?;
    Some(dirs.data_local_dir().join("portal-restore-token"))
}

fn load_token() -> Option<String> {
    let s = std::fs::read_to_string(token_path()?).ok()?;
    let s = s.trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn save_token(token: &str) {
    let Some(p) = token_path() else { return };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = std::fs::write(&p, token) {
        tracing::warn!("could not persist portal restore token: {e}");
    }
}

/// A token the portal rejects is worse than no token: it makes every later
/// start fail the same way. Drop it so the next attempt is a clean prompt.
fn clear_token() {
    if let Some(p) = token_path() {
        let _ = std::fs::remove_file(p);
    }
}

/// The live session, in whichever of the two shapes the desktop supports.
enum LiveSession {
    /// ScreenCast + RemoteDesktop on one handle: capture and input.
    Combined { rd: RemoteDesktop, session: Session<RemoteDesktop> },
    /// ScreenCast only, on desktops with no RemoteDesktop backend.
    Cast { session: Session<Screencast> },
}

struct Live {
    sc: Screencast,
    session: LiveSession,
    info: Arc<SessionInfo>,
}

fn run(mut rx: tokio::sync::mpsc::UnboundedReceiver<Cmd>, offered: Offered, changes: Arc<AtomicU64>) {
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!("portal runtime: {e}");
            return;
        }
    };
    rt.block_on(async move {
        let mut live: Option<Live> = None;
        while let Some(cmd) = rx.recv().await {
            match cmd {
                Cmd::Ensure(reply) => {
                    if let Some(l) = &live {
                        let _ = reply.send(Ok(l.info.clone()));
                        continue;
                    }
                    match start_session(&offered, &changes).await {
                        Ok(l) => {
                            let _ = reply.send(Ok(l.info.clone()));
                            live = Some(l);
                        }
                        Err(e) => {
                            let _ = reply.send(Err(e));
                        }
                    }
                }
                Cmd::OpenPipewire(reply) => {
                    let msg = match &live {
                        None => Err(CaptureError::Platform("no portal session".into())),
                        Some(l) => {
                            let r = match &l.session {
                                LiveSession::Combined { session, .. } => {
                                    l.sc.open_pipe_wire_remote(session, Default::default()).await
                                }
                                LiveSession::Cast { session } => l.sc.open_pipe_wire_remote(session, Default::default()).await,
                            };
                            r.map_err(|e| CaptureError::Platform(format!("OpenPipeWireRemote: {e}")))
                        }
                    };
                    let _ = reply.send(msg);
                }
                Cmd::Input(ev) => {
                    if let Some(Live { session: LiveSession::Combined { rd, session }, .. }) = &live {
                        if let Err(e) = notify(rd, session, ev).await {
                            // A dead session shows up here first. Log rather
                            // than tear down: the capture side sees the stream
                            // end and drives the restart.
                            tracing::debug!("portal input: {e}");
                        }
                    }
                }
                Cmd::ClipboardRead(reply, mime) => {
                    let _ = reply.send(clipboard_read(live.as_ref(), mime).await);
                }
                Cmd::ClipboardOffer(mime) => {
                    if let Err(e) = clipboard_offer(live.as_ref(), mime).await {
                        tracing::debug!("portal clipboard offer: {e}");
                    }
                }
            }
        }
    });
}

/// Create the session, select sources and devices, and start it.
async fn start_session(offered: &Offered, changes: &Arc<AtomicU64>) -> Result<Live> {
    let token = load_token();

    // Prefer the combined session. `RemoteDesktop::new()` failing means this
    // desktop has no remote-control backend at all, which is a real and
    // supported configuration (bare wlroots compositors, some kiosk setups):
    // capture still works and injection falls back to XTest/uinput.
    let combined = match RemoteDesktop::new().await {
        Ok(rd) => Some(rd),
        Err(e) => {
            tracing::info!("no RemoteDesktop portal ({e}); capture only, input falls back to XTest/uinput");
            None
        }
    };

    match combined {
        Some(rd) => {
            let sc = screencast().await?;
            match start_combined(sc, rd, token.as_deref(), offered, changes).await {
                Ok(live) => Ok(live),
                // A stale restore token is the one failure worth a retry: the
                // compositor rejects it outright and a second attempt simply
                // prompts.
                Err(e) if token.is_some() => {
                    tracing::warn!("portal start failed with a saved restore token ({e}); retrying with a prompt");
                    clear_token();
                    let sc = screencast().await?;
                    let rd = RemoteDesktop::new().await.map_err(|e| CaptureError::Platform(format!("RemoteDesktop: {e}")))?;
                    start_combined(sc, rd, None, offered, changes).await
                }
                Err(e) => Err(e),
            }
        }
        None => {
            let sc = screencast().await?;
            match start_cast_only(sc, token.as_deref()).await {
                Ok(live) => Ok(live),
                Err(e) if token.is_some() => {
                    tracing::warn!("portal start failed with a saved restore token ({e}); retrying with a prompt");
                    clear_token();
                    let sc = screencast().await?;
                    start_cast_only(sc, None).await
                }
                Err(e) => Err(e),
            }
        }
    }
}

async fn screencast() -> Result<Screencast> {
    Screencast::new().await.map_err(|e| CaptureError::Platform(format!("no ScreenCast portal: {e}")))
}

/// Cursor as *metadata*, never embedded: the pointer travels on its own
/// channel and is drawn by the client, so it costs no video latency. Same
/// decision as `showsCursor(false)` on macOS.
fn source_options(token: Option<&str>) -> SelectSourcesOptions {
    SelectSourcesOptions::default()
        .set_sources(SourceType::Monitor | SourceType::Window | SourceType::Virtual)
        .set_cursor_mode(CursorMode::Metadata)
        .set_multiple(false)
        .set_persist_mode(PersistMode::ExplicitlyRevoked)
        .set_restore_token(token)
}

async fn start_combined(
    sc: Screencast,
    rd: RemoteDesktop,
    token: Option<&str>,
    offered: &Offered,
    changes: &Arc<AtomicU64>,
) -> Result<Live> {
    let session = rd
        .create_session(CreateSessionOptions::default())
        .await
        .map_err(|e| CaptureError::Platform(format!("CreateSession: {e}")))?;

    sc.select_sources(&session, source_options(token))
        .await
        .map_err(|e| CaptureError::Platform(format!("SelectSources: {e}")))?
        .response()
        .map_err(|e| CaptureError::Platform(format!("SelectSources: {e}")))?;

    rd.select_devices(
        &session,
        SelectDevicesOptions::default()
            .set_devices(DeviceType::Keyboard | DeviceType::Pointer | DeviceType::Touchscreen)
            .set_persist_mode(PersistMode::ExplicitlyRevoked)
            .set_restore_token(token),
    )
    .await
    .map_err(|e| CaptureError::Platform(format!("SelectDevices: {e}")))?
    .response()
    .map_err(|e| CaptureError::Platform(format!("SelectDevices: {e}")))?;

    // Clipboard access has to be requested *before* Start, and is granted
    // (or not) as part of the same consent. Not being granted is fine —
    // `Clipboard` then reports an empty clipboard rather than pretending.
    let clip = ClipboardPortal::new().await.ok();
    if let Some(cb) = &clip {
        if let Err(e) = cb.request(&session, RequestClipboardOptions::default()).await {
            tracing::debug!("RequestClipboard: {e}");
        }
    }

    let selected = rd
        .start(&session, None, Default::default())
        .await
        .map_err(|e| CaptureError::Platform(format!("Start: {e}")))?
        .response()
        .map_err(|e| CaptureError::Platform(format!("Start: {e}")))?;

    if let Some(t) = selected.restore_token() {
        save_token(t);
    }
    let devices = selected.devices();
    let info = Arc::new(SessionInfo {
        streams: selected.streams().iter().map(stream_info).collect(),
        keyboard: devices.contains(DeviceType::Keyboard),
        pointer: devices.contains(DeviceType::Pointer),
        touch: devices.contains(DeviceType::Touchscreen),
        clipboard: selected.is_clipboard_enabled(),
        input_via_portal: devices.contains(DeviceType::Pointer) || devices.contains(DeviceType::Keyboard),
    });
    if info.streams.is_empty() {
        return Err(CaptureError::Permission("screen capture (the portal returned no streams)"));
    }
    if info.clipboard {
        spawn_selection_pump(offered.clone());
        spawn_owner_watch(changes.clone());
    }
    Ok(Live { sc, session: LiveSession::Combined { rd, session }, info })
}

async fn start_cast_only(sc: Screencast, token: Option<&str>) -> Result<Live> {
    let session = sc
        .create_session(CreateSessionOptions::default())
        .await
        .map_err(|e| CaptureError::Platform(format!("CreateSession: {e}")))?;
    sc.select_sources(&session, source_options(token))
        .await
        .map_err(|e| CaptureError::Platform(format!("SelectSources: {e}")))?
        .response()
        .map_err(|e| CaptureError::Platform(format!("SelectSources: {e}")))?;

    let streams = sc
        .start(&session, None, Default::default())
        .await
        .map_err(|e| CaptureError::Platform(format!("Start: {e}")))?
        .response()
        .map_err(|e| CaptureError::Platform(format!("Start: {e}")))?;

    if let Some(t) = streams.restore_token() {
        save_token(t);
    }
    let info = Arc::new(SessionInfo {
        streams: streams.streams().iter().map(stream_info).collect(),
        keyboard: false,
        pointer: false,
        touch: false,
        clipboard: false,
        input_via_portal: false,
    });
    if info.streams.is_empty() {
        return Err(CaptureError::Permission("screen capture (the portal returned no streams)"));
    }
    Ok(Live { sc, session: LiveSession::Cast { session }, info })
}

fn stream_info(s: &ashpd::desktop::screencast::Stream) -> StreamInfo {
    let (x, y) = s.position().unwrap_or((0, 0));
    let (w, h) = s.size().unwrap_or((0, 0));
    StreamInfo {
        node_id: s.pipe_wire_node_id(),
        x,
        y,
        width: w.max(0) as u32,
        height: h.max(0) as u32,
        is_monitor: !matches!(s.source_type(), Some(SourceType::Window)),
    }
}

async fn notify(rd: &RemoteDesktop, session: &Session<RemoteDesktop>, ev: InputCmd) -> std::result::Result<(), ashpd::Error> {
    let state = |down: bool| if down { KeyState::Pressed } else { KeyState::Released };
    match ev {
        InputCmd::MotionRel { dx, dy } => rd.notify_pointer_motion(session, dx, dy, Default::default()).await,
        InputCmd::MotionAbs { node_id, x, y } => {
            rd.notify_pointer_motion_absolute(session, node_id, x, y, Default::default()).await
        }
        InputCmd::Button { button, down } => rd.notify_pointer_button(session, button, state(down), Default::default()).await,
        InputCmd::Axis { dx, dy } => rd.notify_pointer_axis(session, dx, dy, Default::default()).await,
        InputCmd::AxisDiscrete { axis, steps } => rd.notify_pointer_axis_discrete(session, axis, steps, Default::default()).await,
        InputCmd::Key { keycode, down } => rd.notify_keyboard_keycode(session, keycode, state(down), Default::default()).await,
        InputCmd::Keysym { keysym, down } => rd.notify_keyboard_keysym(session, keysym, state(down), Default::default()).await,
        InputCmd::TouchDown { node_id, slot, x, y } => rd.notify_touch_down(session, node_id, slot, x, y, Default::default()).await,
        InputCmd::TouchMotion { node_id, slot, x, y } => {
            rd.notify_touch_motion(session, node_id, slot, x, y, Default::default()).await
        }
        InputCmd::TouchUp { slot } => rd.notify_touch_up(session, slot, Default::default()).await,
    }
}

async fn clipboard_read(live: Option<&Live>, mime: &'static str) -> Result<Option<Vec<u8>>> {
    let Some(Live { session: LiveSession::Combined { session, .. }, info, .. }) = live else {
        return Ok(None);
    };
    if !info.clipboard {
        return Ok(None);
    }
    let cb = ClipboardPortal::new().await.map_err(|e| CaptureError::Platform(format!("clipboard portal: {e}")))?;
    // No owner for that mime type is the ordinary empty-clipboard answer, not
    // an error worth propagating to the session.
    let Ok(fd) = cb.selection_read(session, mime).await else { return Ok(None) };
    let mut f = std::fs::File::from(std::os::fd::OwnedFd::from(fd));
    use std::io::Read;
    let mut buf = vec![];
    f.read_to_end(&mut buf).map_err(|e| CaptureError::Platform(e.to_string()))?;
    Ok((!buf.is_empty()).then_some(buf))
}

async fn clipboard_offer(live: Option<&Live>, mime: &'static str) -> Result<()> {
    let Some(Live { session: LiveSession::Combined { session, .. }, info, .. }) = live else {
        return Ok(());
    };
    if !info.clipboard {
        return Ok(());
    }
    let cb = ClipboardPortal::new().await.map_err(|e| CaptureError::Platform(format!("clipboard portal: {e}")))?;
    cb.set_selection(session, SetSelectionOptions::default().set_mime_types(&[mime]))
        .await
        .map_err(|e| CaptureError::Platform(format!("SetSelection: {e}")))?;
    Ok(())
}

/// Answer `SelectionTransfer` requests with whatever we last offered.
///
/// The portal does not take the bytes when the selection is set: it asks for
/// them, with a serial and a mime type, whenever something actually pastes.
/// The signal carries its own session handle, which is what lets this run as
/// an independent task instead of borrowing the command loop's session.
fn spawn_selection_pump(offered: Offered) {
    tokio::task::spawn(async move {
        let cb = match ClipboardPortal::new().await {
            Ok(cb) => cb,
            Err(e) => {
                tracing::debug!("clipboard pump: {e}");
                return;
            }
        };
        let mut stream = match cb.receive_selection_transfer::<RemoteDesktop>().await {
            Ok(s) => Box::pin(s),
            Err(e) => {
                tracing::debug!("clipboard pump: {e}");
                return;
            }
        };
        use futures::StreamExt;
        while let Some((session, mime, serial)) = stream.next().await {
            let bytes = offered.lock().iter().find(|(m, _)| **m == mime).map(|(_, v)| v.clone());
            let Some(bytes) = bytes else {
                let _ = cb.selection_write_done(&session, serial, false).await;
                continue;
            };
            let ok = match cb.selection_write(&session, serial).await {
                Ok(fd) => {
                    use std::io::Write;
                    let mut f = std::fs::File::from(std::os::fd::OwnedFd::from(fd));
                    f.write_all(&bytes).is_ok()
                }
                Err(e) => {
                    tracing::debug!("SelectionWrite: {e}");
                    false
                }
            };
            let _ = cb.selection_write_done(&session, serial, ok).await;
        }
    });
}

/// Count selection-owner changes, so `Clipboard::change_count` is a cheap read
/// rather than a round trip per poll.
fn spawn_owner_watch(changes: Arc<AtomicU64>) {
    tokio::task::spawn(async move {
        let Ok(cb) = ClipboardPortal::new().await else { return };
        let Ok(stream) = cb.receive_selection_owner_changed::<RemoteDesktop>().await else { return };
        let mut stream = Box::pin(stream);
        use futures::StreamExt;
        while let Some((_session, changed)) = stream.next().await {
            // Our own writes bump it too; the driver only needs "something
            // moved", and a spurious re-read is cheaper than a missed paste.
            let _ = changed;
            changes.fetch_add(1, Ordering::Relaxed);
        }
    });
}
