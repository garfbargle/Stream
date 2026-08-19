//! Degraded-network behaviour. These tests assert the non-negotiable property:
//! interactive traffic stays responsive while video saturates the link, and
//! freshness policies drop stale work instead of accumulating latency.

use bytes::Bytes;
use std::sync::Arc;
use std::time::{Duration, Instant};
use stream_crypto::{ChannelKeys, Handshake, HandshakeRole, Identity};
use stream_protocol::diagnostics::LinkKind;
use stream_protocol::input::{InputEvent, InputMessage, Modifiers};
use stream_protocol::{ChannelId, EventId, SessionId};
use stream_transport::endpoint::peer_endpoint;
use stream_transport::Link;

type Pair = (Arc<Link>, Arc<Link>, tokio::sync::mpsc::Receiver<Bytes>, tokio::sync::mpsc::Receiver<Bytes>);

/// These tests measure wall-clock latency while deliberately saturating CPU
/// and the loopback path. Run concurrently (the default for one test binary)
/// they contend with *each other's* floods and the numbers stop meaning
/// anything about the transport, so each takes this lock for its duration.
static SERIAL: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

async fn secured_pair() -> Pair {
    let a = peer_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
    let b = peer_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr_b = b.local_addr().unwrap();
    let accept = tokio::spawn(async move { b.accept().await.unwrap().await.unwrap() });
    let ca = a.connect(addr_b, "stream-peer").unwrap().await.unwrap();
    let cb = accept.await.unwrap();
    let (client, host) = (Link::new(ca, LinkKind::Direct), Link::new(cb, LinkKind::Direct));

    let ci = Identity::generate();
    let hi = Identity::generate();
    let sid = SessionId([7; 16]);
    let mut hc = Handshake::new(HandshakeRole::Initiator, &ci, Some(&hi.public()), sid).unwrap();
    let mut hh = Handshake::new(HandshakeRole::Responder, &hi, Some(&ci.public()), sid).unwrap();
    let mut c_hs = client.take_receiver(ChannelId::Handshake).unwrap();
    let mut h_hs = host.take_receiver(ChannelId::Handshake).unwrap();
    client.send(ChannelId::Handshake, hc.write_message().unwrap().into()).unwrap();
    hh.read_message(&h_hs.recv().await.unwrap()).unwrap();
    host.send(ChannelId::Handshake, hh.write_message().unwrap().into()).unwrap();
    hc.read_message(&c_hs.recv().await.unwrap()).unwrap();
    client.send(ChannelId::Handshake, hc.write_message().unwrap().into()).unwrap();
    hh.read_message(&h_hs.recv().await.unwrap()).unwrap();
    client.secure(ChannelKeys::derive(&hc.finish().unwrap()));
    host.secure(ChannelKeys::derive(&hh.finish().unwrap()));
    let c_ctrl = client.take_receiver(ChannelId::Control).unwrap();
    let h_ctrl = host.take_receiver(ChannelId::Control).unwrap();
    (client, host, c_ctrl, h_ctrl)
}

/// Latency distribution of a batch of interactive round trips.
///
/// Starvation — input queued behind bulk/video — inflates *every* sample, so
/// the decisive assertion is on the 90th percentile; a single wall-clock
/// outlier from the OS scheduler on a busy dev machine is reported, and only
/// loosely bounded, but does not decide the test.
struct Latencies(Vec<Duration>);
impl Latencies {
    fn p(&self, pct: usize) -> Duration {
        let mut v = self.0.clone();
        v.sort();
        v[(v.len() * pct / 100).min(v.len() - 1)]
    }
    fn worst(&self) -> Duration {
        self.0.iter().copied().max().unwrap_or_default()
    }
    fn assert_within(&self, what: &str, p90: Duration, worst: Duration) {
        eprintln!("{what}: p50={:?} p90={:?} worst={:?}", self.p(50), self.p(90), self.worst());
        assert!(self.p(90) < p90, "{what}: p90 latency degraded under congestion: {:?} (bound {p90:?})", self.p(90));
        assert!(self.worst() < worst, "{what}: a message was starved: worst {:?} (bound {worst:?})", self.worst());
    }
}

fn key_event(id: u32) -> Bytes {
    InputMessage {
        id: EventId(id),
        client_ts_us: id,
        event: InputEvent::Key { code: stream_input::hid::A, down: true, repeat: false, mods: Modifiers::NONE },
    }
    .encode()
}

/// Keyboard events must arrive, in order, none lost, while video floods and a
/// bulk file transfer runs on the same connection.
///
/// Video alone costs input nothing measurable (`link.rs::input_is_not_blocked_by_video_flood`,
/// ~65 µs p90). Bulk *stream* data is different: once QUIC has handed packets
/// to the socket they are FIFO, so an input packet waits behind whatever bulk
/// bytes are already in the pipe — priorities only order what has not been
/// sent yet. On loopback (cwnd effectively unbounded, 1.25 MB stream window)
/// that is ~45 ms; shrinking the window to 256 KB brings it to ~3 ms, so the
/// delay is exactly bulk-bytes-in-flight ÷ pipe rate. Bounding that properly
/// means pacing bulk transfers against the measured delivery rate, which lands
/// with file-transfer wiring (docs/streaming.md, "Bulk traffic"). Until then
/// this test pins the honest current bound and, above all, ordering and
/// no-loss.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keyboard_survives_video_and_file_congestion() {
    let _serial = SERIAL.lock();
    let (client, host, _c_ctrl, _h_ctrl) = secured_pair().await;
    let mut h_input = host.take_receiver(ChannelId::Input).unwrap();
    let mut c_video = client.take_receiver(ChannelId::Video).unwrap();
    let mut h_extra = host.take_extra_streams().unwrap();

    // Video flood (datagrams) + bulk file transfer (its own stream).
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let video = {
        let host = host.clone();
        let stop = stop.clone();
        tokio::spawn(async move {
            let payload = Bytes::from(vec![7u8; 1100]);
            let mut n = 0u64;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = host.send(ChannelId::Video, payload.clone());
                n += 1;
                if n % 64 == 0 {
                    tokio::task::yield_now().await;
                }
            }
            n
        })
    };
    let file = {
        let client = client.clone();
        let stop = stop.clone();
        tokio::spawn(async move {
            let mut w = client.open_extra_stream(ChannelId::File).await.unwrap();
            let chunk = vec![3u8; 64 * 1024];
            let mut n = 0u64;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                if w.write(&chunk).await.is_err() {
                    break;
                }
                n += 1;
            }
            n
        })
    };
    // Drain both so the senders keep pushing.
    let drain_video = tokio::spawn(async move {
        let mut got = 0u64;
        while let Ok(Some(_)) = tokio::time::timeout(Duration::from_millis(400), c_video.recv()).await {
            got += 1;
        }
        got
    });
    let drain_file = tokio::spawn(async move {
        let mut bytes = 0u64;
        if let Some(mut es) = h_extra.recv().await {
            while let Ok(Some(f)) = es.reader.next().await {
                bytes += f.len() as u64;
            }
        }
        bytes
    });

    tokio::time::sleep(Duration::from_millis(250)).await;

    // 100 keystrokes under full load: every one must arrive, in order, fast.
    let mut lat = Latencies(Vec::with_capacity(100));
    for i in 1..=100u32 {
        let t = Instant::now();
        client.send(ChannelId::Input, key_event(i)).unwrap();
        let got = tokio::time::timeout(Duration::from_secs(2), h_input.recv())
            .await
            .expect("keystroke must not be starved by bulk traffic")
            .unwrap();
        let decoded = InputMessage::decode(&got).unwrap();
        assert_eq!(decoded.id, EventId(i), "keystrokes must arrive in order and none may be dropped");
        lat.0.push(t.elapsed());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let video_sent = video.await.unwrap();
    let file_chunks = file.await.unwrap();
    let video_got = drain_video.await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), drain_file).await;

    eprintln!("video sent={video_sent} recv={video_got}, file chunks={file_chunks}");
    assert!(video_sent > 500, "video flood was too weak to be a real test ({video_sent})");
    assert!(file_chunks > 0, "file transfer did not run");
    lat.assert_within("keystrokes under video+file flood", Duration::from_millis(100), Duration::from_millis(750));
}

/// Video datagrams are freshness traffic: under sustained overload the sender
/// drops rather than growing an unbounded backlog.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn video_drops_instead_of_queueing_without_end() {
    let _serial = SERIAL.lock();
    let (client, host, _c_ctrl, _h_ctrl) = secured_pair().await;
    let mut c_video = client.take_receiver(ChannelId::Video).unwrap();

    let payload = Bytes::from(vec![1u8; 1100]);
    for _ in 0..20_000 {
        let _ = host.send(ChannelId::Video, payload.clone());
    }
    // The send queue is bounded (depth 2 for the Fresh class), so the vast
    // majority of that burst was discarded at the queue rather than buffered.
    let stats = host.stats();
    let video_queue = stats.queues.iter().find(|(c, _)| *c == ChannelId::Video).map(|(_, q)| *q).unwrap();
    assert!(video_queue.depth <= 2, "video queue grew to {}", video_queue.depth);
    assert!(video_queue.dropped > 1000, "expected stale frames to be dropped, got {}", video_queue.dropped);

    // The link still works afterwards: freshness dropping is not a failure mode.
    tokio::time::sleep(Duration::from_millis(100)).await;
    while c_video.try_recv().is_ok() {}
    host.send(ChannelId::Video, Bytes::from_static(b"newest")).unwrap();
    let got = tokio::time::timeout(Duration::from_secs(2), c_video.recv()).await.unwrap().unwrap();
    assert_eq!(got, Bytes::from_static(b"newest"));
}

/// Control traffic (session commands) is never starved by video either.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn control_channel_stays_responsive() {
    let _serial = SERIAL.lock();
    let (client, host, _c_ctrl, mut h_ctrl) = secured_pair().await;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flood = {
        let host = host.clone();
        let stop = stop.clone();
        tokio::spawn(async move {
            let payload = Bytes::from(vec![9u8; 1100]);
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = host.send(ChannelId::Video, payload.clone());
                tokio::task::yield_now().await;
            }
        })
    };
    tokio::time::sleep(Duration::from_millis(150)).await;
    let mut lat = Latencies(Vec::with_capacity(20));
    for i in 0..20u32 {
        let t = Instant::now();
        let msg = Bytes::from(format!("resize-{i}"));
        client.send(ChannelId::Control, msg.clone()).unwrap();
        let got = tokio::time::timeout(Duration::from_secs(2), h_ctrl.recv()).await.unwrap().unwrap();
        assert_eq!(got, msg);
        lat.0.push(t.elapsed());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = flood.await;
    lat.assert_within("control under video flood", Duration::from_millis(50), Duration::from_millis(750));
}
