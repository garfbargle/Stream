//! Host-side pairing flow drivers: pairing WS mailbox ↔ `HostPairing` machine.
//!
//! Two ways in, one transaction:
//!
//! * [`run_host_pairing`] — the host showed six digits and a client claimed
//!   them. Somebody is standing at this machine, so the local approval prompt
//!   sits in the middle of the exchange.
//! * [`run_host_enrollment`] — this host was installed by a command carrying a
//!   code the phone issued. Running that command *is* the approval, and a
//!   freshly installed headless host has no screen to prompt on, so the
//!   transaction runs straight through.

use crate::host::{Host, HostEvent, PairingPrompt};
use std::sync::Arc;
use std::time::Duration;
use stream_pairing::{HostPairing, PairMsg, PairingOutcome, PairingStep};
use stream_protocol::SessionId;
use stream_svc::PairStartReply;

pub async fn run_host_pairing(host: Arc<Host>, reply: PairStartReply, cancel: tokio::sync::oneshot::Receiver<()>) {
    let Some(sid) = SessionId::from_hex(&reply.session_id) else {
        host.emit_event(HostEvent::PairingFailed("bad session id".into())).await;
        return;
    };
    let machine = HostPairing::new(
        host.identity.clone(),
        &host.config.device_name,
        crate::host::HostConfig::platform(),
        &reply.code,
        sid.0,
        host.config.require_pairing_approval,
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(reply.expires_in_secs.max(30));
    drive(host, &reply.session_id, machine, deadline, cancel, Report::Pairing).await;
}

/// Claim the enrollment code this host was installed with, then pair with the
/// client that issued it. Returns as soon as the transaction settles; the
/// caller decides whether a failure is worth retrying.
pub async fn run_host_enrollment(host: Arc<Host>, code: String, cancel: tokio::sync::oneshot::Receiver<()>) {
    let claim = match host.api.enroll_claim(&code).await {
        Ok(c) => c,
        Err(stream_svc::SvcError::Api { status: 404, .. }) => {
            host.emit_event(HostEvent::EnrollmentFailed {
                message: "this setup code is not valid any more — start again on the phone".into(),
                retryable: false,
            })
            .await;
            return;
        }
        Err(stream_svc::SvcError::Api { status: 409, .. }) => {
            host.emit_event(HostEvent::EnrollmentFailed { message: "this setup code was already used".into(), retryable: false }).await;
            return;
        }
        // Anything else — DNS, TLS, a service still starting — left the code
        // unspent, so it is worth another go.
        Err(e) => {
            host.emit_event(HostEvent::EnrollmentFailed { message: e.to_string(), retryable: true }).await;
            return;
        }
    };
    let Some(sid) = SessionId::from_hex(&claim.session_id) else {
        host.emit_event(HostEvent::EnrollmentFailed { message: "bad session id".into(), retryable: false }).await;
        return;
    };
    host.emit_event(HostEvent::Enrolling { name: claim.client.name.clone(), platform: claim.client.platform.clone() }).await;
    // No approval prompt: whoever ran the install command already decided, and
    // there is nobody at this machine to ask a second time.
    let machine = HostPairing::new(host.identity.clone(), &host.config.device_name, crate::host::HostConfig::platform(), &code, sid.0, false);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    drive(host, &claim.session_id, machine, deadline, cancel, Report::Enrollment).await;
}

/// Which event family a failure should be reported under. The transaction is
/// the same; what the user is looking at when it fails is not.
#[derive(Clone, Copy)]
enum Report {
    Pairing,
    Enrollment,
}

impl Report {
    fn failed(self, msg: String) -> HostEvent {
        match self {
            Report::Pairing => HostEvent::PairingFailed(msg),
            // Past the claim, the code is spent whatever went wrong next.
            Report::Enrollment => HostEvent::EnrollmentFailed { message: msg, retryable: false },
        }
    }
}

/// Pump the mailbox through the machine until it settles.
async fn drive(
    host: Arc<Host>,
    session_id: &str,
    mut machine: HostPairing,
    deadline: tokio::time::Instant,
    mut cancel: tokio::sync::oneshot::Receiver<()>,
    report: Report,
) {
    let mut sock = match stream_svc::presence::pairing_connect(&host.api, session_id, "host").await {
        Ok(s) => s,
        Err(e) => {
            host.emit_event(report.failed(e.to_string())).await;
            return;
        }
    };
    loop {
        let msg = tokio::select! {
            _ = &mut cancel => {
                let _ = sock.tx.send(PairMsg::Abort { reason: "cancelled".into() }).await;
                return;
            }
            _ = tokio::time::sleep_until(deadline) => {
                let _ = sock.tx.send(PairMsg::Abort { reason: "expired".into() }).await;
                host.emit_event(report.failed("pairing timed out".into())).await;
                return;
            }
            m = sock.rx.recv() => match m {
                Some(m) => m,
                None => {
                    if !machine.is_finished() {
                        host.emit_event(report.failed("connection lost".into())).await;
                    }
                    return;
                }
            },
        };
        match machine.handle(msg) {
            Ok((out, step)) => {
                for m in out {
                    let _ = sock.tx.send(m).await;
                }
                match step {
                    PairingStep::NeedsApproval(peer) => {
                        let rx = host
                            .request_approval(PairingPrompt {
                                name: peer.name.clone(),
                                platform: peer.platform.clone(),
                                device_id: peer.public.device_id(),
                            })
                            .await;
                        let approved = tokio::select! {
                            _ = &mut cancel => false,
                            _ = tokio::time::sleep_until(deadline) => false,
                            r = rx => r.unwrap_or(false),
                        };
                        if approved {
                            match machine.approve() {
                                Ok((out, step)) => {
                                    for m in out {
                                        let _ = sock.tx.send(m).await;
                                    }
                                    if let PairingStep::Finished(PairingOutcome::Paired(peer)) = step {
                                        host.record_pairing(peer).await;
                                    }
                                }
                                Err(e) => host.emit_event(report.failed(e.to_string())).await,
                            }
                        } else {
                            let (out, _) = machine.decline();
                            for m in out {
                                let _ = sock.tx.send(m).await;
                            }
                            host.emit_event(report.failed("declined".into())).await;
                        }
                        return;
                    }
                    PairingStep::Finished(PairingOutcome::Paired(peer)) => {
                        host.record_pairing(peer).await;
                        return;
                    }
                    PairingStep::Finished(PairingOutcome::Aborted(r)) => {
                        host.emit_event(report.failed(r)).await;
                        return;
                    }
                    PairingStep::Waiting => {}
                }
            }
            Err(e) => {
                // Wrong code / tampering: abort the transaction. The code is
                // already consumed server-side, so a fresh one is needed.
                let _ = sock.tx.send(PairMsg::Abort { reason: "verification failed".into() }).await;
                host.emit_event(report.failed(e.to_string())).await;
                return;
            }
        }
    }
}
