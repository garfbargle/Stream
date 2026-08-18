//! Stream relay: an opaque QUIC forwarder.
//!
//! It verifies a service-signed `RelayGrant`, pairs the two roles of a session,
//! and then copies uni streams and datagrams between them. It never decrypts —
//! everything it forwards is Noise ciphertext between host and client — and it
//! keeps no database. Its only judgement calls are authorization, routing, and
//! backpressure policy.
//!
//! Critically, forwarding preserves the transport's structure: one QUIC stream
//! in becomes one QUIC stream out (copied by its own task), and datagrams stay
//! datagrams. That is what keeps input independent of video across the relay.

use stream_relay::session;

use anyhow::Context;
use clap::Parser;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use session::Registry;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use stream_crypto::PublicIdentity;

#[derive(Parser, Debug)]
#[command(name = "stream-relay", about = "Opaque encrypted session relay")]
struct Args {
    #[arg(long, env = "STREAM_RELAY_BIND", default_value = "0.0.0.0:4443")]
    bind: SocketAddr,
    /// PEM certificate chain. With --key; otherwise --self-signed-dir.
    #[arg(long, env = "STREAM_RELAY_CERT", requires = "key")]
    cert: Option<PathBuf>,
    #[arg(long, env = "STREAM_RELAY_KEY")]
    key: Option<PathBuf>,
    /// Generate and persist a self-signed certificate here (development).
    #[arg(long, env = "STREAM_RELAY_SELF_SIGNED_DIR", default_value = "./relay-certs")]
    self_signed_dir: PathBuf,
    /// base64url Ed25519 public key of the API service (verifies grants).
    #[arg(long, env = "STREAM_SERVICE_PUBLIC", conflicts_with = "service_key_file")]
    service_public: Option<String>,
    /// Path to the API's `service.key` (derives the public key from it).
    #[arg(long, env = "STREAM_SERVICE_KEY_FILE")]
    service_key_file: Option<PathBuf>,
    /// Maximum concurrent sessions a single device may hold.
    #[arg(long, default_value_t = 8)]
    max_sessions_per_device: usize,
    /// Bytes a single session may relay before being cut off (0 = unlimited).
    #[arg(long, default_value_t = 0)]
    session_byte_quota: u64,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,stream_relay=debug".into()))
        .init();
    let args = Args::parse();

    let service_public = load_service_public(&args)?;
    tracing::info!(service_key = %service_public.to_base64(), "verifying grants with");

    let (cert, key) = match (&args.cert, &args.key) {
        (Some(c), Some(k)) => load_pem(c, k)?,
        _ => self_signed(&args.self_signed_dir)?,
    };
    let server_config = stream_transport::endpoint::relay_server_config(cert, key)?;
    let endpoint = quinn::Endpoint::server(server_config, args.bind)?;
    tracing::info!(addr = %args.bind, "stream-relay listening");

    let registry = Arc::new(Registry::new(args.max_sessions_per_device, args.session_byte_quota));
    while let Some(incoming) = endpoint.accept().await {
        let registry = registry.clone();
        let service_public = service_public;
        tokio::spawn(async move {
            match incoming.await {
                Ok(conn) => {
                    if let Err(e) = session::handle_connection(conn, registry, service_public).await {
                        tracing::debug!("connection ended: {e}");
                    }
                }
                Err(e) => tracing::debug!("handshake failed: {e}"),
            }
        });
    }
    Ok(())
}

fn load_service_public(args: &Args) -> anyhow::Result<PublicIdentity> {
    if let Some(b64) = &args.service_public {
        return PublicIdentity::from_base64(b64).context("--service-public is not a base64url Ed25519 key");
    }
    if let Some(path) = &args.service_key_file {
        use stream_crypto::keystore::{FileKeystore, Keystore};
        let ks = FileKeystore { path: path.clone() };
        let id = ks.load()?.context("service key file is empty")?;
        return Ok(id.public());
    }
    anyhow::bail!("pass --service-public or --service-key-file so grants can be verified")
}

fn load_pem(cert: &PathBuf, key: &PathBuf) -> anyhow::Result<(CertificateDer<'static>, PrivateKeyDer<'static>)> {
    let cert_pem = std::fs::read(cert).with_context(|| format!("reading {}", cert.display()))?;
    let key_pem = std::fs::read(key).with_context(|| format!("reading {}", key.display()))?;
    let cert = rustls_pemfile::certs(&mut cert_pem.as_slice())
        .next()
        .context("no certificate in PEM")??;
    let key = rustls_pemfile::private_key(&mut key_pem.as_slice())?.context("no private key in PEM")?;
    Ok((cert, key))
}

/// Development certificate, persisted so the API can serve a stable pin.
fn self_signed(dir: &PathBuf) -> anyhow::Result<(CertificateDer<'static>, PrivateKeyDer<'static>)> {
    std::fs::create_dir_all(dir)?;
    let cert_path = dir.join("cert.der");
    let key_path = dir.join("key.der");
    if cert_path.exists() && key_path.exists() {
        let cert = CertificateDer::from(std::fs::read(&cert_path)?);
        let key = PrivateKeyDer::try_from(std::fs::read(&key_path)?).map_err(|e| anyhow::anyhow!("{e}"))?;
        return Ok((cert, key));
    }
    let generated = rcgen::generate_simple_self_signed(vec!["stream-relay".to_string()])?;
    let cert_der = generated.cert.der().to_vec();
    let key_der = generated.key_pair.serialize_der();
    std::fs::write(&cert_path, &cert_der)?;
    std::fs::write(&key_path, &key_der)?;
    tracing::warn!(dir = %dir.display(), "using a self-signed relay certificate; pass it to the API with --relay-cert");
    Ok((CertificateDer::from(cert_der), PrivateKeyDer::try_from(key_der).map_err(|e| anyhow::anyhow!("{e}"))?))
}
