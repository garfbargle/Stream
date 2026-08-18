//! Client/host pairing transaction. Pure state machines: feed inbound
//! `PairMsg`s, get outbound `PairMsg`s and an outcome. No I/O.

use crate::{PairingError, Result};
use serde::{Deserialize, Serialize};
use stream_crypto::pake::{PairingPake, PakeRole, PeerIdentity};
use stream_crypto::Identity;

/// Opaque-to-the-service messages relayed through the pairing mailbox.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum PairMsg {
    PakeA(#[serde(with = "serde_bytes")] Vec<u8>),
    PakeB(#[serde(with = "serde_bytes")] Vec<u8>),
    ClientIdentity(#[serde(with = "serde_bytes")] Vec<u8>),
    HostIdentity(#[serde(with = "serde_bytes")] Vec<u8>),
    /// Host: pairing recorded. Client persists the host now.
    Done,
    /// Either side aborts (user declined, timeout, mismatch).
    Abort { reason: String },
}

impl PairMsg {
    pub fn encode(&self) -> Vec<u8> {
        stream_protocol::to_cbor(self)
    }
    pub fn decode(b: &[u8]) -> Result<Self> {
        Ok(stream_protocol::from_cbor(b)?)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairingStep {
    /// Waiting for the peer.
    Waiting,
    /// Host only: the client's identity is known; ask the user, then call `approve`/`decline`.
    NeedsApproval(PeerIdentity),
    Finished(PairingOutcome),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairingOutcome {
    Paired(PeerIdentity),
    Aborted(String),
}

// ---------------------------------------------------------------- client

pub struct ClientPairing {
    pake: PairingPake,
    me: Identity,
    name: String,
    platform: String,
    host: Option<PeerIdentity>,
    sent_identity: bool,
}

impl ClientPairing {
    /// Returns the machine and the first message to send (PakeA).
    pub fn start(me: Identity, name: &str, platform: &str, code: &str, session_id: [u8; 16]) -> (Self, PairMsg) {
        let (pake, a) = PairingPake::start(PakeRole::Client, code, session_id);
        (Self { pake, me, name: name.into(), platform: platform.into(), host: None, sent_identity: false }, PairMsg::PakeA(a))
    }

    pub fn handle(&mut self, msg: PairMsg) -> Result<(Vec<PairMsg>, PairingStep)> {
        match msg {
            PairMsg::PakeB(b) if !self.sent_identity => {
                self.pake.finish(&b)?;
                let boxed = self.pake.seal_identity(&self.me, &self.name, &self.platform)?;
                self.sent_identity = true;
                Ok((vec![PairMsg::ClientIdentity(boxed)], PairingStep::Waiting))
            }
            PairMsg::HostIdentity(b) if self.sent_identity && self.host.is_none() => {
                let host = self.pake.open_identity(&b)?;
                self.host = Some(host);
                Ok((vec![], PairingStep::Waiting))
            }
            PairMsg::Done => match self.host.clone() {
                Some(h) => Ok((vec![], PairingStep::Finished(PairingOutcome::Paired(h)))),
                None => Err(PairingError::UnexpectedMessage("done before host identity")),
            },
            PairMsg::Abort { reason } => Ok((vec![], PairingStep::Finished(PairingOutcome::Aborted(reason)))),
            _ => Err(PairingError::UnexpectedMessage("client")),
        }
    }
}

// ---------------------------------------------------------------- host

pub struct HostPairing {
    pake: PairingPake,
    /// Our PAKE message, released once the client's arrives.
    pending_b: Option<Vec<u8>>,
    me: Identity,
    name: String,
    platform: String,
    client: Option<PeerIdentity>,
    require_approval: bool,
    finished: bool,
}

impl HostPairing {
    pub fn new(me: Identity, name: &str, platform: &str, code: &str, session_id: [u8; 16], require_approval: bool) -> Self {
        // Host is PAKE side B; its message is produced when PakeA arrives.
        let (pake, b) = PairingPake::start(PakeRole::Host, code, session_id);
        Self { pake, pending_b: Some(b), me, name: name.into(), platform: platform.into(), client: None, require_approval, finished: false }
    }

    pub fn handle(&mut self, msg: PairMsg) -> Result<(Vec<PairMsg>, PairingStep)> {
        match msg {
            PairMsg::PakeA(a) if self.pending_b.is_some() => {
                self.pake.finish(&a)?;
                let b = self.pending_b.take().unwrap();
                Ok((vec![PairMsg::PakeB(b)], PairingStep::Waiting))
            }
            PairMsg::ClientIdentity(b) if self.client.is_none() && self.pending_b.is_none() => {
                let client = self.pake.open_identity(&b)?;
                self.client = Some(client.clone());
                if self.require_approval {
                    Ok((vec![], PairingStep::NeedsApproval(client)))
                } else {
                    self.approve()
                }
            }
            PairMsg::Abort { reason } => {
                self.finished = true;
                Ok((vec![], PairingStep::Finished(PairingOutcome::Aborted(reason))))
            }
            _ => Err(PairingError::UnexpectedMessage("host")),
        }
    }

    /// User approved (or approval not required). Emits HostIdentity + Done.
    pub fn approve(&mut self) -> Result<(Vec<PairMsg>, PairingStep)> {
        let client = self.client.clone().ok_or(PairingError::UnexpectedMessage("approve before client identity"))?;
        let boxed = self.pake.seal_identity(&self.me, &self.name, &self.platform)?;
        self.finished = true;
        Ok((vec![PairMsg::HostIdentity(boxed), PairMsg::Done], PairingStep::Finished(PairingOutcome::Paired(client))))
    }

    pub fn decline(&mut self) -> (Vec<PairMsg>, PairingStep) {
        self.finished = true;
        let r = "declined by host".to_string();
        (vec![PairMsg::Abort { reason: r.clone() }], PairingStep::Finished(PairingOutcome::Aborted(r)))
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(code_c: &str, code_h: &str, approve: bool) -> (Result<PairingStep>, Result<PairingStep>) {
        let sid = [4u8; 16];
        let ci = Identity::generate();
        let hi = Identity::generate();
        let (mut c, first) = ClientPairing::start(ci.clone(), "Fold", "android", code_c, sid);
        let mut h = HostPairing::new(hi.clone(), "Studio", "macos", code_h, sid, approve);
        let mut to_host = vec![first];
        let mut to_client = vec![];
        let mut cres = Ok(PairingStep::Waiting);
        let mut hres = Ok(PairingStep::Waiting);
        for _ in 0..8 {
            for m in std::mem::take(&mut to_host) {
                match h.handle(m) {
                    Ok((out, step)) => {
                        to_client.extend(out);
                        if let PairingStep::NeedsApproval(_) = step {
                            let (out, step) = h.approve().unwrap();
                            to_client.extend(out);
                            hres = Ok(step);
                        } else {
                            hres = Ok(step);
                        }
                    }
                    Err(e) => {
                        hres = Err(e);
                        to_client.push(PairMsg::Abort { reason: "host error".into() });
                    }
                }
            }
            for m in std::mem::take(&mut to_client) {
                match c.handle(m) {
                    Ok((out, step)) => {
                        to_host.extend(out);
                        cres = Ok(step);
                    }
                    Err(e) => cres = Err(e),
                }
            }
            if to_host.is_empty() && to_client.is_empty() {
                break;
            }
        }
        (cres, hres)
    }

    #[test]
    fn happy_path() {
        let (c, h) = run("123456", "123456", true);
        match (c.unwrap(), h.unwrap()) {
            (PairingStep::Finished(PairingOutcome::Paired(host)), PairingStep::Finished(PairingOutcome::Paired(client))) => {
                assert_eq!(host.name, "Studio");
                assert_eq!(client.name, "Fold");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn wrong_code_never_pairs() {
        let (c, h) = run("123456", "123457", false);
        assert!(h.is_err(), "host must fail to open client identity");
        assert!(matches!(c, Ok(PairingStep::Finished(PairingOutcome::Aborted(_))) | Ok(PairingStep::Waiting)));
    }

    #[test]
    fn decline() {
        let sid = [4u8; 16];
        let ci = Identity::generate();
        let hi = Identity::generate();
        let (mut c, a) = ClientPairing::start(ci, "F", "a", "222222", sid);
        let mut h = HostPairing::new(hi, "S", "m", "222222", sid, true);
        let (out, _) = h.handle(a).unwrap();
        let (out2, _) = c.handle(out[0].clone()).unwrap();
        let (_, step) = h.handle(out2[0].clone()).unwrap();
        assert!(matches!(step, PairingStep::NeedsApproval(_)));
        let (out3, _) = h.decline();
        let (_, step) = c.handle(out3[0].clone()).unwrap();
        assert!(matches!(step, PairingStep::Finished(PairingOutcome::Aborted(_))));
    }
}
