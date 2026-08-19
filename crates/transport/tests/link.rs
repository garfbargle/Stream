use bytes::Bytes;
use std::sync::Arc;
use std::time::{Duration, Instant};
use stream_crypto::{ChannelKeys, Handshake, HandshakeRole, Identity};
use stream_protocol::diagnostics::LinkKind;
use stream_protocol::{ChannelId, SessionId};
use stream_transport::endpoint::peer_endpoint;
use stream_transport::Link;

async fn pair() -> (Arc<Link>, Arc<Link>) {
    let a = peer_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
    let b = peer_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr_b = b.local_addr().unwrap();
    let accept = tokio::spawn(async move { b.accept().await.unwrap().await.unwrap() });
    let ca = a.connect(addr_b, "stream-peer").unwrap().await.unwrap();
    let cb = accept.await.unwrap();
    (Link::new(ca, LinkKind::Direct), Link::new(cb, LinkKind::Direct))
}

/// Run Noise over the Control channel and secure both links.
async fn secure(client: &Arc<Link>, host: &Arc<Link>) -> (tokio::sync::mpsc::Receiver<Bytes>, tokio::sync::mpsc::Receiver<Bytes>) {
    let ci = Identity::generate();
    let hi = Identity::generate();
    let sid = SessionId([1; 16]);
    let mut hc = Handshake::new(HandshakeRole::Initiator, &ci, Some(&hi.public()), sid).unwrap();
    let mut hh = Handshake::new(HandshakeRole::Responder, &hi, Some(&ci.public()), sid).unwrap();
    let mut c_hs = client.take_receiver(ChannelId::Handshake).unwrap();
    let mut h_hs = host.take_receiver(ChannelId::Handshake).unwrap();
    client.send(ChannelId::Handshake, hc.write_message().unwrap().into()).unwrap();
    let m1 = h_hs.recv().await.unwrap();
    hh.read_message(&m1).unwrap();
    host.send(ChannelId::Handshake, hh.write_message().unwrap().into()).unwrap();
    let m2 = c_hs.recv().await.unwrap();
    hc.read_message(&m2).unwrap();
    client.send(ChannelId::Handshake, hc.write_message().unwrap().into()).unwrap();
    let m3 = h_hs.recv().await.unwrap();
    hh.read_message(&m3).unwrap();
    client.secure(ChannelKeys::derive(&hc.finish().unwrap()));
    host.secure(ChannelKeys::derive(&hh.finish().unwrap()));
    // Control receivers are untouched: Control is encrypted from its first byte.
    (
        client.take_receiver(ChannelId::Control).unwrap(),
        host.take_receiver(ChannelId::Control).unwrap(),
    )
}

#[tokio::test]
async fn encrypted_roundtrip_all_channel_kinds() {
    let (c, h) = pair().await;
    let (mut c_ctrl, mut h_ctrl) = secure(&c, &h).await;
    // stream channel after securing
    c.send(ChannelId::Control, Bytes::from_static(b"hello")).unwrap();
    assert_eq!(h_ctrl.recv().await.unwrap(), Bytes::from_static(b"hello"));
    h.send(ChannelId::Control, Bytes::from_static(b"back")).unwrap();
    assert_eq!(c_ctrl.recv().await.unwrap(), Bytes::from_static(b"back"));
    // datagram channel
    let mut c_video = c.take_receiver(ChannelId::Video).unwrap();
    h.send(ChannelId::Video, Bytes::from_static(b"frame")).unwrap();
    assert_eq!(tokio::time::timeout(Duration::from_secs(2), c_video.recv()).await.unwrap().unwrap(), Bytes::from_static(b"frame"));
    // extra (file) stream
    let mut extras = h.take_extra_streams().unwrap();
    let mut w = c.open_extra_stream(ChannelId::File).await.unwrap();
    w.write(b"chunk-1").await.unwrap();
    w.write(b"chunk-2").await.unwrap();
    w.finish().await.unwrap();
    let mut es = extras.recv().await.unwrap();
    assert_eq!(es.channel, ChannelId::File);
    assert_eq!(es.reader.next().await.unwrap().unwrap(), Bytes::from_static(b"chunk-1"));
    assert_eq!(es.reader.next().await.unwrap().unwrap(), Bytes::from_static(b"chunk-2"));
    assert!(es.reader.next().await.unwrap().is_none());
}

/// The defining test: input round-trips stay fast while video saturates the link.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn input_is_not_blocked_by_video_flood() {
    let (c, h) = pair().await;
    let _ = secure(&c, &h).await;
    let mut h_input = h.take_receiver(ChannelId::Input).unwrap();
    let mut c_video = c.take_receiver(ChannelId::Video).unwrap();
    // Flood: host pushes 1 KB video datagrams as fast as it can for the test duration.
    let flood = {
        let h = h.clone();
        tokio::spawn(async move {
            let payload = Bytes::from(vec![0u8; 1100]);
            let end = Instant::now() + Duration::from_millis(1500);
            let mut n = 0u64;
            while Instant::now() < end {
                let _ = h.send(ChannelId::Video, payload.clone());
                n += 1;
                if n % 64 == 0 {
                    tokio::task::yield_now().await;
                }
            }
            n
        })
    };
    // Also drain video on the client (like a decoder would).
    let drain = tokio::spawn(async move {
        let mut got = 0u64;
        while let Ok(Some(_)) = tokio::time::timeout(Duration::from_millis(500), c_video.recv()).await {
            got += 1;
        }
        got
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    // Measure input one-way latency under load. Starvation (input queued
    // behind video) inflates every sample, so the decisive bound is on the
    // 90th percentile; the worst case is reported and only loosely bounded,
    // because a single OS scheduling hiccup on a busy machine is not a
    // transport property.
    let mut lat = Vec::with_capacity(50);
    for i in 0..50u32 {
        let t = Instant::now();
        c.send(ChannelId::Input, Bytes::from(i.to_le_bytes().to_vec())).unwrap();
        let got = tokio::time::timeout(Duration::from_secs(2), h_input.recv()).await.expect("input must arrive").unwrap();
        assert_eq!(u32::from_le_bytes(got[..4].try_into().unwrap()), i);
        lat.push(t.elapsed());
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let sent = flood.await.unwrap();
    let got = drain.await.unwrap();
    lat.sort();
    let (p50, p90, worst) = (lat[25], lat[45], lat[49]);
    eprintln!("video sent={sent} delivered={got} input p50={p50:?} p90={p90:?} worst={worst:?}");
    assert!(sent > 1000, "flood did not saturate ({sent})");
    assert!(p90 < Duration::from_millis(50), "input latency degraded under video load: p90 {p90:?}");
    assert!(worst < Duration::from_millis(750), "an input message was starved by video: worst {worst:?}");
}
