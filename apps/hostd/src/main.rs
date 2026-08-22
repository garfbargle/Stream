//! `stream-hostd` — the Stream host with no window.
//!
//! This is what the one-line install command puts on a computer. It registers
//! the machine, claims the enrollment code the installer left for it, and then
//! stays up serving sessions under the OS's own service manager (a systemd
//! user unit on Linux, a LaunchAgent on macOS).
//!
//! Two things differ from the tray app in `apps/host`:
//!
//! * **The identity lives in a file, not the OS keystore.** A headless Linux
//!   session usually has no unlocked Secret Service to talk to, and a daemon
//!   that cannot start until somebody logs in and types a password is not a
//!   daemon. `FileKeystore` is 0600 in the data directory.
//! * **Pairing has no approval prompt.** There is nobody at this machine to
//!   ask; running the install command was the decision. See
//!   `stream_hostcore::pairing::run_host_enrollment`.

use anyhow::{Context, Result};
use clap::Parser;
use std::path::PathBuf;
use stream_crypto::keystore::{FileKeystore, Keystore};
use stream_hostcore::{Host, HostCommand, HostConfig, HostEvent};
use tokio::sync::mpsc;

#[derive(Parser, Debug)]
#[command(name = "stream-hostd", about = "Stream host service", version)]
struct Args {
    /// Control plane base URL.
    #[arg(long, env = "STREAM_API", default_value = "https://stream.c0di.com")]
    api: String,
    /// Directory for the host identity, paired devices, and the pending
    /// enrollment code.
    #[arg(long, env = "STREAM_HOST_DATA")]
    data_dir: Option<PathBuf>,
    /// Name shown on the phone. Defaults to this machine's hostname.
    #[arg(long, env = "STREAM_DEVICE_NAME")]
    name: Option<String>,
    /// Claim this enrollment code at startup. Normally left in
    /// `<data-dir>/enroll-code` by the installer rather than passed here,
    /// which keeps the secret out of the service unit and the process list.
    #[arg(long, env = "STREAM_ENROLL_CODE")]
    enroll_code: Option<String>,
    /// Relay only: do not advertise local addresses or attempt hole punching.
    #[arg(long)]
    no_direct: bool,
    /// STUN server to learn this host's public UDP address from, so a client
    /// off the LAN has something to punch toward. Repeatable; overrides the
    /// defaults entirely when given.
    #[arg(long = "stun", env = "STREAM_STUN", value_delimiter = ',')]
    stun: Vec<String>,
    /// Skip reflexive discovery: advertise local addresses only. Direct links
    /// then work on the LAN and nowhere else.
    #[arg(long, conflicts_with = "stun")]
    no_stun: bool,
}

/// Where the installer leaves the code for the daemon's first run.
const CODE_FILE: &str = "enroll-code";

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,stream_hostd=debug".into()))
        .init();
    let args = Args::parse();

    let data_dir = match args.data_dir {
        Some(d) => d,
        None => directories::ProjectDirs::from("com", "stream", "host")
            .context("no home directory to store host data in")?
            .data_local_dir()
            .to_path_buf(),
    };
    std::fs::create_dir_all(&data_dir).with_context(|| format!("creating {}", data_dir.display()))?;

    let identity = FileKeystore { path: data_dir.join("host.key") }.load_or_create().context("host identity")?;
    tracing::info!(device = %identity.device_id().short(), data = %data_dir.display(), "stream-hostd starting");

    let config = HostConfig {
        api_base: args.api.clone(),
        device_name: args.name.unwrap_or_else(hostname),
        data_dir: data_dir.clone(),
        // Nobody is sitting here to answer a prompt. Enrollment carries its own
        // proof of intent; a six-digit code would need someone at the keyboard
        // to read it out, and `stream-hostd` never shows one.
        require_pairing_approval: false,
        bind: HostConfig::default_bind(),
        allow_direct: !args.no_direct,
        stun_servers: match (args.no_stun, args.stun.is_empty()) {
            (true, _) => Vec::new(),
            (false, true) => HostConfig::default_stun_servers(),
            (false, false) => args.stun.clone(),
        },
    };

    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    let host = Host::with_seed(config, *identity.seed(), ev_tx)?;
    let (cmd_tx, cmd_rx) = mpsc::channel(16);

    // The installer's code, if this is a first run. Read before the host loop
    // starts so a claim is queued the moment registration completes.
    let pending = pending_code(&args.enroll_code, &data_dir);
    let code_path = data_dir.join(CODE_FILE);

    let events = tokio::spawn(async move {
        while let Some(e) = ev_rx.recv().await {
            match e {
                HostEvent::Registered { device_id } => tracing::info!(device = %device_id.short(), "registered"),
                HostEvent::PresenceUp => tracing::info!("online"),
                HostEvent::PresenceDown => tracing::warn!("offline — reconnecting"),
                HostEvent::Enrolling { name, platform } => tracing::info!(%name, %platform, "setup code accepted; verifying"),
                HostEvent::Paired(d) => {
                    tracing::info!(name = %d.name, "paired");
                    // The code did its job and is single-use; keeping it would
                    // only leave a spent secret on disk.
                    discard_code(&code_path);
                }
                HostEvent::EnrollmentFailed { message, retryable } => {
                    if retryable {
                        tracing::warn!(%message, "setup could not reach the service; will retry on next start");
                    } else {
                        tracing::error!(%message, "setup failed");
                        discard_code(&code_path);
                    }
                }
                HostEvent::PairingFailed(r) => tracing::warn!(reason = %r, "pairing failed"),
                HostEvent::SessionStarted { name, .. } => tracing::info!(%name, "session started"),
                HostEvent::SessionEnded { reason, .. } => tracing::info!(%reason, "session ended"),
                HostEvent::PermissionMissing { what } => tracing::error!(%what, "missing permission — the host cannot capture until this is granted"),
                HostEvent::Error(e) => tracing::error!(error = %e, "host error"),
                HostEvent::PairingCode { .. } | HostEvent::PairingPrompt(_) | HostEvent::PairedListChanged(_) => {}
            }
        }
    });

    if let Some(code) = pending {
        let cmd_tx = cmd_tx.clone();
        tokio::spawn(async move {
            let _ = cmd_tx.send(HostCommand::ClaimEnrollment { code }).await;
        });
    }

    // Shut down cleanly so sessions are told rather than dropped.
    let shutdown = cmd_tx.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = shutdown.send(HostCommand::Shutdown).await;
        }
    });

    host.run(cmd_rx).await;
    events.abort();
    Ok(())
}

/// The code to claim this run: the flag if given, else whatever the installer
/// left in the data directory.
fn pending_code(flag: &Option<String>, data_dir: &std::path::Path) -> Option<String> {
    if let Some(c) = flag {
        return Some(c.trim().to_string()).filter(|c| !c.is_empty());
    }
    let raw = std::fs::read_to_string(data_dir.join(CODE_FILE)).ok()?;
    Some(raw.trim().to_string()).filter(|c| !c.is_empty())
}

fn discard_code(path: &std::path::Path) {
    match std::fs::remove_file(path) {
        Ok(()) => tracing::debug!("removed the spent setup code"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(error = %e, path = %path.display(), "could not remove the spent setup code"),
    }
}

fn hostname() -> String {
    std::process::Command::new("hostname")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().trim_end_matches(".local").to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "This computer".into())
}
