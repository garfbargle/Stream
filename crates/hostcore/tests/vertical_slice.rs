//! The vertical slice, end to end, against real services:
//!
//!   host registers → shows a code → client pairs → identities persist →
//!   client connects across the (loopback) internet → encrypted session →
//!   capture/encode/stream → input injected → disconnect →
//!   reconnect **without pairing again**
//!
//! Capture and injection are exercised through the real `stream-capture`
//! traits with a deterministic test backend, so the session driver, protocol,
//! transport, relay, and crypto are all the production code paths. The macOS
//! platform backend is covered separately (it needs screen-recording
//! permission and a GUI session, which CI does not have).

use bytes::Bytes;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;
use stream_capture::{
    CaptureError, CaptureEvent, CaptureSession, Capturer, Clipboard, CursorEvent, CursorSource, HostPlatform, Injector, Surfaces, Target,
};
use stream_protocol::control::{AppInfo, DisplayInfo, WindowInfo};
use stream_protocol::input::InputEvent;
use stream_protocol::SurfaceId;
use stream_video::{CaptureFrame, EncodedFrame, Encoder, EncoderSettings};

// ------------------------------------------------------------ test platform

/// A capturer that produces deterministic frames on demand.
struct TestCapturer;

struct TestSession {
    stop: Arc<std::sync::atomic::AtomicBool>,
}
impl CaptureSession for TestSession {
    fn set_output_size(&mut self, _w: u32, _h: u32) -> stream_capture::Result<()> {
        Ok(())
    }
    fn set_fps(&mut self, _fps: u32) -> stream_capture::Result<()> {
        Ok(())
    }
    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Capturer for TestCapturer {
    fn start(
        &self,
        _target: Target,
        width: u32,
        height: u32,
        fps: u32,
    ) -> stream_capture::Result<(Box<dyn CaptureSession>, crossbeam_channel::Receiver<CaptureEvent>)> {
        let (tx, rx) = crossbeam_channel::bounded(2);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop2 = stop.clone();
        std::thread::spawn(move || {
            let mut n = 0u32;
            while !stop2.load(Ordering::Relaxed) {
                // A changing pattern so the encoder has real work to do.
                let mut bgra = vec![0u8; (width * height * 4) as usize];
                for (i, px) in bgra.chunks_mut(4).enumerate() {
                    px[0] = ((i as u32 + n) % 255) as u8;
                    px[1] = (n % 255) as u8;
                    px[2] = ((i as u32) % 255) as u8;
                    px[3] = 255;
                }
                n += 1;
                let ev = CaptureEvent::Frame { frame: CaptureFrame::Raw { width, height, bgra: Bytes::from(bgra) }, width, height };
                if tx.try_send(ev).is_err() {
                    let _ = rx_drain(&tx);
                }
                std::thread::sleep(Duration::from_millis((1000 / fps.max(1)) as u64));
            }
        });
        Ok((Box::new(TestSession { stop }), rx))
    }
    fn permission_granted(&self) -> bool {
        true
    }
    fn request_permission(&self) {}
}

fn rx_drain<T>(_tx: &crossbeam_channel::Sender<T>) -> Option<()> {
    None
}

/// Records everything injected so the test can assert input actually arrived.
#[derive(Default)]
struct TestInjector {
    events: parking_lot::Mutex<Vec<InputEvent>>,
}
impl Injector for TestInjector {
    fn inject(&self, ev: &InputEvent, _target: Target) -> stream_capture::Result<()> {
        self.events.lock().push(ev.clone());
        Ok(())
    }
    fn permission_granted(&self) -> bool {
        true
    }
    fn request_permission(&self) {}
}

struct TestSurfaces;
impl Surfaces for TestSurfaces {
    fn displays(&self) -> stream_capture::Result<Vec<DisplayInfo>> {
        Ok(vec![DisplayInfo {
            id: SurfaceId(1),
            name: "Test Display".into(),
            width: 1280,
            height: 800,
            x: 0,
            y: 0,
            scale: 1.0,
            refresh_hz: 60,
            primary: true,
        }])
    }
    fn windows(&self) -> stream_capture::Result<Vec<WindowInfo>> {
        Ok(vec![])
    }
    fn apps(&self) -> stream_capture::Result<Vec<AppInfo>> {
        Ok(vec![])
    }
    fn launch_app(&self, _app_id: &str) -> stream_capture::Result<()> {
        Err(CaptureError::Unsupported("test"))
    }
    fn focus_window(&self, _id: SurfaceId) -> stream_capture::Result<()> {
        Ok(())
    }
}

struct TestCursor;
impl CursorSource for TestCursor {
    fn start(&self) -> stream_capture::Result<crossbeam_channel::Receiver<CursorEvent>> {
        let (_tx, rx) = crossbeam_channel::bounded(1);
        Ok(rx)
    }
}

#[derive(Default)]
struct TestClipboard {
    text: parking_lot::Mutex<Option<String>>,
    count: AtomicU32,
}
impl Clipboard for TestClipboard {
    fn read_text(&self) -> stream_capture::Result<Option<String>> {
        Ok(self.text.lock().clone())
    }
    fn write_text(&self, s: &str) -> stream_capture::Result<()> {
        *self.text.lock() = Some(s.to_string());
        self.count.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    fn read_image_png(&self) -> stream_capture::Result<Option<Bytes>> {
        Ok(None)
    }
    fn write_image_png(&self, _png: &[u8]) -> stream_capture::Result<()> {
        Ok(())
    }
    fn change_count(&self) -> u64 {
        self.count.load(Ordering::Relaxed) as u64
    }
}

/// A trivially-correct "encoder": it passes frames through with a fake NAL
/// header. The point of this test is the *session*, not the codec; the real
/// VideoToolbox encoder is exercised by the macOS backend.
struct PassthroughEncoder {
    settings: EncoderSettings,
    frames: u32,
}
impl Encoder for PassthroughEncoder {
    fn reconfigure(&mut self, settings: EncoderSettings) -> stream_video::Result<()> {
        self.settings = settings;
        Ok(())
    }
    fn encode(
        &mut self,
        frame: CaptureFrame,
        frame_id: stream_protocol::FrameId,
        echo: stream_protocol::EventId,
        capture_ts_us: u32,
        force_keyframe: bool,
    ) -> stream_video::Result<Option<EncodedFrame>> {
        let CaptureFrame::Raw { bgra, .. } = frame else {
            return Err(stream_video::VideoError::Unsupported("test encoder takes raw frames"));
        };
        self.frames += 1;
        // Compress trivially: sample the frame so packets stay datagram-sized.
        let payload: Vec<u8> = bgra.iter().step_by(997).take(600).copied().collect();
        let mut data = (payload.len() as u32).to_be_bytes().to_vec();
        data.extend_from_slice(&payload);
        Ok(Some(EncodedFrame {
            frame_id,
            keyframe: force_keyframe || self.frames == 1,
            discardable: false,
            echo,
            capture_ts_us,
            width: self.settings.width,
            height: self.settings.height,
            data: Bytes::from(data),
            encode_us: 500,
        }))
    }
    fn config(&self) -> Option<stream_protocol::video::CodecConfig> {
        Some(stream_protocol::video::CodecConfig {
            codec: stream_protocol::codec::VideoCodec::H264,
            width: self.settings.width,
            height: self.settings.height,
            extradata: vec![1, 0x64, 0, 0x28],
            fps_target: self.settings.fps,
            annex_b: false,
        })
    }
}

fn test_encoder(settings: EncoderSettings) -> stream_video::Result<Box<dyn Encoder>> {
    Ok(Box::new(PassthroughEncoder { settings, frames: 0 }))
}

/// Injector shared with the test so assertions can read what was injected.
static INJECTED: std::sync::OnceLock<Arc<TestInjector>> = std::sync::OnceLock::new();

fn test_platform() -> stream_capture::Result<HostPlatform> {
    let injector = INJECTED.get_or_init(|| Arc::new(TestInjector::default())).clone();
    Ok(HostPlatform {
        capturer: Box::new(TestCapturer),
        injector: Box::new(SharedInjector(injector)),
        surfaces: Box::new(TestSurfaces),
        cursor: Box::new(TestCursor),
        clipboard: Box::new(TestClipboard::default()),
        new_encoder: test_encoder,
    })
}

struct SharedInjector(Arc<TestInjector>);
impl Injector for SharedInjector {
    fn inject(&self, ev: &InputEvent, target: Target) -> stream_capture::Result<()> {
        self.0.inject(ev, target)
    }
    fn permission_granted(&self) -> bool {
        true
    }
    fn request_permission(&self) {}
}

// ------------------------------------------------------------ the slice

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pair_once_connect_stream_input_reconnect() {
    let _ = tracing_subscriber::fmt().with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "info,stream_hostcore=debug,stream_relay=debug,stream_clientcore=debug".into())).try_init();
    stream_hostcore::session::set_platform_factory(test_platform);
    let h = harness::Harness::start().await;

    // 1. Host registers and shows a code; client pairs with it.
    let code = h.host_start_pairing().await;
    h.client_pair(&code).await;

    // 2. Identities persisted on both sides.
    assert_eq!(h.host_paired_devices().len(), 1, "host remembers the client");
    assert_eq!(h.client_known_hosts().len(), 1, "client remembers the host");

    // 3. Connect: signaling → link → Noise → Hello → StartDesktop → frames.
    let io = h.client_connect().await;
    let (mut video_rx, _cursor_rx, control) = io.split();

    let mut got_config = false;
    let mut frames = 0;
    let mut first_frame_id = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while frames < 3 && tokio::time::Instant::now() < deadline {
        match tokio::time::timeout_at(deadline, video_rx.recv()).await {
            Ok(Some(stream_clientcore::VideoFrameOut::Config { width, height, extradata, .. })) => {
                assert_eq!((width, height), (1280, 800), "aspect-preserved fit of the test display");
                assert!(!extradata.is_empty());
                got_config = true;
            }
            Ok(Some(stream_clientcore::VideoFrameOut::Frame { frame_id, keyframe, data, .. })) => {
                if frames == 0 {
                    assert!(keyframe, "the first delivered frame must be a keyframe");
                    first_frame_id = Some(frame_id);
                }
                assert!(!data.is_empty());
                // Acknowledge like a real client so the host's pacing works.
                control.ack_decoded(frame_id, 0, 1000);
                control.ack_presented(frame_id, 0);
                frames += 1;
            }
            Ok(Some(stream_clientcore::VideoFrameOut::Reset)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    assert!(got_config, "codec configuration must precede frames");
    assert!(frames >= 3, "expected a live video stream, got {frames} frames");
    assert!(first_frame_id.is_some());

    // 4. Input reaches the host's injector.
    let ev_id = control.send_input(InputEvent::Key { code: stream_input::hid::A, down: true, repeat: false, mods: Default::default() });
    assert!(ev_id > 0);
    control.send_input(InputEvent::MouseMove { x: 32767, y: 32767 });
    let injected = harness::wait_for(Duration::from_secs(5), || {
        let ev = INJECTED.get().unwrap().events.lock();
        (ev.len() >= 2).then(|| ev.clone())
    })
    .await
    .expect("input must reach the host");
    assert!(
        injected.iter().any(|e| matches!(e, InputEvent::Key { code, down: true, .. } if *code == stream_input::hid::A)),
        "keystroke injected: {injected:?}"
    );
    assert!(injected.iter().any(|e| matches!(e, InputEvent::MouseMove { .. })), "pointer injected");

    // 5. Diagnostics reflect a real session. Both peers bind loopback in the
    //    harness, so the direct path is always available and always preferred.
    let stats = control.stats();
    assert_eq!(stats.link, "direct", "loopback peers must take the direct path");
    assert_eq!((stats.width, stats.height), (1280, 800));

    // 6. Disconnect.
    control.disconnect("test done");
    tokio::time::sleep(Duration::from_millis(300)).await;

    // 7. Reconnect with no new pairing code — the whole point of pairing once.
    let io2 = h.client_connect().await;
    let (mut video_rx2, _c2, control2) = io2.split();
    let got = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match video_rx2.recv().await {
                Some(stream_clientcore::VideoFrameOut::Frame { frame_id, .. }) => return Some(frame_id),
                Some(_) => continue,
                None => return None,
            }
        }
    })
    .await
    .expect("reconnect must produce video")
    .expect("stream must not close");
    let _ = got;
    control2.disconnect("done");
}

/// The same slice with direct links disabled on both sides: the session must
/// run through the relay (opaque forwarding, E2E-encrypted) and still stream
/// and reconnect. This is the path a hostile NAT forces in production.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_only_session_streams_and_reconnects() {
    let _ = tracing_subscriber::fmt().with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "info,stream_hostcore=debug,stream_relay=debug,stream_clientcore=debug".into())).try_init();
    stream_hostcore::session::set_platform_factory(test_platform);
    let h = harness::Harness::start_with(harness::Options { allow_direct: false, ..Default::default() }).await;
    let code = h.host_start_pairing().await;
    h.client_pair(&code).await;

    for round in 0..2 {
        let io = h.client_connect().await;
        let (mut video_rx, _cursor_rx, control) = io.split();
        let mut frames = 0;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while frames < 3 {
            match tokio::time::timeout_at(deadline, video_rx.recv()).await {
                Ok(Some(stream_clientcore::VideoFrameOut::Frame { frame_id, .. })) => {
                    control.ack_decoded(frame_id, 0, 1000);
                    control.ack_presented(frame_id, 0);
                    frames += 1;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        assert!(frames >= 3, "round {round}: expected video over the relay, got {frames} frames");
        assert_eq!(control.stats().link, "relayed", "round {round}: session must be relayed when direct is disabled");
        control.disconnect("relay round done");
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// The onboarding path a phone with no computers actually takes: the *client*
/// issues the code, the command carries it to a machine that has no host yet,
/// and the host that runs it pairs itself and starts streaming — with nobody
/// reading six digits off a screen and nobody approving anything locally.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn enrollment_from_the_phone_pairs_and_streams() {
    let _ = tracing_subscriber::fmt().with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "info,stream_hostcore=debug,stream_clientcore=debug".into())).try_init();
    stream_hostcore::session::set_platform_factory(test_platform);
    let h = harness::Harness::start().await;

    // 1. The phone opens an enrollment and is handed a command to run.
    let (code, command) = h.client_start_enrollment().await;
    assert!(command.contains(&code), "the command must carry the code: {command}");
    assert!(command.starts_with("curl -fsSL https://install.test/i"), "unexpected command: {command}");

    // 2. That command runs on a computer, which claims the code. No six
    //    digits are ever shown, and nothing prompts for approval.
    h.host_claim_enrollment(&code).await;
    assert_eq!(h.host_paired_devices().len(), 1, "host remembers the phone");
    assert_eq!(h.client_known_hosts().len(), 1, "phone remembers the computer");

    // 3. The pairing is a real one: the computer streams immediately, with no
    //    further setup — which is the whole point of the flow.
    let io = h.client_connect().await;
    let (mut video_rx, _cursor, control) = io.split();
    let mut frames = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while frames < 3 {
        match tokio::time::timeout_at(deadline, video_rx.recv()).await {
            Ok(Some(stream_clientcore::VideoFrameOut::Frame { frame_id, .. })) => {
                control.ack_decoded(frame_id, 0, 1000);
                control.ack_presented(frame_id, 0);
                frames += 1;
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    assert!(frames >= 3, "an enrolled computer must stream, got {frames} frames");

    // 4. The code is spent: a second machine running the same command — a
    //    copy-pasted command in a chat log, say — gets nowhere.
    let reason = h.host_claim_enrollment_expecting_failure(&code).await;
    assert!(!reason.is_empty(), "a refused claim must say why");
    assert_eq!(h.client_known_hosts().len(), 1, "no second pairing appeared");

    control.disconnect("done");
}

/// The same enrollment, against a control plane that is actually deployed.
///
/// The edge service in `services/edge` is a second implementation of this
/// protocol in another language, so "the TypeScript tests pass" and "a real
/// Rust host can enroll through it" are different claims. This checks the
/// second one: real `Host` and `Client`, real `DeviceAuth` signing, the real
/// PAKE relayed through the real mailbox, over the internet.
///
/// Off by default — it needs the network and it writes to a live service.
///   STREAM_LIVE_API=https://stream.c0di.com ///     cargo test -p stream-hostcore --test vertical_slice -- --ignored live
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a deployed control plane; set STREAM_LIVE_API"]
async fn live_deployment_enrolls_and_streams() {
    let _ = tracing_subscriber::fmt().with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "info,stream_hostcore=debug,stream_clientcore=debug".into())).try_init();
    let Ok(api_base) = std::env::var("STREAM_LIVE_API") else {
        panic!("set STREAM_LIVE_API to the deployment to test, e.g. https://stream.c0di.com");
    };
    stream_hostcore::session::set_platform_factory(test_platform);
    let h = harness::Harness::start_with(harness::Options { allow_direct: true, api_base: Some(api_base), ..Default::default() }).await;

    let (code, command) = h.client_start_enrollment().await;
    // The deployment composes this itself, so it is the real command a user
    // would be shown — not one this test made up.
    assert!(command.contains(&code), "the command must carry the code: {command}");
    assert!(command.contains("/i | sh -s --"), "unexpected command shape: {command}");

    h.host_claim_enrollment(&code).await;
    assert_eq!(h.host_paired_devices().len(), 1);
    assert_eq!(h.client_known_hosts().len(), 1);

    // Both peers are on this machine, so the direct path is available even
    // though the deployment has no relay to fall back to.
    let io = h.client_connect().await;
    let (mut video_rx, _cursor, control) = io.split();
    let mut frames = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while frames < 3 {
        match tokio::time::timeout_at(deadline, video_rx.recv()).await {
            Ok(Some(stream_clientcore::VideoFrameOut::Frame { frame_id, .. })) => {
                control.ack_decoded(frame_id, 0, 1000);
                control.ack_presented(frame_id, 0);
                frames += 1;
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    assert!(frames >= 3, "expected video through the live deployment, got {frames} frames");
    assert_eq!(control.stats().link, "direct", "no relay is deployed, so this must be direct");
    control.disconnect("live test done");
    h.shutdown().await;
}

mod harness;

/// The reflexive half of NAT traversal, through the deployment that will
/// actually carry it.
///
/// `live_deployment_enrolls_and_streams` above binds loopback, so its peers
/// could always reach each other and its "direct" link proves nothing about
/// NAT. This one binds a real interface, discovers each peer's public address
/// from a real STUN server, and then checks the two things that have to be
/// true before a phone on mobile data can reach a host behind a home NAT:
///
///  1. the host's public address survives the round trip through the live
///     control plane — Rust `Candidates` → presence WebSocket → Durable Object
///     → HTTPS long-poll → client, with `reflexive` intact and not flattened
///     to `null` by either implementation of the protocol;
///  2. punching at *only* that address, with every local candidate withheld,
///     actually reaches the host.
///
/// (2) needs a router that hairpins, since both peers are behind the same NAT
/// here. Where that does not hold the test says so rather than quietly proving
/// less than it claims.
///
///   STREAM_LIVE_API=https://stream.c0di.com \
///     cargo test -p stream-hostcore --test vertical_slice -- --ignored reflexive --nocapture
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a deployed control plane and the internet; set STREAM_LIVE_API"]
async fn live_peers_reach_each_other_at_the_reflexive_address_the_deployment_carried() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "info,stream_hostcore=debug,stream_transport=debug".into()))
        .try_init();
    let Ok(api_base) = std::env::var("STREAM_LIVE_API") else {
        panic!("set STREAM_LIVE_API to the deployment to test, e.g. https://stream.c0di.com");
    };
    let stun: Vec<String> = stream_transport::stun::DEFAULT_STUN_SERVERS.iter().map(|s| s.to_string()).collect();

    stream_hostcore::session::set_platform_factory(test_platform);
    let h = harness::Harness::start_with(harness::Options {
        allow_direct: true,
        api_base: Some(api_base),
        // A real interface, not loopback: a socket bound to 127.0.0.1 cannot
        // reach a STUN server, so this test is meaningless without it.
        bind: "0.0.0.0:0".parse().unwrap(),
        stun_servers: stun.clone(),
    })
    .await;
    let (code, _command) = h.client_start_enrollment().await;
    h.host_claim_enrollment(&code).await;

    // Signal by hand rather than through `client_connect`, because the point is
    // to inspect the candidates that crossed the wire — which the session
    // driver, quite reasonably, keeps to itself.
    let (ep, mine) = stream_transport::endpoint::peer_endpoint_with_reflexive("0.0.0.0:0".parse().unwrap(), &stun, Duration::from_secs(5))
        .await
        .expect("endpoint");
    let my_reflexive = mine
        .and_then(|r| r.advertisable())
        .expect("this client learned no usable public address; check outbound UDP to port 3478");
    assert_public(my_reflexive, "client");

    let created = h
        .client
        .api
        .session_create(&stream_svc::SessionCreateRequest {
            host: h.host_device_id.clone(),
            // Local addresses withheld on purpose: the host is given nothing
            // but our public address to punch back at.
            candidates: stream_transport::Candidates { addrs: vec![], reflexive: Some(my_reflexive) },
        })
        .await
        .expect("the deployment opened a session");
    assert!(
        created.relay.is_none() && created.grant.is_none(),
        "this deployment has no relay, so both halves must be absent rather than a placeholder"
    );

    let mut answered = None;
    for _ in 0..3 {
        let got = h.client.api.session_get(&created.session_id, 10).await.expect("session poll");
        match got.state {
            stream_svc::SessionAnswerState::Answered => {
                answered = got.host_candidates;
                break;
            }
            stream_svc::SessionAnswerState::Rejected => panic!("the host declined the session"),
            stream_svc::SessionAnswerState::Pending => continue,
        }
    }
    let host_candidates = answered.expect("the host never answered through the deployment");
    let host_reflexive = host_candidates
        .reflexive
        .expect("the host advertised no reflexive address — this is the gap this test exists to catch");
    eprintln!("host advertised {host_reflexive} through the deployment (local: {:?})", host_candidates.addrs);
    assert_public(host_reflexive, "host");
    assert!(
        !host_candidates.addrs.contains(&host_reflexive),
        "the reflexive address is just a local interface address; nothing was translated"
    );

    if !hairpins(&stun).await {
        panic!(
            "the host's public address arrived through the deployment intact, but this router does not \
             hairpin UDP, so two peers behind it cannot punch to each other's public address. Run the \
             punch half from a second network."
        );
    }

    // Punch at the address the deployment handed us and nothing else.
    let link = stream_transport::direct::punch(
        ep,
        stream_transport::PunchRole::Client,
        stream_transport::Candidates { addrs: vec![], reflexive: Some(host_reflexive) },
        Duration::from_secs(15),
    )
    .await
    .expect("punching at the address the deployment carried reached the host");
    assert_eq!(link.kind(), stream_protocol::diagnostics::LinkKind::Direct);
    link.close("reflexive punch confirmed");
    h.shutdown().await;
}

/// A reflexive address is only worth advertising if a peer on the internet
/// could send to it. Everything here would be true of a LAN address too, which
/// is exactly the failure this catches.
fn assert_public(addr: std::net::SocketAddr, what: &str) {
    assert!(!addr.ip().is_loopback(), "{what} reflexive address is loopback: {addr}");
    assert!(!addr.ip().is_unspecified(), "{what} reflexive address is unspecified: {addr}");
    if let std::net::IpAddr::V4(v4) = addr.ip() {
        assert!(!v4.is_private(), "{what} reflexive address is RFC1918, so no STUN server saw it: {addr}");
    }
}

/// Does this router loop a packet addressed to its own public address back in?
/// Raw UDP, so a router that does not is reported as a router problem rather
/// than surfacing later as an unexplained QUIC timeout.
async fn hairpins(stun: &[String]) -> bool {
    let (Ok(a), Ok(b)) = (tokio::net::UdpSocket::bind("0.0.0.0:0").await, tokio::net::UdpSocket::bind("0.0.0.0:0").await) else {
        return false;
    };
    let (Some(ra), Some(rb)) = (
        stream_transport::stun::observe(&a, stun, Duration::from_secs(5)).await,
        stream_transport::stun::observe(&b, stun, Duration::from_secs(5)).await,
    ) else {
        return false;
    };
    for _ in 0..5 {
        let _ = a.send_to(b"hairpin", rb.addr).await;
        let _ = b.send_to(b"hairpin", ra.addr).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    let mut buf = [0u8; 64];
    tokio::time::timeout(Duration::from_secs(2), a.recv_from(&mut buf)).await.is_ok()
}
