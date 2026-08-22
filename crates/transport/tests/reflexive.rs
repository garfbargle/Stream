//! Reflexive discovery and hole punching over a path that is not loopback.
//!
//! Every other direct-connectivity test binds `127.0.0.1` and punches between
//! two sockets that could always reach each other. Those tests prove the
//! adoption protocol; they prove exactly nothing about NAT traversal, and they
//! would pass unchanged if `Candidates.reflexive` were never populated — which
//! is precisely how it stayed empty for so long.
//!
//! So this test refuses to look at local addresses at all. Each peer is told
//! *only* the other's server-reflexive address, learned from a real STUN
//! server. Packets therefore have to leave the machine, be translated by the
//! NAT, and come back in through the mapping the other socket's probe opened.
//! If reflexive discovery reports the wrong address, or reports one it cannot
//! actually receive on, there is no second address to fall back to and this
//! fails.
//!
//! It needs the internet, so it is `#[ignore]`d like the other live tests:
//!   cargo test -p stream-transport --test reflexive -- --ignored --nocapture

use bytes::Bytes;
use std::net::SocketAddr;
use std::time::Duration;
use stream_protocol::ChannelId;
use stream_transport::endpoint::peer_endpoint_with_reflexive;
use stream_transport::stun::{Mapping, DEFAULT_STUN_SERVERS};
use stream_transport::{direct, Candidates, PunchRole};

fn servers() -> Vec<String> {
    match std::env::var("STREAM_STUN") {
        Ok(v) if !v.trim().is_empty() => v.split(',').map(|s| s.trim().to_string()).collect(),
        _ => DEFAULT_STUN_SERVERS.iter().map(|s| s.to_string()).collect(),
    }
}

/// A reflexive address is only interesting if it is somewhere a peer on the
/// internet could send to. Catching this is the difference between "we asked a
/// STUN server" and "we asked something that answered with our own LAN address".
fn assert_public(addr: SocketAddr, what: &str) {
    let ip = addr.ip();
    assert!(!ip.is_loopback(), "{what} reflexive address is loopback: {addr}");
    assert!(!ip.is_unspecified(), "{what} reflexive address is unspecified: {addr}");
    if let std::net::IpAddr::V4(v4) = ip {
        assert!(!v4.is_private(), "{what} reflexive address is RFC1918, so no STUN server saw it: {addr}");
        assert!(!v4.is_link_local(), "{what} reflexive address is link-local: {addr}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the internet and a reachable STUN server"]
async fn stun_reports_a_public_address_for_the_socket_quinn_will_use() {
    let (ep, reflexive) = peer_endpoint_with_reflexive("0.0.0.0:0".parse().unwrap(), &servers(), Duration::from_secs(5))
        .await
        .expect("endpoint");
    let r = reflexive.expect("no STUN server answered; this test needs outbound UDP to port 3478");
    let local = ep.local_addr().unwrap();
    eprintln!("local {local} -> reflexive {} ({:?})", r.addr, r.mapping);
    assert_public(r.addr, "our");

    // The mapped port is the NAT's choice, not ours. Asserting it differs from
    // the local port would be wrong (a 1:1 NAT may preserve it), but the
    // *address* must not be one of ours, or nothing was translated and the
    // answer came from somewhere that is not a STUN server.
    assert_ne!(r.addr.ip(), local.ip(), "reflexive address equals the bind address");

    // Two servers, so this says something about the NAT rather than one server.
    assert_ne!(r.mapping, Mapping::Unconfirmed, "only one STUN server answered; the mapping is uncorroborated");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the internet and a NAT that hairpins"]
async fn two_peers_punch_knowing_only_each_other_s_reflexive_address() {
    let servers = servers();
    let bind: SocketAddr = "0.0.0.0:0".parse().unwrap();
    let (host_ep, host_r) = peer_endpoint_with_reflexive(bind, &servers, Duration::from_secs(5)).await.expect("host endpoint");
    let (client_ep, client_r) = peer_endpoint_with_reflexive(bind, &servers, Duration::from_secs(5)).await.expect("client endpoint");
    let host_r = host_r.expect("host learned no reflexive address");
    let client_r = client_r.expect("client learned no reflexive address");
    eprintln!("host reflexive {} ({:?})", host_r.addr, host_r.mapping);
    eprintln!("client reflexive {} ({:?})", client_r.addr, client_r.mapping);
    assert_public(host_r.addr, "host");
    assert_public(client_r.addr, "client");

    // A NAT that allocates per destination cannot be punched through from
    // anywhere, and saying so is the honest result: the code is fine, the
    // network is not, and this deployment needs a relay. Reporting it as a
    // pass would be the loopback trap in a new costume, so it is neither.
    if host_r.mapping == Mapping::AddressDependent || client_r.mapping == Mapping::AddressDependent {
        panic!(
            "this network allocates a NAT mapping per destination (address-dependent / \"symmetric\"), \
             so no reflexive candidate can work here and hole punching cannot be tested from it. \
             Reflexive discovery itself is covered by the other test in this file."
        );
    }

    // Punching between two sockets behind the *same* NAT only works if that NAT
    // hairpins — loops a packet addressed to its own external address back in.
    // Check that with two throwaway sockets first, so a router that does not
    // hairpin is reported as such instead of surfacing as a mysterious QUIC
    // timeout twenty seconds later.
    if !hairpins().await {
        panic!(
            "this router does not hairpin UDP, so two peers behind it cannot reach each other \
             at their own public address. Run this from two different networks, or from a host \
             with a public address, to exercise the punch."
        );
    }

    // The whole point: no local addresses, no fallback. `addrs` is empty and
    // `reflexive` is the only thing either side can aim at.
    let host = tokio::spawn(direct::punch(
        host_ep,
        PunchRole::Host,
        Candidates { addrs: vec![], reflexive: Some(client_r.addr) },
        Duration::from_secs(15),
    ));
    let client = tokio::spawn(direct::punch(
        client_ep,
        PunchRole::Client,
        Candidates { addrs: vec![], reflexive: Some(host_r.addr) },
        Duration::from_secs(15),
    ));
    let host_link = host.await.unwrap().expect("host adopts a link punched to a reflexive address");
    let client_link = client.await.unwrap().expect("client punches to a reflexive address");

    // Bytes crossing is the only proof that matters: both sides could hold a
    // live connection and still be on different ones.
    let mut host_rx = host_link.take_receiver(ChannelId::Handshake).unwrap();
    client_link.send(ChannelId::Handshake, Bytes::from_static(b"punched")).unwrap();
    let got = tokio::time::timeout(Duration::from_secs(5), host_rx.recv()).await.expect("frame arrives").expect("channel open");
    assert_eq!(got.as_ref(), b"punched");
}

/// Do two sockets behind this NAT reach each other at their public addresses?
///
/// Deliberately raw UDP rather than QUIC: this answers a question about the
/// router, and mixing it with a QUIC handshake would confuse "the network
/// cannot do this" with "the punch logic is broken".
async fn hairpins() -> bool {
    let Ok(sa) = tokio::net::UdpSocket::bind("0.0.0.0:0").await else { return false };
    let Ok(sb) = tokio::net::UdpSocket::bind("0.0.0.0:0").await else { return false };
    // These sockets have their own mappings, distinct from the peers' own, so
    // ask for them rather than reusing addresses that belong to other sockets.
    let servers = servers();
    let (Some(ra), Some(rb)) = (
        stream_transport::stun::observe(&sa, &servers, Duration::from_secs(5)).await,
        stream_transport::stun::observe(&sb, &servers, Duration::from_secs(5)).await,
    ) else {
        return false;
    };
    for _ in 0..5 {
        let _ = sa.send_to(b"hairpin", rb.addr).await;
        let _ = sb.send_to(b"hairpin", ra.addr).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    let mut buf = [0u8; 64];
    tokio::time::timeout(Duration::from_secs(2), sa.recv_from(&mut buf)).await.is_ok()
}
