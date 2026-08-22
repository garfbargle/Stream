//! Host session driver: link establishment (direct vs relay race), Noise
//! responder handshake, control protocol, and the capture→encode→packetize→
//! send pipeline with freshness, acks, echo, repair, and adaptation.

use crate::host::{Host, HostEvent};
use crate::{HostError, Result};
use bytes::Bytes;
use std::sync::Arc;
use std::time::{Duration, Instant};
use stream_capture::{CaptureEvent, CaptureSession, HostPlatform, Target};
use stream_crypto::{ChannelKeys, Handshake, HandshakeRole};
use stream_pairing::PairedDevice;
use stream_protocol::codec::DesktopMode;
use stream_protocol::control::{ControlMessage, DesktopRequest, Negotiated};
use stream_protocol::cursor::CursorMessage;
use stream_protocol::diagnostics::{DiagnosticsMessage, HostStats};
use stream_protocol::input::{InputEvent, InputMessage};
use stream_protocol::video::{AckMessage, VideoControl};
use stream_protocol::{ChannelId, DeviceId, FrameId, SessionId, SurfaceId};
use stream_session::adapt::{AdaptConfig, AdaptInput, AdaptiveController};
use stream_session::clock::MonoClock;
use stream_session::echo::EchoStamper;
use stream_session::frames::FrameTracker;
use stream_session::geometry::{fit, Rect};
use stream_session::negotiate;
use stream_svc::{PresenceMsg, RelayInfo};
use stream_protocol::diagnostics::LinkKind;
use stream_transport::{Candidates, Link, LinkCandidate, PunchRole};
use stream_video::policy::{RepairAction, RepairPolicy};
use stream_video::{packetize, Encoder, EncoderSettings};
use tokio::sync::mpsc;

/// How the session driver obtains its platform backend. Defaults to the real
/// one; tests substitute a deterministic backend so the whole session stack
/// (protocol, transport, relay, crypto, pacing) runs as production code
/// without needing screen-recording permission or a GUI session.
type PlatformFactory = fn() -> stream_capture::Result<HostPlatform>;
static PLATFORM_FACTORY: std::sync::OnceLock<PlatformFactory> = std::sync::OnceLock::new();

/// Override the platform backend. Must be called before the first session.
pub fn set_platform_factory(f: PlatformFactory) {
    let _ = PLATFORM_FACTORY.set(f);
}

fn platform() -> stream_capture::Result<HostPlatform> {
    match PLATFORM_FACTORY.get() {
        Some(f) => f(),
        None => stream_capture::host_platform(),
    }
}

/// Handle to a running session; dropping does not stop it — use `close`.
pub struct SessionHandle {
    close_tx: mpsc::Sender<String>,
}
impl SessionHandle {
    pub fn close(&self, reason: &str) {
        let _ = self.close_tx.try_send(reason.to_string());
    }
}

/// Ceiling on reflexive discovery. It normally finishes in one round trip
/// (~50 ms); this only bites when a STUN server is unreachable, and both peers
/// are waiting on it, so it is deliberately far below the punch budget.
const STUN_TIMEOUT: Duration = Duration::from_millis(1500);

pub struct HostSession;

impl HostSession {
    /// Answer an offer: race direct + relay, run Noise, then serve.
    pub async fn start(
        host: Arc<Host>,
        presence_tx: mpsc::Sender<PresenceMsg>,
        session_id: String,
        client: PairedDevice,
        client_candidates: Candidates,
        relay: Option<RelayInfo>,
        grant_b64: Option<String>,
    ) -> Result<SessionHandle> {
        let sid = SessionId::from_hex(&session_id).ok_or_else(|| HostError::Other("bad session id".into()))?;
        // A relay needs both halves to be usable. Either missing means this
        // deployment has none, and the session is direct or nothing.
        let relay = match (relay, grant_b64) {
            (Some(r), Some(g)) => Some((r, stream_svc::presence::decode_grant(&g).map_err(HostError::Svc)?)),
            _ => None,
        };
        if relay.is_none() && !host.config.allow_direct {
            return Err(HostError::Other("no relay is configured and direct links are disabled".into()));
        }

        // One UDP endpoint for both punching and relay dialing. The reflexive
        // probe runs on that socket before quinn takes it, so what we advertise
        // is this socket's own NAT mapping — the address the client's packets
        // will actually arrive on. It costs one round trip to a STUN server,
        // paid before the answer goes out because the answer is what carries it.
        let (ep, reflexive) = stream_transport::endpoint::peer_endpoint_with_reflexive(
            host.config.bind,
            if host.config.allow_direct { &host.config.stun_servers } else { &[] },
            STUN_TIMEOUT,
        )
        .await?;
        if let Some(r) = &reflexive {
            tracing::debug!(addr = %r.addr, mapping = ?r.mapping, "reflexive address");
        }
        let my_candidates = if host.config.allow_direct {
            Candidates {
                addrs: stream_transport::direct::candidates_for(ep.local_addr()?),
                reflexive: reflexive.and_then(|r| r.advertisable()),
            }
        } else {
            Candidates::default()
        };

        // Answer with our candidates so the client can punch toward us.
        let _ = presence_tx
            .send(PresenceMsg::Answer { session_id: session_id.clone(), accept: true, candidates: Some(my_candidates) })
            .await;

        // Try both paths concurrently. Which one the *session* runs on is not
        // decided here: the client picks, and we adopt whichever link actually
        // delivers the first control message. Deciding on establishment order
        // instead would let the two sides keep different links.
        let (cand_tx, cand_rx) = mpsc::channel::<LinkCandidate>(2);
        if host.config.allow_direct {
            let ep = ep.clone();
            let tx = cand_tx.clone();
            tokio::spawn(async move {
                match stream_transport::direct::punch(ep, PunchRole::Host, client_candidates, Duration::from_secs(4)).await {
                    Ok(link) => {
                        let _ = tx.send(LinkCandidate { kind: LinkKind::Direct, link }).await;
                    }
                    Err(e) => tracing::debug!("direct path unavailable: {e}"),
                }
            });
        }
        if let Some((relay, grant)) = relay {
            let relay_cfg = {
                let pin = match &relay.cert_pin_der {
                    Some(b64) => Some(rustls_der(stream_svc::presence::decode_cert_pin(b64).map_err(HostError::Svc)?)),
                    None => None,
                };
                stream_transport::endpoint::relay_client_config(pin)?
            };
            let relay_addr: std::net::SocketAddr =
                relay.addr.parse().map_err(|_| HostError::Other(format!("bad relay addr {}", relay.addr)))?;
            let ep = ep.clone();
            let tx = cand_tx;
            let server_name = relay.server_name.clone();
            tokio::spawn(async move {
                let attach = stream_transport::relay::RelayAttach {
                    addr: relay_addr,
                    server_name,
                    grant,
                    peer_timeout: Duration::from_secs(15),
                };
                match stream_transport::relay::attach(&ep, relay_cfg, attach).await {
                    Ok(link) => {
                        let _ = tx.send(LinkCandidate { kind: LinkKind::Relayed, link }).await;
                    }
                    Err(e) => tracing::debug!("relay path unavailable: {e}"),
                }
            });
        } else {
            tracing::debug!("no relay configured; direct only");
            drop(cand_tx);
        }

        let (link, m1, mut handshake_rx) =
            stream_transport::adopt::adopt_by_first_message(cand_rx, ChannelId::Handshake, Duration::from_secs(20)).await?;
        tracing::debug!(link = ?link.kind(), "host adopted link");

        // Noise responder, bound to the signaling session. `m1` is the message
        // that identified this link.
        let mut hs = Handshake::new(HandshakeRole::Responder, &host.identity, Some(&client.public), sid)?;
        hs.read_message(&m1)?;
        link.send(ChannelId::Handshake, hs.write_message()?.into())?;
        let m3 = recv_timeout(&link, &mut handshake_rx, Duration::from_secs(10)).await?;
        hs.read_message(&m3)?;
        let keys = hs.finish()?; // verifies the peer static == paired identity
        link.secure(ChannelKeys::derive(&keys));

        let (close_tx, close_rx) = mpsc::channel(1);
        let client_id = client.id;
        let hostc = host.clone();
        tokio::spawn(async move {
            let reason = match drive_session(hostc.clone(), link, close_rx).await {
                Ok(reason) => reason,
                Err(e) => format!("error: {e}"),
            };
            hostc.session_ended(client_id);
            hostc.emit_event(HostEvent::SessionEnded { client: client_id, reason }).await;
        });
        Ok(SessionHandle { close_tx })
    }
}

fn rustls_der(v: Vec<u8>) -> rustls_pki_types::CertificateDer<'static> {
    rustls_pki_types::CertificateDer::from(v)
}

/// Wait for the next message on `rx`, giving up on timeout or as soon as the
/// link itself dies (a per-channel receiver stays open while the `Link` is
/// alive, so it alone would not notice a dead connection until the timeout).
async fn recv_timeout(link: &Link, rx: &mut mpsc::Receiver<Bytes>, d: Duration) -> Result<Bytes> {
    tokio::select! {
        r = tokio::time::timeout(d, rx.recv()) => r
            .map_err(|_| HostError::Other("handshake timeout".into()))?
            .ok_or_else(|| HostError::Other("link closed during handshake".into())),
        e = link.closed() => Err(HostError::Other(format!("link closed during handshake: {e}"))),
    }
}

/// Everything after authentication: negotiation + serving until close.
async fn drive_session(host: Arc<Host>, link: Arc<Link>, mut close_rx: mpsc::Receiver<String>) -> Result<String> {
    // Control is encrypted from its first byte: the handshake had its own
    // channel, so there is no plaintext-to-ciphertext transition to race.
    let mut control_rx = link
        .take_receiver(ChannelId::Control)
        .ok_or_else(|| HostError::Other("control channel taken".into()))?;
    // ---- negotiate
    let hello = stream_protocol::from_cbor::<ControlMessage>(&recv_timeout(&link, &mut control_rx, Duration::from_secs(10)).await?)?;
    let (client_caps, client_name) = match hello {
        ControlMessage::Hello { version, min_version, caps, name, .. } => {
            let v = stream_protocol::negotiate_version(min_version, version)?;
            let host_caps = Host::capabilities();
            match negotiate(v, &caps, &host_caps) {
                Some(negotiated) => {
                    let reply = ControlMessage::HelloAck { negotiated: negotiated.clone(), name: host.config.device_name.clone(), host_caps };
                    link.send(ChannelId::Control, stream_protocol::to_cbor(&reply).into())?;
                    (negotiated, name)
                }
                None => {
                    let reply = ControlMessage::Reject { reason: "no common capabilities".into() };
                    link.send(ChannelId::Control, stream_protocol::to_cbor(&reply).into())?;
                    return Ok("no common capabilities".into());
                }
            }
        }
        _ => return Ok("protocol violation: expected Hello".into()),
    };
    tracing::info!(client = %client_name, "session negotiated");

    // ---- platform
    let platform = platform()?;
    if !platform.capturer.permission_granted() {
        host.emit_event(HostEvent::PermissionMissing { what: "screen recording" }).await;
        platform.capturer.request_permission();
    }
    if !platform.injector.permission_granted() {
        host.emit_event(HostEvent::PermissionMissing { what: "accessibility" }).await;
        platform.injector.request_permission();
    }

    let mut sess = ServingState::new(host, link, platform, client_caps);
    // ---- channel receivers
    let mut input_rx = sess.link.take_receiver(ChannelId::Input).unwrap();
    let mut ack_rx = sess.link.take_receiver(ChannelId::Ack).unwrap();
    let mut clip_rx = sess.link.take_receiver(ChannelId::Clipboard).unwrap();
    let mut stats_tick = tokio::time::interval(Duration::from_millis(500));
    let mut adapt_tick = tokio::time::interval(Duration::from_millis(250));
    let mut clip_tick = tokio::time::interval(Duration::from_millis(400));
    let mut idle_keepalive = tokio::time::interval(Duration::from_secs(5));

    loop {
        tokio::select! {
            biased;
            reason = close_rx.recv() => {
                let r = reason.unwrap_or_else(|| "closed".into());
                let _ = sess.link.send(ChannelId::Control, stream_protocol::to_cbor(&ControlMessage::Close { reason: r.clone() }).into());
                sess.stop_streaming();
                sess.link.close(&r);
                return Ok(r);
            }
            _ = sess.link.closed() => {
                sess.stop_streaming();
                return Ok("link lost".into());
            }
            // Input: highest priority; drain everything queued each wakeup.
            m = input_rx.recv() => {
                let Some(m) = m else { return Ok("input channel closed".into()) };
                sess.on_input(&m);
                while let Ok(m) = input_rx.try_recv() {
                    sess.on_input(&m);
                }
            }
            m = ack_rx.recv() => {
                let Some(m) = m else { return Ok("ack channel closed".into()) };
                sess.on_ack(&m);
                while let Ok(m) = ack_rx.try_recv() {
                    sess.on_ack(&m);
                }
            }
            m = control_rx.recv() => {
                let Some(m) = m else { return Ok("control closed".into()) };
                if let Some(reason) = sess.on_control(&m).await? {
                    sess.stop_streaming();
                    sess.link.close(&reason);
                    return Ok(reason);
                }
            }
            m = clip_rx.recv() => {
                let Some(m) = m else { return Ok("clipboard closed".into()) };
                sess.on_clipboard(&m);
            }
            // Capture events arrive on a crossbeam channel; poll it.
            _ = tokio::time::sleep(Duration::from_millis(2)), if sess.capturing() => {
                sess.pump_capture();
            }
            _ = adapt_tick.tick() => sess.adapt(),
            _ = stats_tick.tick() => sess.send_stats(),
            _ = clip_tick.tick() => sess.poll_clipboard(),
            _ = idle_keepalive.tick() => sess.idle_keepalive(),
        }
    }
}

/// Mutable serving state for one session.
struct ServingState {
    host: Arc<Host>,
    link: Arc<Link>,
    platform: HostPlatform,
    negotiated: Negotiated,
    clock: MonoClock,
    // streaming
    capture: Option<(Box<dyn CaptureSession>, crossbeam_channel::Receiver<CaptureEvent>)>,
    cursor_rx: Option<crossbeam_channel::Receiver<stream_capture::CursorEvent>>,
    encoder: Option<Box<dyn Encoder>>,
    encoder_cfg_sent: bool,
    target: Target,
    /// Host pixel size of the captured surface (for input mapping).
    host_size: Rect,
    /// Host-desktop origin of the captured surface (windows).
    host_origin: (i32, i32),
    encode_size: Rect,
    next_frame: u32,
    // policy & tracking
    stamper: EchoStamper,
    tracker: FrameTracker,
    repair: RepairPolicy,
    adapt: AdaptiveController,
    base_rtt: Duration,
    pending_keyframe: bool,
    pending_refresh: bool,
    // input
    pressed: stream_input::PressedState,
    inject_ewma: stream_diagnostics::Ewma,
    // clipboard
    clip_guard: stream_protocol::clipboard::LoopGuard,
    clip_last_count: u64,
    // stats
    capture_fps: stream_diagnostics::RateCounter,
    encode_fps: stream_diagnostics::RateCounter,
    encode_ewma: stream_diagnostics::Ewma,
    sent_bitrate: stream_diagnostics::Throughput,
    dropped_stale: u32,
    idle: bool,
    last_frame_id_at_idle: u32,
    cursor_shape_ids: std::collections::HashMap<u64, u16>,
    next_cursor_shape_id: u16,
    /// Shape id the host's pointer is currently using.
    current_cursor_shape: u16,
}

impl ServingState {
    fn new(host: Arc<Host>, link: Arc<Link>, platform: HostPlatform, negotiated: Negotiated) -> Self {
        Self {
            host,
            link,
            platform,
            negotiated,
            clock: MonoClock::new(),
            capture: None,
            cursor_rx: None,
            encoder: None,
            encoder_cfg_sent: false,
            target: Target::Display(SurfaceId(0)),
            host_size: Rect::new(1, 1),
            host_origin: (0, 0),
            encode_size: Rect::new(1, 1),
            next_frame: 1,
            stamper: EchoStamper::new(),
            tracker: FrameTracker::new(),
            repair: RepairPolicy::new(false),
            adapt: AdaptiveController::new(AdaptConfig::default()),
            base_rtt: Duration::from_secs(10),
            pending_keyframe: false,
            pending_refresh: false,
            pressed: stream_input::PressedState::new(),
            inject_ewma: stream_diagnostics::Ewma::new(),
            clip_guard: stream_protocol::clipboard::LoopGuard::new(),
            clip_last_count: 0,
            capture_fps: stream_diagnostics::RateCounter::new(Duration::from_secs(2)),
            encode_fps: stream_diagnostics::RateCounter::new(Duration::from_secs(2)),
            encode_ewma: stream_diagnostics::Ewma::new(),
            sent_bitrate: stream_diagnostics::Throughput::new(Duration::from_secs(2)),
            dropped_stale: 0,
            idle: false,
            last_frame_id_at_idle: 0,
            cursor_shape_ids: std::collections::HashMap::new(),
            next_cursor_shape_id: 1,
            current_cursor_shape: 0,
        }
    }

    fn capturing(&self) -> bool {
        self.capture.is_some()
    }

    fn device_id(&self) -> DeviceId {
        self.host.device_id()
    }

    // ------------------------------------------------------------ control

    async fn on_control(&mut self, raw: &[u8]) -> Result<Option<String>> {
        let msg: ControlMessage = match stream_protocol::from_cbor(raw) {
            Ok(m) => m,
            Err(_) => return Ok(None), // unknown control message: forward-compat, ignore
        };
        match msg {
            ControlMessage::ListDisplays => {
                let displays = self.platform.surfaces.displays().unwrap_or_default();
                self.send_control(&ControlMessage::Displays(displays));
            }
            ControlMessage::ListWindows => {
                let windows = self.platform.surfaces.windows().unwrap_or_default();
                self.send_control(&ControlMessage::Windows(windows));
            }
            ControlMessage::ListApps => {
                let apps = self.platform.surfaces.apps().unwrap_or_default();
                self.send_control(&ControlMessage::Apps(apps));
            }
            ControlMessage::LaunchApp { app_id } => {
                if let Err(e) = self.platform.surfaces.launch_app(&app_id) {
                    tracing::warn!("launch {app_id}: {e}");
                }
            }
            ControlMessage::FocusSurface(id) => {
                let _ = self.platform.surfaces.focus_window(id);
            }
            ControlMessage::StartDesktop(req) => {
                if let Err(e) = self.start_desktop(&req) {
                    self.send_control(&ControlMessage::Reject { reason: format!("start desktop: {e}") });
                }
            }
            ControlMessage::StopDesktop => self.stop_streaming(),
            ControlMessage::Resize { max_width, max_height } => self.resize(max_width, max_height),
            ControlMessage::SwitchTarget { mode, target } => {
                let req = DesktopRequest {
                    mode,
                    target,
                    max_width: self.encode_size.w as u16,
                    max_height: self.encode_size.h as u16,
                    max_fps: self.adapt.current().fps,
                    dynamic_resolution: false,
                    client_cursor: self.negotiated.client_cursor,
                    audio: false,
                };
                self.stop_streaming();
                if let Err(e) = self.start_desktop(&req) {
                    self.send_control(&ControlMessage::Reject { reason: format!("switch: {e}") });
                }
            }
            ControlMessage::Ping { id, ts_us } => {
                self.send_control(&ControlMessage::Pong { id, ts_us });
            }
            ControlMessage::Suspend => {
                // Client is going away briefly (network handoff): stop encoding,
                // keep the session object; it will reconnect via signaling.
                self.stop_streaming();
            }
            ControlMessage::Close { reason } => return Ok(Some(reason)),
            _ => {}
        }
        Ok(None)
    }

    fn send_control(&self, m: &ControlMessage) {
        let _ = self.link.send(ChannelId::Control, stream_protocol::to_cbor(m).into());
    }

    // ------------------------------------------------------------ streaming

    fn start_desktop(&mut self, req: &DesktopRequest) -> Result<()> {
        let displays = self.platform.surfaces.displays()?;
        let (target, host_size, origin, refresh) = match (req.mode, req.target) {
            (DesktopMode::Display, Some(id)) => {
                let d = displays.iter().find(|d| d.id == id).ok_or(stream_capture::CaptureError::NotFound)?;
                (Target::Display(id), Rect::new(d.width, d.height), (d.x, d.y), d.refresh_hz)
            }
            (DesktopMode::Display, None) | (DesktopMode::AllDisplays, _) => {
                let d = displays.iter().find(|d| d.primary).or(displays.first()).ok_or(stream_capture::CaptureError::NotFound)?;
                (Target::Display(d.id), Rect::new(d.width, d.height), (d.x, d.y), d.refresh_hz)
            }
            (DesktopMode::Window, Some(id)) => {
                let w = self.platform.surfaces.windows()?.into_iter().find(|w| w.id == id).ok_or(stream_capture::CaptureError::NotFound)?;
                (Target::Window(id), Rect::new(w.width, w.height), (w.x, w.y), 60)
            }
            (DesktopMode::Application, Some(id)) => {
                let w = self.platform.surfaces.windows()?.into_iter().find(|w| w.id == id).ok_or(stream_capture::CaptureError::NotFound)?;
                (Target::Application { pid: w.app.pid }, Rect::new(w.width, w.height), (w.x, w.y), 60)
            }
            _ => return Err(HostError::Other("bad desktop request".into())),
        };
        let cap = Rect::new(4096, 4096);
        let enc = fit(host_size, Rect::new(req.max_width.max(16) as u32, req.max_height.max(16) as u32), cap);
        let fps = if req.max_fps > 0 { req.max_fps.min(refresh.max(30)) } else { refresh.max(30).min(60) } as u32;

        let (session, rx) = self.platform.capturer.start(target, enc.w, enc.h, fps)?;
        let settings = EncoderSettings {
            codec: self.negotiated.video_codec,
            width: enc.w as u16,
            height: enc.h as u16,
            bitrate_bps: self.adapt.current().bitrate_bps,
            fps: fps as u16,
        };
        let encoder = (self.platform.new_encoder)(settings)?;
        self.capture = Some((session, rx));
        self.encoder = Some(encoder);
        self.encoder_cfg_sent = false;
        self.target = target;
        self.host_size = host_size;
        self.host_origin = origin;
        self.encode_size = enc;
        self.pending_keyframe = true;
        self.repair.force_keyframe(Instant::now());
        if self.negotiated.client_cursor {
            if let Ok(rx) = self.platform.cursor.start() {
                self.cursor_rx = Some(rx);
            }
        }
        let surface = match target {
            Target::Display(id) | Target::Window(id) => id,
            Target::Application { pid } => SurfaceId(pid as u64),
        };
        self.send_control(&ControlMessage::DesktopStarted {
            width: enc.w as u16,
            height: enc.h as u16,
            surface,
            host_width: host_size.w,
            host_height: host_size.h,
        });
        // Reset the video stream state on the client.
        let _ = self.link.send(ChannelId::Video, stream_protocol::video::wrap_control(&VideoControl::Reset { first_frame: FrameId(self.next_frame) }));
        Ok(())
    }

    fn stop_streaming(&mut self) {
        if let Some((mut s, _)) = self.capture.take() {
            s.stop();
        }
        self.encoder = None;
        self.cursor_rx = None;
        // Release any keys the remote user still held.
        let releases = self.pressed.release_all();
        for ev in &releases {
            let _ = self.platform.injector.inject(ev, self.target);
        }
    }

    fn resize(&mut self, max_w: u16, max_h: u16) {
        let enc = fit(self.host_size, Rect::new(max_w.max(16) as u32, max_h.max(16) as u32), Rect::new(4096, 4096));
        if enc == self.encode_size {
            return;
        }
        self.encode_size = enc;
        if let Some((s, _)) = self.capture.as_mut() {
            let _ = s.set_output_size(enc.w, enc.h);
        }
        if let Some(e) = self.encoder.as_mut() {
            let cur = self.adapt.current();
            let _ = e.reconfigure(EncoderSettings {
                codec: self.negotiated.video_codec,
                width: enc.w as u16,
                height: enc.h as u16,
                bitrate_bps: cur.bitrate_bps,
                fps: cur.fps,
            });
            self.encoder_cfg_sent = false;
            self.pending_keyframe = true;
        }
    }

    /// Drain capture + cursor channels; encode ONLY the newest pending frame.
    fn pump_capture(&mut self) {
        // cursor first (cheap, latency-sensitive)
        if let Some(rx) = &self.cursor_rx {
            let mut last_pos = None;
            let mut shapes = vec![];
            while let Ok(ev) = rx.try_recv() {
                match ev {
                    stream_capture::CursorEvent::Moved { x, y, visible } => last_pos = Some((x, y, visible)),
                    stream_capture::CursorEvent::ShapeChanged(s) => shapes.push(s),
                }
            }
            for mut shape in shapes {
                let key = {
                    use std::hash::{Hash, Hasher};
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    shape.rgba.hash(&mut h);
                    h.finish()
                };
                let id = *self.cursor_shape_ids.entry(key).or_insert_with(|| {
                    let id = self.next_cursor_shape_id;
                    self.next_cursor_shape_id = self.next_cursor_shape_id.wrapping_add(1).max(1);
                    id
                });
                shape.id = id;
                self.current_cursor_shape = id;
                let _ = self.link.send(ChannelId::Cursor, CursorMessage::Shape(shape).encode());
            }
            if let Some((x, y, visible)) = last_pos {
                // Map host-global to normalized surface coords.
                let nx = (((x - self.host_origin.0 as f64) / self.host_size.w as f64).clamp(0.0, 1.0) * 65535.0) as u16;
                let ny = (((y - self.host_origin.1 as f64) / self.host_size.h as f64).clamp(0.0, 1.0) * 65535.0) as u16;
                let shape = self.current_cursor_shape;
                let _ = self.link.send(ChannelId::Cursor, CursorMessage::Position { x: nx, y: ny, visible, shape }.encode());
            }
        }

        let Some((_, rx)) = &self.capture else { return };
        // Freshness: take the newest frame, count what we skip.
        let mut newest = None;
        let mut gone = false;
        let mut stopped: Option<String> = None;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                CaptureEvent::Frame { frame, width, height } => {
                    if newest.is_some() {
                        self.dropped_stale += 1;
                        self.tracker.reset_interval();
                    }
                    newest = Some((frame, width, height));
                }
                CaptureEvent::Idle => {
                    self.idle = true;
                }
                CaptureEvent::TargetGone => gone = true,
                CaptureEvent::Stopped(e) => stopped = Some(e),
            }
        }
        if gone {
            self.stop_streaming();
            self.send_control(&ControlMessage::WindowClosed(match self.target {
                Target::Display(id) | Target::Window(id) => id,
                Target::Application { pid } => SurfaceId(pid as u64),
            }));
            return;
        }
        if let Some(e) = stopped {
            self.stop_streaming();
            self.send_control(&ControlMessage::Reject { reason: format!("capture stopped: {e}") });
            return;
        }
        let Some((frame, _w, _h)) = newest else { return };
        self.idle = false;
        self.capture_fps.tick();

        // Backpressure: if the client hasn't consumed what's in flight, skip
        // encoding entirely (the capture channel already dropped older frames).
        if self.tracker.in_flight() > 3 {
            self.dropped_stale += 1;
            return;
        }

        let Some(encoder) = self.encoder.as_mut() else { return };
        let echo = self.stamper.on_capture();
        let frame_id = FrameId(self.next_frame);
        let now_us = self.clock.now_us();
        let force_key = self.pending_keyframe;
        let t0 = Instant::now();
        match encoder.encode(frame, frame_id, echo, now_us, force_key) {
            Ok(Some(encoded)) => {
                self.pending_keyframe = false;
                self.next_frame += 1;
                self.encode_fps.tick();
                self.encode_ewma.update(t0.elapsed());
                if !self.encoder_cfg_sent {
                    if let Some(cfg) = encoder.config() {
                        let _ = self.link.send(ChannelId::Video, stream_protocol::video::wrap_control(&VideoControl::Config(cfg)));
                        self.encoder_cfg_sent = true;
                    }
                }
                let max_payload = self.link.max_datagram_payload().saturating_sub(1 + stream_protocol::video::PACKET_HEADER_LEN);
                let packets = packetize(&encoded, self.negotiated.video_codec, max_payload);
                self.tracker.on_encoded(frame_id, encoded.keyframe, encoded.data.len() as u32, now_us);
                let mut bytes = 0u64;
                for p in packets {
                    bytes += p.payload.len() as u64 + stream_protocol::video::PACKET_HEADER_LEN as u64;
                    let _ = self.link.send(ChannelId::Video, stream_protocol::video::wrap_packet(&p));
                }
                self.sent_bitrate.add(bytes);
                self.tracker.on_sent(frame_id, self.clock.now_us());
            }
            Ok(None) => {}
            Err(e) => {
                tracing::error!("encode: {e}");
                self.pending_keyframe = true;
            }
        }
    }

    // ------------------------------------------------------------ input

    fn on_input(&mut self, raw: &Bytes) {
        let Ok(msg) = InputMessage::decode(raw) else { return };
        let t0 = Instant::now();
        // Map normalized coordinates through the *current* host surface state.
        let ev = msg.event.clone();
        self.pressed.observe(&ev);
        if matches!(ev, InputEvent::ReleaseAll) {
            for r in self.pressed.release_all() {
                let _ = self.platform.injector.inject(&r, self.target);
            }
        } else if let Err(e) = self.platform.injector.inject(&ev, self.target) {
            tracing::debug!("inject: {e}");
        }
        self.inject_ewma.update(t0.elapsed());
        self.stamper.on_injected(msg.id);
    }

    fn on_ack(&mut self, raw: &Bytes) {
        let Ok(ack) = AckMessage::decode(raw) else { return };
        let now = self.clock.now_us();
        self.tracker.on_ack(&ack, now);
        if let AckMessage::Frame { frame_id, stage, .. } = &ack {
            if matches!(stage, stream_protocol::video::AckStage::Decoded | stream_protocol::video::AckStage::Presented) {
                self.repair.on_client_progress(*frame_id);
            }
        }
        if let Some((last_good, reason)) = self.tracker.take_repair_request() {
            match self.repair.on_repair_request(last_good, reason, FrameId(self.next_frame), Instant::now()) {
                RepairAction::Keyframe => self.pending_keyframe = true,
                RepairAction::IntraRefresh => self.pending_refresh = true, // encoder support pending; falls back to keyframe policy
                RepairAction::None => {}
            }
        }
    }

    // ------------------------------------------------------------ clipboard

    fn on_clipboard(&mut self, raw: &Bytes) {
        let Ok(msg) = stream_protocol::from_cbor::<stream_protocol::clipboard::ClipboardMessage>(raw) else { return };
        let me = self.device_id();
        if !self.clip_guard.should_apply(&msg, me) {
            return;
        }
        match &msg.content {
            stream_protocol::clipboard::ClipboardContent::Text(t) => {
                let _ = self.platform.clipboard.write_text(t);
            }
            stream_protocol::clipboard::ClipboardContent::Rich { plain, .. } => {
                let _ = self.platform.clipboard.write_text(plain);
            }
            stream_protocol::clipboard::ClipboardContent::ImagePng(png) => {
                let _ = self.platform.clipboard.write_image_png(png);
            }
        }
        // Applying changed the change-count; skip the next poll echo.
        self.clip_last_count = self.platform.clipboard.change_count();
    }

    fn poll_clipboard(&mut self) {
        if !self.negotiated.clipboard {
            return;
        }
        let count = self.platform.clipboard.change_count();
        if count == self.clip_last_count {
            return;
        }
        self.clip_last_count = count;
        if let Ok(Some(text)) = self.platform.clipboard.read_text() {
            if text.len() > 512 * 1024 {
                return; // don't ship huge clipboards implicitly
            }
            let me = self.device_id();
            if let Some(msg) = self.clip_guard.local_change(stream_protocol::clipboard::ClipboardContent::Text(text), me) {
                let _ = self.link.send(ChannelId::Clipboard, stream_protocol::to_cbor(&msg).into());
            }
        }
    }

    // ------------------------------------------------------------ periodic

    fn adapt(&mut self) {
        if self.encoder.is_none() {
            return;
        }
        let rtt = self.link.rtt();
        if rtt < self.base_rtt {
            self.base_rtt = rtt;
        }
        let stats = self.link.stats();
        let fstats = self.tracker.stats();
        let loss = if stats.sent_packets > 0 { stats.lost_packets as f32 / stats.sent_packets as f32 * 100.0 } else { 0.0 };
        let out = self.adapt.tick(AdaptInput {
            rtt,
            base_rtt: self.base_rtt,
            loss_pct: loss,
            in_flight: self.tracker.in_flight(),
            client_decode_queue: fstats.client_decode_queue,
            client_decode: Duration::from_micros(fstats.client_decode_us as u64),
            interaction: Duration::from_micros(fstats.transit_us as u64),
            encode: self.encode_ewma.get(),
            est_bandwidth_bps: 0,
        });
        if let Some(e) = self.encoder.as_mut() {
            let _ = e.reconfigure(EncoderSettings {
                codec: self.negotiated.video_codec,
                width: self.encode_size.w as u16,
                height: self.encode_size.h as u16,
                bitrate_bps: out.bitrate_bps,
                fps: out.fps,
            });
        }
        if let Some((s, _)) = self.capture.as_mut() {
            let _ = s.set_fps(out.fps as u32);
        }
    }

    fn send_stats(&mut self) {
        if !self.negotiated.audio && self.encoder.is_none() && !self.capturing() {
            return;
        }
        let stats = HostStats {
            capture_fps: self.capture_fps.rate(),
            encode_fps: self.encode_fps.rate(),
            encode_ms: self.encode_ewma.ms(),
            capture_to_encode_ms: 0.0,
            encoder_queue: 0,
            bitrate_kbps: (self.sent_bitrate.bps() / 1000) as u32,
            target_bitrate_kbps: (self.adapt.current().bitrate_bps / 1000) as u32,
            frames_dropped_stale: self.dropped_stale,
            input_inject_ms: self.inject_ewma.ms(),
            input_queue: 0,
            width: self.encode_size.w as u16,
            height: self.encode_size.h as u16,
            display_refresh_hz: 0,
            codec: Some(self.negotiated.video_codec),
            hardware_encoder: true,
            audio_capture_ms: 0.0,
            idle: self.idle,
        };
        let _ = self.link.send(ChannelId::Diagnostics, stream_protocol::to_cbor(&DiagnosticsMessage::Host(stats)).into());
    }

    fn idle_keepalive(&mut self) {
        if self.idle && self.capturing() {
            self.send_control(&ControlMessage::Idle { since_frame: self.last_frame_id_at_idle.max(self.next_frame.saturating_sub(1)) });
        }
    }
}
