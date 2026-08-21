//! Client-side pairing drivers.
//!
//! Two ways in, one transaction:
//!
//! * [`run_client_pairing`] — the user read six digits off a computer that
//!   already has a host on it, and the client claims them.
//! * [`run_client_enrollment`] — there is no host yet. The client asks the
//!   service for an enrollment, shows the install command, and waits for a
//!   computer to run it and claim the code.
//!
//! Both converge on [`run_transaction`]: once a mailbox exists and both sides
//! know the code, the PAKE exchange is identical, because the transaction's
//! roles come from device kind rather than from who issued the code.

use crate::client::{Client, ClientEvent};
use std::sync::Arc;
use std::time::Duration;
use stream_crypto::pake::PeerIdentity;
use stream_pairing::{ClientPairing, PairMsg, PairingOutcome, PairingStep};
use stream_protocol::SessionId;
use stream_svc::EnrollState;

/// How long to keep waiting for a computer to run the install command. The
/// service's own window is what actually governs; this is the client giving up
/// on a code that can no longer be claimed anyway.
const ENROLL_WAIT: Duration = Duration::from_secs(1800);
/// One long-poll of the enrollment status.
const ENROLL_POLL_SECS: u32 = 25;

pub async fn run_client_pairing(client: Arc<Client>, code: String) {
    let Some(code) = stream_pairing::PairingCode::parse(&code) else {
        client.emit_event(ClientEvent::PairingFailed("enter the six digits shown on the computer".into())).await;
        return;
    };
    let claim = match client.api.pair_claim(code.as_str()).await {
        Ok(c) => c,
        Err(stream_svc::SvcError::Api { status: 404, .. }) => {
            client.emit_event(ClientEvent::PairingFailed("code not recognized — it may have expired".into())).await;
            return;
        }
        Err(stream_svc::SvcError::Api { status: 429, .. }) => {
            client.emit_event(ClientEvent::PairingFailed("too many attempts — wait a minute".into())).await;
            return;
        }
        Err(e) => {
            client.emit_event(ClientEvent::PairingFailed(e.to_string())).await;
            return;
        }
    };
    match run_transaction(&client, &claim.session_id, code.as_str()).await {
        Ok(host) => finish_pairing(&client, host).await,
        Err(e) => client.emit_event(ClientEvent::PairingFailed(e)).await,
    }
}

/// Open an enrollment, publish the install command, and wait for a computer to
/// claim it. `cancel` aborts the wait — the caller fires it when the user backs
/// out or starts a different enrollment.
pub async fn run_client_enrollment(client: Arc<Client>, mut cancel: tokio::sync::oneshot::Receiver<()>) {
    let enroll = match client.api.enroll_start().await {
        Ok(e) => e,
        Err(e) => {
            client.emit_event(ClientEvent::EnrollmentFailed(describe(e))).await;
            return;
        }
    };
    client
        .emit_event(ClientEvent::EnrollmentOpened {
            enroll_id: enroll.enroll_id.clone(),
            code: enroll.code.clone(),
            install: enroll.install.clone(),
            expires_in_secs: enroll.expires_in_secs,
        })
        .await;

    let deadline = tokio::time::Instant::now() + ENROLL_WAIT;
    let claimed = loop {
        let poll = client.api.enroll_status(&enroll.enroll_id, ENROLL_POLL_SECS);
        let status = tokio::select! {
            _ = &mut cancel => {
                // Void the command still on screen; best-effort, the service
                // expires it anyway.
                let _ = client.api.enroll_cancel(&enroll.enroll_id).await;
                return;
            }
            _ = tokio::time::sleep_until(deadline) => {
                client.emit_event(ClientEvent::EnrollmentFailed("nobody ran the command in time".into())).await;
                return;
            }
            s = poll => s,
        };
        match status {
            Ok(s) => match s.state {
                EnrollState::Claimed => break s,
                EnrollState::Expired => {
                    client.emit_event(ClientEvent::EnrollmentFailed("this setup code expired — start again".into())).await;
                    return;
                }
                // The long poll returned empty-handed; go straight back in.
                EnrollState::Waiting => continue,
            },
            // A dropped poll is normal on a phone changing networks. Back off
            // briefly rather than treating it as the enrollment failing.
            Err(_) => tokio::time::sleep(Duration::from_secs(3)).await,
        }
    };

    let Some(session_id) = claimed.session_id else {
        client.emit_event(ClientEvent::EnrollmentFailed("the service reported a claim with no session".into())).await;
        return;
    };
    if let Some(host) = &claimed.host {
        client.emit_event(ClientEvent::EnrollmentClaimed { name: host.name.clone(), platform: host.platform.clone() }).await;
    }
    match run_transaction(&client, &session_id, &enroll.code).await {
        Ok(host) => finish_pairing(&client, host).await,
        Err(e) => client.emit_event(ClientEvent::EnrollmentFailed(e)).await,
    }
}

/// Run the PAKE transaction over an existing mailbox. `Err` carries a message
/// already fit to show a user.
async fn run_transaction(client: &Arc<Client>, session_id: &str, code: &str) -> Result<PeerIdentity, String> {
    let sid = SessionId::from_hex(session_id).ok_or("bad session id")?;
    let mut sock = stream_svc::presence::pairing_connect(&client.api, session_id, "client").await.map_err(|e| e.to_string())?;
    let (mut machine, first) = ClientPairing::start(client.identity.clone(), &client.config.device_name, Client::platform(), code, sid.0);
    sock.tx.send(first).await.map_err(|_| "connection lost".to_string())?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(150);
    loop {
        let msg = tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return Err("pairing timed out".into()),
            m = sock.rx.recv() => m.ok_or_else(|| "connection lost".to_string())?,
        };
        match machine.handle(msg) {
            Ok((out, step)) => {
                for m in out {
                    let _ = sock.tx.send(m).await;
                }
                match step {
                    PairingStep::Finished(PairingOutcome::Paired(host)) => {
                        // Signal Done so the service records the pairing row.
                        let _ = sock.tx.send(PairMsg::Done).await;
                        return Ok(host);
                    }
                    PairingStep::Finished(PairingOutcome::Aborted(r)) => return Err(r),
                    _ => {}
                }
            }
            Err(e) => {
                let _ = sock.tx.send(PairMsg::Abort { reason: "verification failed".into() }).await;
                return Err(e.to_string());
            }
        }
    }
}

async fn finish_pairing(client: &Arc<Client>, host: PeerIdentity) {
    if let Some(d) = client.record_host(host).await {
        client.emit_event(ClientEvent::Paired { host: d }).await;
    }
}

fn describe(e: stream_svc::SvcError) -> String {
    match e {
        stream_svc::SvcError::Api { status: 429, .. } => "too many attempts — wait a minute".into(),
        other => other.to_string(),
    }
}
