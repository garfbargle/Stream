//! End-to-end relay tests: two peers attach with signed grants and exchange
//! traffic on independent channels; bad grants and duplicate roles are refused.

use bytes::Bytes;
use std::sync::Arc;
use std::time::Duration;
use stream_crypto::token::{GrantRole, RelayGrant};
use stream_crypto::{ChannelKeys, Handshake, HandshakeRole, Identity};
use stream_protocol::diagnostics::LinkKind;
use stream_protocol::{ChannelId, SessionId};
use stream_transport::relay::{attach, RelayAttach};
use stream_transport::Link;

/// Start an in-process relay; returns its address and the service identity.
async fn start_relay() -> (std::net::SocketAddr, Identity, rustls_pki_types::CertificateDer<'static>) {
    let service = Identity::generate();
    let generated = rcgen::generate_simple_self_signed(vec!["stream-relay".to_string()]).unwrap();
    let cert = rustls_pki_types::CertificateDer::from(generated.cert.der().to_vec());
    let key = rustls_pki_types::PrivateKeyDer::try_from(generated.key_pair.serialize_der()).unwrap();
    let cfg = stream_transport::endpoint::relay_server_config(cert.clone(), key).unwrap();
    let ep = quinn::Endpoint::server(cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = ep.local_addr().unwrap();
    let registry = Arc::new(stream_relay::session::Registry::new(8, 0));
    let public = service.public();
    tokio::spawn(async move {
        while let Some(inc) = ep.accept().await {
            let registry = registry.clone();
            tokio::spawn(async move {
                if let Ok(conn) = inc.await {
                    let _ = stream_relay::session::handle_connection(conn, registry, public).await;
                }
            });
        }
    });
    (addr, service, cert)
}

async fn attach_peer(
    addr: std::net::SocketAddr,
    cert: rustls_pki_types::CertificateDer<'static>,
    grant: RelayGrant,
) -> stream_transport::Result<Arc<Link>> {
    let ep = stream_transport::endpoint::peer_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
    let cfg = stream_transport::endpoint::relay_client_config(Some(cert)).unwrap();
    attach(
        &ep,
        cfg,
        RelayAttach { addr, server_name: "stream-relay".into(), grant, peer_timeout: Duration::from_secs(10) },
    )
    .await
}

fn grants(service: &Identity, sid: SessionId, host: &Identity, client: &Identity) -> (RelayGrant, RelayGrant) {
    let exp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 60;
    (
        RelayGrant::issue(service, sid, host.device_id(), GrantRole::Host, exp),
        RelayGrant::issue(service, sid, client.device_id(), GrantRole::Client, exp),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relays_streams_and_datagrams_both_ways() {
    let (addr, service, cert) = start_relay().await;
    let (host_id, client_id) = (Identity::generate(), Identity::generate());
    let sid = SessionId(rand::random());
    let (hg, cg) = grants(&service, sid, &host_id, &client_id);

    let host_fut = attach_peer(addr, cert.clone(), hg);
    let client_fut = attach_peer(addr, cert.clone(), cg);
    let (host, client) = tokio::join!(host_fut, client_fut);
    let (host, client) = (host.unwrap(), client.unwrap());
    assert_eq!(host.kind(), LinkKind::Relayed);

    // End-to-end Noise through the relay: it cannot read any of this.
    let mut hc = Handshake::new(HandshakeRole::Initiator, &client_id, Some(&host_id.public()), sid).unwrap();
    let mut hh = Handshake::new(HandshakeRole::Responder, &host_id, Some(&client_id.public()), sid).unwrap();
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
    let mut c_ctrl = client.take_receiver(ChannelId::Control).unwrap();

    // Reliable channel, client → host.
    let mut h_input = host.take_receiver(ChannelId::Input).unwrap();
    client.send(ChannelId::Input, Bytes::from_static(b"keypress")).unwrap();
    let got = tokio::time::timeout(Duration::from_secs(5), h_input.recv()).await.unwrap().unwrap();
    assert_eq!(got, Bytes::from_static(b"keypress"));

    // Datagram channel, host → client.
    let mut c_video = client.take_receiver(ChannelId::Video).unwrap();
    for _ in 0..20 {
        host.send(ChannelId::Video, Bytes::from_static(b"frame")).unwrap();
    }
    let got = tokio::time::timeout(Duration::from_secs(5), c_video.recv()).await.unwrap().unwrap();
    assert_eq!(got, Bytes::from_static(b"frame"));

    // Reliable channel, host → client.
    host.send(ChannelId::Control, Bytes::from_static(b"hello")).unwrap();
    let got = tokio::time::timeout(Duration::from_secs(5), c_ctrl.recv()).await.unwrap().unwrap();
    assert_eq!(got, Bytes::from_static(b"hello"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_forged_grant() {
    let (addr, _service, cert) = start_relay().await;
    let impostor = Identity::generate();
    let device = Identity::generate();
    let exp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 60;
    // Signed by the wrong key.
    let bad = RelayGrant::issue(&impostor, SessionId(rand::random()), device.device_id(), GrantRole::Client, exp);
    let err = attach_peer(addr, cert, bad).await.unwrap_err();
    assert!(matches!(err, stream_transport::TransportError::Rejected(_)), "{err:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rejects_duplicate_role() {
    let (addr, service, cert) = start_relay().await;
    let (host_id, client_id) = (Identity::generate(), Identity::generate());
    let sid = SessionId(rand::random());
    let (hg, cg) = grants(&service, sid, &host_id, &client_id);
    let hg2 = hg.clone();

    let first = attach_peer(addr, cert.clone(), hg);
    let second = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        attach_peer(addr, cert.clone(), hg2).await
    };
    let third = async {
        tokio::time::sleep(Duration::from_millis(400)).await;
        attach_peer(addr, cert.clone(), cg).await
    };
    let (_first, second, _third) = tokio::join!(first, second, third);
    assert!(matches!(second, Err(stream_transport::TransportError::Rejected(_))), "{second:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_expired_grant() {
    let (addr, service, cert) = start_relay().await;
    let device = Identity::generate();
    let expired = RelayGrant::issue(&service, SessionId(rand::random()), device.device_id(), GrantRole::Client, 1);
    let err = attach_peer(addr, cert, expired).await.unwrap_err();
    assert!(matches!(err, stream_transport::TransportError::Rejected(_)), "{err:?}");
}
