//! Direct connectivity. The critical property is that both peers end up on the
//! *same* connection even though both are dialing (hole punching), so traffic
//! actually flows.

use bytes::Bytes;
use std::time::Duration;
use stream_protocol::ChannelId;
use stream_transport::endpoint::peer_endpoint;
use stream_transport::{direct, Candidates, PunchRole};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn both_peers_adopt_the_same_connection() {
    let host_ep = peer_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
    let client_ep = peer_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
    let host_addr = host_ep.local_addr().unwrap();
    let client_addr = client_ep.local_addr().unwrap();

    // Each side is told the other's address, exactly as signaling would.
    let host = tokio::spawn(direct::punch(
        host_ep,
        PunchRole::Host,
        Candidates { addrs: vec![client_addr], reflexive: None },
        Duration::from_secs(10),
    ));
    let client = tokio::spawn(direct::punch(
        client_ep,
        PunchRole::Client,
        Candidates { addrs: vec![host_addr], reflexive: None },
        Duration::from_secs(10),
    ));
    let host_link = host.await.unwrap().expect("host adopts a link");
    let client_link = client.await.unwrap().expect("client establishes a link");

    // The decisive assertion: bytes cross. If the two sides had kept different
    // connections both would still be "connected" and this would hang.
    //
    // The handshake channel is used because it is the one channel that carries
    // plaintext — every other channel waits for session keys, which is exactly
    // what the real session establishes next.
    let mut host_rx = host_link.take_receiver(ChannelId::Handshake).unwrap();
    client_link.send(ChannelId::Handshake, Bytes::from_static(b"same-connection")).unwrap();
    let got = tokio::time::timeout(Duration::from_secs(5), host_rx.recv()).await.expect("traffic must flow").unwrap();
    assert_eq!(got, Bytes::from_static(b"same-connection"));

    let mut client_rx = client_link.take_receiver(ChannelId::Handshake).unwrap();
    host_link.send(ChannelId::Handshake, Bytes::from_static(b"reverse")).unwrap();
    let got = tokio::time::timeout(Duration::from_secs(5), client_rx.recv()).await.unwrap().unwrap();
    assert_eq!(got, Bytes::from_static(b"reverse"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_without_candidates_fails_fast() {
    let ep = peer_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
    let err = direct::punch(ep, PunchRole::Client, Candidates::default(), Duration::from_secs(5))
        .await
        .unwrap_err();
    assert!(matches!(err, stream_transport::TransportError::NoCandidates), "{err:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreachable_peer_times_out_rather_than_hanging() {
    let ep = peer_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
    // Port 1 on loopback: nothing listens there.
    let err = direct::punch(
        ep,
        PunchRole::Client,
        Candidates { addrs: vec!["127.0.0.1:1".parse().unwrap()], reflexive: None },
        Duration::from_secs(2),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, stream_transport::TransportError::Timeout), "{err:?}");
}
