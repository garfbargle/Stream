//! QUIC endpoint construction.
//!
//! Direct peer links use ephemeral self-signed certificates and skip TLS
//! verification: authentication is provided end-to-end by the Noise handshake
//! (`stream-crypto`), which the relay/hop TLS cannot influence. Relay links
//! verify the relay's certificate normally (or a pinned dev cert).

use crate::{Result, TransportError};
use quinn::{ClientConfig, Endpoint, ServerConfig, TransportConfig};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

fn transport_config() -> Arc<TransportConfig> {
    let mut t = TransportConfig::default();
    t.max_idle_timeout(Some(Duration::from_secs(15).try_into().unwrap()));
    t.keep_alive_interval(Some(Duration::from_secs(3)));
    // Datagrams: the real ceiling is `link::DATAGRAM_PAYLOAD_CEILING`, which we
    // enforce ourselves so drops are counted and quinn's own drop path is never
    // entered (see `link.rs`). This buffer is sized well above that ceiling so
    // quinn's internal accounting stays far from its limit.
    t.datagram_send_buffer_size(crate::link::DATAGRAM_SEND_BUFFER);
    t.datagram_receive_buffer_size(Some(2 * 1024 * 1024));
    // Plenty of concurrent uni streams: one per channel + file transfers.
    t.max_concurrent_uni_streams(256u32.into());
    t.max_concurrent_bidi_streams(16u32.into());
    t.initial_rtt(Duration::from_millis(50));
    Arc::new(t)
}

fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Self-signed cert for a peer endpoint (direct links).
pub fn self_signed() -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
    let cert = rcgen::generate_simple_self_signed(vec!["stream-peer".into()]).expect("rcgen");
    let key = PrivateKeyDer::Pkcs8(cert.key_pair.serialize_der().into());
    (cert.cert.der().clone(), key)
}

/// Accepts any certificate. Only used for direct peer links, where Noise
/// authenticates the peer end-to-end.
#[derive(Debug)]
struct AcceptAny(Arc<rustls::crypto::CryptoProvider>);
impl rustls::client::danger::ServerCertVerifier for AcceptAny {
    fn verify_server_cert(&self, _: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], _: UnixTime) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &rustls::DigitallySignedStruct) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &rustls::DigitallySignedStruct) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Server config for accepting direct peer connections (ALPN `stream/1`).
pub fn peer_server_config() -> Result<ServerConfig> {
    let (cert, key) = self_signed();
    let mut tls = rustls::ServerConfig::builder_with_provider(crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| TransportError::Tls(e.to_string()))?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .map_err(|e| TransportError::Tls(e.to_string()))?;
    tls.alpn_protocols = vec![stream_protocol::ALPN_DIRECT.to_vec()];
    let qc = quinn::crypto::rustls::QuicServerConfig::try_from(tls).map_err(|e| TransportError::Tls(e.to_string()))?;
    let mut sc = ServerConfig::with_crypto(Arc::new(qc));
    sc.transport_config(transport_config());
    Ok(sc)
}

/// Client config for dialing a direct peer.
pub fn peer_client_config() -> Result<ClientConfig> {
    let provider = crypto_provider();
    let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| TransportError::Tls(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAny(provider)))
        .with_no_client_auth();
    tls.alpn_protocols = vec![stream_protocol::ALPN_DIRECT.to_vec()];
    let qc = quinn::crypto::rustls::QuicClientConfig::try_from(tls).map_err(|e| TransportError::Tls(e.to_string()))?;
    let mut cc = ClientConfig::new(Arc::new(qc));
    cc.transport_config(transport_config());
    Ok(cc)
}

/// Client config for dialing the relay. `pinned` = DER of a self-signed relay
/// cert (dev/self-hosted); `None` = system roots (production).
pub fn relay_client_config(pinned: Option<CertificateDer<'static>>) -> Result<ClientConfig> {
    let provider = crypto_provider();
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| TransportError::Tls(e.to_string()))?;
    let mut tls = match pinned {
        Some(der) => {
            let mut roots = rustls::RootCertStore::empty();
            roots.add(der).map_err(|e| TransportError::Tls(e.to_string()))?;
            builder.with_root_certificates(roots).with_no_client_auth()
        }
        None => {
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            builder.with_root_certificates(roots).with_no_client_auth()
        }
    };
    tls.alpn_protocols = vec![stream_protocol::ALPN_RELAY.to_vec()];
    let qc = quinn::crypto::rustls::QuicClientConfig::try_from(tls).map_err(|e| TransportError::Tls(e.to_string()))?;
    let mut cc = ClientConfig::new(Arc::new(qc));
    cc.transport_config(transport_config());
    Ok(cc)
}

/// Server config for the relay itself.
pub fn relay_server_config(cert: CertificateDer<'static>, key: PrivateKeyDer<'static>) -> Result<ServerConfig> {
    let mut tls = rustls::ServerConfig::builder_with_provider(crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| TransportError::Tls(e.to_string()))?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .map_err(|e| TransportError::Tls(e.to_string()))?;
    tls.alpn_protocols = vec![stream_protocol::ALPN_RELAY.to_vec()];
    let qc = quinn::crypto::rustls::QuicServerConfig::try_from(tls).map_err(|e| TransportError::Tls(e.to_string()))?;
    let mut sc = ServerConfig::with_crypto(Arc::new(qc));
    sc.transport_config(transport_config());
    Ok(sc)
}

/// One UDP socket that both dials and accepts — required for hole punching
/// (the same 4-tuple must be used for outbound probes and inbound accepts).
pub fn peer_endpoint(bind: SocketAddr) -> Result<Endpoint> {
    let mut ep = Endpoint::server(peer_server_config()?, bind)?;
    ep.set_default_client_config(peer_client_config()?);
    Ok(ep)
}

/// The same endpoint, plus the address a NAT presents this socket at.
///
/// The socket is bound here and probed *before* quinn takes ownership of it,
/// because the whole value of the answer is that it describes this socket's
/// mapping. Discovering it on a scratch socket would report a mapping that
/// closes the moment the scratch socket does, and the peer would punch at
/// nothing. Once quinn owns the socket it is no longer possible to read a
/// STUN reply off it, so this is a one-shot at construction — which is enough,
/// since the endpoint is built per session and punching follows within seconds.
///
/// A `None` reflexive address is a normal outcome, not a failure: no STUN
/// server configured, none reachable, or a NAT whose mapping we know the peer
/// cannot use (see `stun::Reflexive::advertisable`). The caller advertises
/// local candidates only, exactly as it did before.
pub async fn peer_endpoint_with_reflexive(
    bind: SocketAddr,
    stun_servers: &[String],
    timeout: Duration,
) -> Result<(Endpoint, Option<crate::stun::Reflexive>)> {
    let sock = std::net::UdpSocket::bind(bind)?;
    // `from_std` requires it; quinn would set it anyway.
    sock.set_nonblocking(true)?;
    let (sock, reflexive) = if stun_servers.is_empty() {
        (sock, None)
    } else {
        let sock = tokio::net::UdpSocket::from_std(sock)?;
        let reflexive = crate::stun::observe(&sock, stun_servers, timeout).await;
        (sock.into_std()?, reflexive)
    };
    let runtime = quinn::default_runtime().ok_or_else(|| TransportError::Protocol("no async runtime for the QUIC endpoint"))?;
    let mut ep = Endpoint::new(quinn::EndpointConfig::default(), Some(peer_server_config()?), sock, runtime)?;
    ep.set_default_client_config(peer_client_config()?);
    Ok((ep, reflexive))
}

/// Client-only endpoint (relay dialing on platforms where we don't accept).
pub fn client_endpoint(bind: SocketAddr) -> Result<Endpoint> {
    Ok(Endpoint::client(bind)?)
}
