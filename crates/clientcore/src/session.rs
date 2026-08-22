//! Client session driver: connect (signal → punch/relay race) → Noise
//! initiator → Hello → StartDesktop → receive/reassemble video → hand encoded
//! frames to the platform decoder → acks/echo → input upstream.
//!
//! The platform shell interacts only with `SessionIo`:
//! * `video_rx`      — reassembled encoded frames + codec config for the decoder
//! * `cursor_rx`     — cursor updates for local rendering
//! * `send_*`        — input, acks-on-present, resize, clipboard
//! * `stats`         — merged live diagnostics

use crate::client::Client;
use crate::{ClientError, Result};
use bytes::Bytes;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;
use stream_protocol::codec::DesktopMode;
use stream_protocol::control::{Capabilities, ControlMessage, DesktopRequest};
use stream_protocol::cursor::CursorMessage;
use stream_protocol::diagnostics::{DiagnosticsMessage, HostStats, LinkKind};
use stream_protocol::input::{InputEvent, InputMessage};
use stream_protocol::video::{AckMessage, AckStage, RepairReason, VideoControl};
use stream_protocol::{ChannelId, DeviceId, EventId, FrameId, SessionId, SurfaceId};
use stream_session::clock::MonoClock;
use stream_session::echo::InteractionLatency;
use stream_session::reassembly::Reassembler;
use stream_crypto::{ChannelKeys, Handshake, HandshakeRole};
use stream_transport::{Candidates, Link, LinkCandidate, PunchRole};
use tokio::sync::mpsc;

/// Encoded video going to the platform decoder.
pub enum VideoFrameOut {
    /// New codec configuration; (re)create the decoder.
    Config { codec: String, width: u16, height: u16, extradata: Vec<u8>, annex_b: bool },
    /// One complete encoded frame.
    Frame { frame_id: u32, keyframe: bool, data: Bytes, echo: u32, width: u16, height: u16 },
    /// Flush the decoder (stream reset).
    Reset,
}

/// Cursor update for local rendering.
pub enum CursorOut {
    Position { x_norm: f32, y_norm: f32, visible: bool, shape_id: u16 },
    Shape { id: u16, width: u16, height: u16, hotspot_x: u16, hotspot_y: u16, rgba: Vec<u8> },
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct SessionStats {
    pub rtt_ms: f32,
    pub interaction_ms: f32,
    pub decode_fps: f32,
    pub render_fps: f32,
    pub decoder_queue: u16,
    pub recv_bitrate_kbps: u32,
    pub packet_loss_pct: f32,
    pub frames_dropped_stale: u32,
    pub link: String,
    pub codec: String,
    pub width: u16,
    pub height: u16,
    pub host: HostStats,
}

/// Handle the platform shell drives during a session. Split it with
/// `split()`: the receivers move into the shell's pump loops, the cloneable
/// `SessionControl` serves commands/acks/stats from anywhere.
pub struct SessionIo {
    pub video_rx: mpsc::Receiver<VideoFrameOut>,
    pub cursor_rx: mpsc::Receiver<CursorOut>,
    inner: Arc<IoInner>,
}

impl SessionIo {
    pub fn split(self) -> (mpsc::Receiver<VideoFrameOut>, mpsc::Receiver<CursorOut>, SessionControl) {
        (self.video_rx, self.cursor_rx, SessionControl { inner: self.inner })
    }
    pub fn control(&self) -> SessionControl {
        SessionControl { inner: self.inner.clone() }
    }
}

/// Cloneable command/ack/stats surface of a session.
#[derive(Clone)]
pub struct SessionControl {
    inner: Arc<IoInner>,
}

struct IoInner {
    link: Arc<Link>,
    clock: MonoClock,
    next_event: AtomicU32,
    latency: Mutex<InteractionLatency>,
    stats: Mutex<SessionStats>,
    host_stats: Mutex<HostStats>,
    decode_fps: stream_diagnostics::RateCounter,
    render_fps: stream_diagnostics::RateCounter,
    recv_bytes: stream_diagnostics::Throughput,
    surface: Mutex<(SurfaceId, u16, u16)>,
}

impl SessionControl {
    /// Send an input event; returns the event id used for echo tracking.
    pub fn send_input(&self, event: InputEvent) -> u32 {
        let id = self.inner.next_event.fetch_add(1, Ordering::Relaxed) + 1;
        let ts = self.inner.clock.now_us();
        self.inner.latency.lock().on_input(EventId(id), ts);
        let msg = InputMessage { id: EventId(id), client_ts_us: ts, event };
        let _ = self.inner.link.send(ChannelId::Input, msg.encode());
        id
    }

    /// The decoder accepted a frame (before render).
    pub fn ack_decoded(&self, frame_id: u32, decode_queue: u8, decode_us: u32) {
        self.inner.decode_fps.tick();
        let ack = AckMessage::Frame {
            frame_id: FrameId(frame_id),
            stage: AckStage::Decoded,
            client_ts_us: self.inner.clock.now_us(),
            decode_queue,
            decode_us: decode_us.min(u16::MAX as u32) as u16,
            echo: EventId(0),
        };
        let _ = self.inner.link.send(ChannelId::Ack, ack.encode());
    }

    /// A frame reached the screen. Closes the interaction-latency loop.
    pub fn ack_presented(&self, frame_id: u32, echo: u32) {
        self.inner.render_fps.tick();
        let now = self.inner.clock.now_us();
        if echo != 0 {
            if let Some(sample) = self.inner.latency.lock().on_presented(EventId(echo), now) {
                self.inner.stats.lock().interaction_ms = sample as f32 / 1000.0;
            }
        }
        let ack = AckMessage::Frame {
            frame_id: FrameId(frame_id),
            stage: AckStage::Presented,
            client_ts_us: now,
            decode_queue: 0,
            decode_us: 0,
            echo: EventId(echo),
        };
        let _ = self.inner.link.send(ChannelId::Ack, ack.encode());
    }

    /// The decoder failed and needs recovery.
    pub fn request_repair(&self, last_good: u32) {
        let _ = self.inner.link.send(
            ChannelId::Ack,
            AckMessage::RepairRequest { last_good: FrameId(last_good), reason: RepairReason::DecodeError }.encode(),
        );
    }

    /// Viewport changed; host refits the stream.
    pub fn resize(&self, max_width: u16, max_height: u16) {
        let m = ControlMessage::Resize { max_width, max_height };
        let _ = self.inner.link.send(ChannelId::Control, stream_protocol::to_cbor(&m).into());
    }

    pub fn switch_display(&self, surface_id: u64) {
        let m = ControlMessage::SwitchTarget { mode: DesktopMode::Display, target: Some(SurfaceId(surface_id)) };
        let _ = self.inner.link.send(ChannelId::Control, stream_protocol::to_cbor(&m).into());
    }

    pub fn send_clipboard_text(&self, text: String, origin: DeviceId, seq: u64) {
        let m = stream_protocol::clipboard::ClipboardMessage { origin, seq, content: stream_protocol::clipboard::ClipboardContent::Text(text) };
        let _ = self.inner.link.send(ChannelId::Clipboard, stream_protocol::to_cbor(&m).into());
    }

    pub fn disconnect(&self, reason: &str) {
        let m = ControlMessage::Close { reason: reason.into() };
        let _ = self.inner.link.send(ChannelId::Control, stream_protocol::to_cbor(&m).into());
        self.inner.link.close(reason);
    }

    /// Merged stats snapshot for the overlay.
    pub fn stats(&self) -> SessionStats {
        let mut s = self.inner.stats.lock().clone();
        let ls = self.inner.link.stats();
        s.rtt_ms = ls.rtt.as_secs_f32() * 1000.0;
        s.packet_loss_pct = if ls.sent_packets > 0 { ls.lost_packets as f32 / ls.sent_packets as f32 * 100.0 } else { 0.0 };
        s.decode_fps = self.inner.decode_fps.rate();
        s.render_fps = self.inner.render_fps.rate();
        s.recv_bitrate_kbps = (self.inner.recv_bytes.bps() / 1000) as u32;
        s.link = match self.inner.link.kind() {
            LinkKind::Direct => "direct".into(),
            LinkKind::Relayed => "relayed".into(),
        };
        s.host = self.inner.host_stats.lock().clone();
        let (_, w, h) = *self.inner.surface.lock();
        s.width = w;
        s.height = h;
        s
    }

    pub fn is_closed(&self) -> bool {
        self.inner.link.is_closed()
    }
}

/// Ceiling on reflexive discovery. It normally finishes in one round trip
/// (~50 ms); this only bites when a STUN server is unreachable, and both peers
/// are waiting on it, so it is deliberately far below the punch budget.
const STUN_TIMEOUT: Duration = Duration::from_millis(1500);

pub struct ClientSession;

impl ClientSession {
    pub async fn connect(client: Arc<Client>, device_hex: &str, max_width: u16, max_height: u16) -> Result<SessionIo> {
        let host_id = DeviceId::from_hex(device_hex).ok_or_else(|| ClientError::Other("bad device id".into()))?;
        let host = client
            .store
            .get(&host_id)
            .filter(|d| !d.revoked)
            .ok_or_else(|| ClientError::Other("not paired with this computer".into()))?;

        // 1. Endpoint + candidates. The reflexive probe runs on the peer socket
        //    before quinn owns it, so the address we advertise is that socket's
        //    NAT mapping and not some other socket's. Off a LAN it is the only
        //    candidate the host can reach us at.
        let (ep, reflexive) = stream_transport::endpoint::peer_endpoint_with_reflexive(
            client.config.bind,
            if client.config.allow_direct { &client.config.stun_servers } else { &[] },
            STUN_TIMEOUT,
        )
        .await?;
        if let Some(r) = &reflexive {
            tracing::debug!(addr = %r.addr, mapping = ?r.mapping, "reflexive address");
        }
        let local = ep.local_addr().map_err(stream_transport::TransportError::Io)?;
        let candidates = if client.config.allow_direct {
            Candidates {
                addrs: stream_transport::direct::candidates_for(local),
                reflexive: reflexive.and_then(|r| r.advertisable()),
            }
        } else {
            Candidates::default()
        };

        // 2. Signal.
        let created = client.api.session_create(&stream_svc::SessionCreateRequest { host: device_hex.into(), candidates }).await?;
        let sid = SessionId::from_hex(&created.session_id).ok_or_else(|| ClientError::Other("bad session id".into()))?;
        let grant = match &created.grant {
            Some(g) => Some(stream_svc::presence::decode_grant(g)?),
            None => None,
        };

        // 3. Wait for the host's answer (candidates).
        let mut host_candidates = Candidates::default();
        for _ in 0..3 {
            let got = client.api.session_get(&created.session_id, 10).await?;
            match got.state {
                stream_svc::SessionAnswerState::Answered => {
                    host_candidates = got.host_candidates.unwrap_or_default();
                    break;
                }
                stream_svc::SessionAnswerState::Rejected => {
                    return Err(ClientError::Other("the computer declined the connection".into()));
                }
                stream_svc::SessionAnswerState::Pending => continue,
            }
        }

        // 4. Establish both paths concurrently; the client decides which the
        //    session runs on (the host adopts whichever we speak on first).
        // A relay needs both halves to be usable. Either missing means this
        // deployment has none, and the session is direct or nothing.
        let relay = match (created.relay.clone(), grant) {
            (Some(r), Some(g)) => Some((r, g)),
            _ => None,
        };
        if relay.is_none() && !client.config.allow_direct {
            return Err(ClientError::Other("no relay is configured and direct links are disabled".into()));
        }

        let (cand_tx, cand_rx) = tokio::sync::mpsc::channel::<LinkCandidate>(2);
        if client.config.allow_direct {
            let ep = ep.clone();
            let tx = cand_tx.clone();
            tokio::spawn(async move {
                match stream_transport::direct::punch(ep, PunchRole::Client, host_candidates, Duration::from_secs(3)).await {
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
                    Some(b64) => Some(rustls_pki_types::CertificateDer::from(stream_svc::presence::decode_cert_pin(b64)?)),
                    None => None,
                };
                stream_transport::endpoint::relay_client_config(pin)?
            };
            let relay_addr: std::net::SocketAddr =
                relay.addr.parse().map_err(|_| ClientError::Other(format!("bad relay addr {}", relay.addr)))?;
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
        // A direct path is worth a short wait; the relay is already proven by
        // the time the grace period starts.
        let link = stream_transport::adopt::prefer_direct(cand_rx, Duration::from_millis(1200), Duration::from_secs(20)).await?;
        tracing::debug!(link = ?link.kind(), "client chose link");

        // 5. Noise initiator on the dedicated handshake channel, bound to the
        //    paired host identity. Control stays encrypted end to end.
        let mut handshake_rx = link
            .take_receiver(ChannelId::Handshake)
            .ok_or_else(|| ClientError::Other("handshake channel taken".into()))?;
        let mut hs = Handshake::new(HandshakeRole::Initiator, &client.identity, Some(&host.public), sid)?;
        link.send(ChannelId::Handshake, hs.write_message()?.into())?;
        let m2 = recv_timeout(&link, &mut handshake_rx, Duration::from_secs(10)).await?;
        hs.read_message(&m2)?;
        link.send(ChannelId::Handshake, hs.write_message()?.into())?;
        let keys = hs.finish()?;
        link.secure(ChannelKeys::derive(&keys));
        let mut control_rx = link
            .take_receiver(ChannelId::Control)
            .ok_or_else(|| ClientError::Other("control taken".into()))?;

        // 6. Hello / HelloAck.
        let caps = Self::capabilities();
        let hello = ControlMessage::Hello {
            version: stream_protocol::PROTOCOL_VERSION,
            min_version: stream_protocol::MIN_PROTOCOL_VERSION,
            device: client.device_id(),
            caps,
            name: client.config.device_name.clone(),
        };
        link.send(ChannelId::Control, stream_protocol::to_cbor(&hello).into())?;
        let ack = stream_protocol::from_cbor::<ControlMessage>(&recv_timeout(&link, &mut control_rx, Duration::from_secs(10)).await?)?;
        let negotiated = match ack {
            ControlMessage::HelloAck { negotiated, .. } => negotiated,
            ControlMessage::Reject { reason } => return Err(ClientError::Other(reason)),
            _ => return Err(ClientError::Other("protocol violation".into())),
        };

        // 7. Start the desktop.
        let req = ControlMessage::StartDesktop(DesktopRequest {
            mode: DesktopMode::Display,
            target: None,
            max_width,
            max_height,
            max_fps: 60,
            dynamic_resolution: false,
            client_cursor: negotiated.client_cursor,
            audio: negotiated.audio,
        });
        link.send(ChannelId::Control, stream_protocol::to_cbor(&req).into())?;

        // 8. Wire the IO plumbing.
        let (video_tx, video_rx) = mpsc::channel(8);
        let (cursor_tx, cursor_rx) = mpsc::channel(32);
        let inner = Arc::new(IoInner {
            link: link.clone(),
            clock: MonoClock::new(),
            next_event: AtomicU32::new(0),
            latency: Mutex::new(InteractionLatency::new()),
            stats: Mutex::new(SessionStats { codec: format!("{:?}", negotiated.video_codec), ..Default::default() }),
            host_stats: Mutex::new(HostStats::default()),
            decode_fps: stream_diagnostics::RateCounter::new(Duration::from_secs(2)),
            render_fps: stream_diagnostics::RateCounter::new(Duration::from_secs(2)),
            recv_bytes: stream_diagnostics::Throughput::new(Duration::from_secs(2)),
            surface: Mutex::new((SurfaceId(0), 0, 0)),
        });
        tokio::spawn(video_task(link.clone(), inner.clone(), video_tx));
        tokio::spawn(cursor_task(link.clone(), cursor_tx));
        tokio::spawn(control_task(link.clone(), control_rx, inner.clone()));
        tokio::spawn(diagnostics_task(link.clone(), inner.clone()));
        Ok(SessionIo { video_rx, cursor_rx, inner })
    }

    fn capabilities() -> Capabilities {
        use stream_protocol::codec::{AudioCodec, DesktopMode, VideoCodec};
        Capabilities {
            video_codecs: vec![VideoCodec::H264],
            audio_codecs: vec![AudioCodec::Opus],
            desktop_modes: vec![DesktopMode::Display, DesktopMode::Window, DesktopMode::Application],
            window_streaming: true,
            audio: true,
            clipboard: true,
            file_transfer: true,
            diagnostics: true,
            client_cursor: true,
            input: Default::default(),
            ..Default::default()
        }
    }
}

/// Wait for the next message on `rx`, giving up on timeout or as soon as the
/// link itself dies (a per-channel receiver stays open while the `Link` is
/// alive, so it alone would not notice a dead connection until the timeout).
async fn recv_timeout(link: &Link, rx: &mut mpsc::Receiver<Bytes>, d: Duration) -> Result<Bytes> {
    tokio::select! {
        r = tokio::time::timeout(d, rx.recv()) => r
            .map_err(|_| ClientError::Other("timeout".into()))?
            .ok_or_else(|| ClientError::Other("link closed".into())),
        e = link.closed() => Err(ClientError::Other(format!("link closed: {e}"))),
    }
}

/// Video: reliable stream carries Config/Reset; datagrams carry packets.
async fn video_task(link: Arc<Link>, inner: Arc<IoInner>, out: mpsc::Sender<VideoFrameOut>) {
    let mut rx = match link.take_receiver(ChannelId::Video) {
        Some(rx) => rx,
        None => return,
    };
    let mut reasm = Reassembler::new();
    let clock = MonoClock::new();
    while let Some(msg) = rx.recv().await {
        inner.recv_bytes.add(msg.len() as u64);
        match stream_protocol::video::unwrap_video(msg) {
            Ok(stream_protocol::video::VideoMessage::Packet(p)) => {
                let now = clock.now_us();
                for f in reasm.ingest(p, now) {
                    let _ = out
                        .send(VideoFrameOut::Frame {
                            frame_id: f.frame_id.0,
                            keyframe: f.keyframe,
                            data: f.data,
                            echo: f.echo.0,
                            width: f.width,
                            height: f.height,
                        })
                        .await;
                }
                if reasm.needs_repair() {
                    reasm.clear_repair();
                    let last = reasm.last_delivered().unwrap_or(FrameId(0));
                    let _ = link.send(ChannelId::Ack, AckMessage::RepairRequest { last_good: last, reason: RepairReason::PacketLoss }.encode());
                }
                let stale = reasm.stats().dropped_stale + reasm.stats().dropped_incomplete;
                inner.stats.lock().frames_dropped_stale = stale as u32;
            }
            Ok(stream_protocol::video::VideoMessage::Control(ctl)) => match ctl {
                VideoControl::Config(cfg) => {
                    let _ = out
                        .send(VideoFrameOut::Config {
                            codec: cfg.codec.name().into(),
                            width: cfg.width,
                            height: cfg.height,
                            extradata: cfg.extradata,
                            annex_b: cfg.annex_b,
                        })
                        .await;
                }
                VideoControl::Reset { .. } => {
                    reasm.reset();
                    let _ = out.send(VideoFrameOut::Reset).await;
                }
            },
            Err(_) => {}
        }
    }
}

async fn cursor_task(link: Arc<Link>, out: mpsc::Sender<CursorOut>) {
    let mut rx = match link.take_receiver(ChannelId::Cursor) {
        Some(rx) => rx,
        None => return,
    };
    while let Some(msg) = rx.recv().await {
        match CursorMessage::decode(&msg) {
            Ok(CursorMessage::Position { x, y, visible, shape }) => {
                let _ = out
                    .send(CursorOut::Position { x_norm: x as f32 / 65535.0, y_norm: y as f32 / 65535.0, visible, shape_id: shape })
                    .await;
            }
            Ok(CursorMessage::Shape(s)) => {
                let _ = out
                    .send(CursorOut::Shape { id: s.id, width: s.width, height: s.height, hotspot_x: s.hotspot_x, hotspot_y: s.hotspot_y, rgba: s.rgba })
                    .await;
            }
            Err(_) => {}
        }
    }
}

async fn control_task(link: Arc<Link>, mut rx: mpsc::Receiver<Bytes>, inner: Arc<IoInner>) {
    let mut ping = tokio::time::interval(Duration::from_secs(2));
    let clock = MonoClock::new();
    let mut ping_id = 0u32;
    loop {
        tokio::select! {
            _ = ping.tick() => {
                ping_id += 1;
                let m = ControlMessage::Ping { id: ping_id, ts_us: clock.now_us() };
                if link.send(ChannelId::Control, stream_protocol::to_cbor(&m).into()).is_err() { return; }
            }
            m = rx.recv() => {
                let Some(m) = m else { return };
                if let Ok(msg) = stream_protocol::from_cbor::<ControlMessage>(&m) {
                    match msg {
                        ControlMessage::DesktopStarted { width, height, surface, .. } => {
                            *inner.surface.lock() = (surface, width, height);
                        }
                        ControlMessage::Pong { .. } | ControlMessage::Idle { .. } | ControlMessage::KeepAlive => {}
                        ControlMessage::Close { .. } => return,
                        _ => {}
                    }
                }
            }
        }
    }
}

async fn diagnostics_task(link: Arc<Link>, inner: Arc<IoInner>) {
    let mut rx = match link.take_receiver(ChannelId::Diagnostics) {
        Some(rx) => rx,
        None => return,
    };
    while let Some(m) = rx.recv().await {
        if let Ok(DiagnosticsMessage::Host(h)) = stream_protocol::from_cbor::<DiagnosticsMessage>(&m) {
            *inner.host_stats.lock() = h;
        }
    }
}
