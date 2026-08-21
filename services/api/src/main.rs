//! CLI entry point for the Stream control plane. All routing lives in the
//! library (`lib.rs`) so integration tests can run the same service in-process.

use clap::Parser;
use std::net::SocketAddr;
use std::path::PathBuf;
use stream_api::state::AppState;
use stream_crypto::keystore::{FileKeystore, Keystore};

#[derive(Parser, Debug)]
#[command(name = "stream-api", about = "Stream control plane")]
struct Args {
    /// Address to listen on.
    #[arg(long, env = "STREAM_API_BIND", default_value = "0.0.0.0:8080")]
    bind: SocketAddr,
    /// Directory for the device database and the service identity key.
    #[arg(long, env = "STREAM_API_DATA", default_value = "./data")]
    data_dir: PathBuf,
    /// Public origin this service is reached at, used to compose the host
    /// install command handed to enrolling clients.
    #[arg(long, env = "STREAM_INSTALL_BASE", default_value = "http://127.0.0.1:8080")]
    install_base: String,
    /// Public address devices should use to reach the relay.
    #[arg(long, env = "STREAM_RELAY_ADDR", default_value = "127.0.0.1:4443")]
    relay_addr: String,
    /// TLS server name devices should expect from the relay.
    #[arg(long, env = "STREAM_RELAY_SERVER_NAME", default_value = "stream-relay")]
    relay_server_name: String,
    /// DER file of a self-signed relay certificate to pin (development).
    #[arg(long, env = "STREAM_RELAY_CERT")]
    relay_cert: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,stream_api=debug".into()))
        .init();
    let args = Args::parse();
    std::fs::create_dir_all(&args.data_dir)?;

    // The service identity signs relay grants; the relay verifies them offline.
    let ks = FileKeystore { path: args.data_dir.join("service.key") };
    let identity = ks.load_or_create()?;
    tracing::info!(service_key = %identity.public().to_base64(), "service identity");

    let cert_pin = match &args.relay_cert {
        Some(p) => {
            use base64::Engine;
            Some(base64::engine::general_purpose::STANDARD.encode(std::fs::read(p)?))
        }
        None => None,
    };

    let state = AppState::new(args.data_dir, identity, args.install_base, args.relay_addr, args.relay_server_name, cert_pin)?;
    let app = stream_api::router(state);
    let listener = tokio::net::TcpListener::bind(args.bind).await?;
    tracing::info!(addr = %args.bind, "stream-api listening");
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;
    Ok(())
}
