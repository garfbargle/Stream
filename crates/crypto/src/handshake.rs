//! Session handshake: Noise `XX_25519_ChaChaPoly_BLAKE2s`.
//!
//! * Static keys are the X25519 form of each device's Ed25519 identity.
//! * The prologue binds the handshake to the signaling `SessionId` and the
//!   protocol version, so a transcript cannot be replayed into another session.
//! * The remote static key is compared to the paired identity — the relay or
//!   any MITM cannot substitute a key it does not own.
//! * The result is a pair of directional root keys with forward secrecy;
//!   `channel::ChannelKeys` derives an independent key per channel.

use crate::{CryptoError, Identity, PublicIdentity, Result};
use stream_protocol::SessionId;
use zeroize::{Zeroize, ZeroizeOnDrop};

const PATTERN: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandshakeRole {
    /// Client: sends message 1 and 3.
    Initiator,
    /// Host: sends message 2.
    Responder,
}

#[derive(Zeroize, ZeroizeOnDrop)]
pub struct SessionKeys {
    pub send: [u8; 32],
    pub recv: [u8; 32],
    /// Noise handshake hash; a session-unique transcript binding usable as
    /// a channel binding / telemetry session id (not secret).
    pub handshake_hash: [u8; 32],
}

pub struct Handshake {
    state: Option<snow::HandshakeState>,
    role: HandshakeRole,
    expected_peer: Option<[u8; 32]>,
    buf: Vec<u8>,
}

impl Handshake {
    /// `expected_peer`: the paired peer's identity. `None` only during pairing
    /// verification flows where identity is checked by the caller afterwards.
    pub fn new(role: HandshakeRole, me: &Identity, expected_peer: Option<&PublicIdentity>, session: SessionId) -> Result<Self> {
        let prologue = prologue(session);
        let secret = me.x25519_secret();
        let builder = snow::Builder::new(PATTERN.parse().expect("valid pattern"))
            .local_private_key(&secret)
            .prologue(&prologue);
        let state = match role {
            HandshakeRole::Initiator => builder.build_initiator(),
            HandshakeRole::Responder => builder.build_responder(),
        }
        .map_err(|e| CryptoError::Handshake(e.to_string()))?;
        Ok(Self { state: Some(state), role, expected_peer: expected_peer.map(|p| p.x25519()), buf: vec![0u8; 256] })
    }

    pub fn role(&self) -> HandshakeRole {
        self.role
    }

    /// Produce the next outbound handshake message.
    pub fn write_message(&mut self) -> Result<Vec<u8>> {
        let st = self.state.as_mut().ok_or_else(|| CryptoError::Handshake("finished".into()))?;
        let n = st.write_message(&[], &mut self.buf).map_err(|e| CryptoError::Handshake(e.to_string()))?;
        Ok(self.buf[..n].to_vec())
    }

    /// Consume an inbound handshake message.
    pub fn read_message(&mut self, msg: &[u8]) -> Result<()> {
        let st = self.state.as_mut().ok_or_else(|| CryptoError::Handshake("finished".into()))?;
        let mut payload = [0u8; 64];
        st.read_message(msg, &mut payload).map_err(|e| CryptoError::Handshake(e.to_string()))?;
        Ok(())
    }

    pub fn is_finished(&self) -> bool {
        self.state.as_ref().map(|s| s.is_handshake_finished()).unwrap_or(true)
    }

    /// Peer's Noise static key (available once the peer's static has been received).
    pub fn peer_static(&self) -> Option<[u8; 32]> {
        self.state.as_ref()?.get_remote_static().and_then(|s| s.try_into().ok())
    }

    /// Finish; verifies the peer static matches `expected_peer` when set.
    pub fn finish(mut self) -> Result<SessionKeys> {
        let mut st = self.state.take().ok_or_else(|| CryptoError::Handshake("finished".into()))?;
        if !st.is_handshake_finished() {
            return Err(CryptoError::Handshake("incomplete".into()));
        }
        let remote = st.get_remote_static().ok_or_else(|| CryptoError::Handshake("no remote static".into()))?;
        if let Some(exp) = self.expected_peer {
            if !bool::from(subtle::ConstantTimeEq::ct_eq(remote, &exp[..])) {
                return Err(CryptoError::IdentityMismatch);
            }
        }
        let mut hh = [0u8; 32];
        hh.copy_from_slice(st.get_handshake_hash());
        let (k1, k2) = st.dangerously_get_raw_split();
        // snow: k1 = initiator→responder, k2 = responder→initiator, both sides return the same pair.
        let (send, recv) = match self.role {
            HandshakeRole::Initiator => (k1, k2),
            HandshakeRole::Responder => (k2, k1),
        };
        Ok(SessionKeys { send, recv, handshake_hash: hh })
    }
}

fn prologue(session: SessionId) -> Vec<u8> {
    let mut p = b"stream-session-v1:".to_vec();
    p.extend_from_slice(&session.0);
    p.extend_from_slice(&stream_protocol::PROTOCOL_VERSION.to_le_bytes());
    p
}

/// Verify that a Noise static key belongs to `identity`.
pub fn static_matches(identity: &PublicIdentity, noise_static: &[u8; 32]) -> bool {
    bool::from(subtle::ConstantTimeEq::ct_eq(&identity.x25519()[..], &noise_static[..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(client: &Identity, host: &Identity, client_expects: Option<&PublicIdentity>, host_expects: Option<&PublicIdentity>) -> (Result<SessionKeys>, Result<SessionKeys>) {
        let sid = SessionId([1; 16]);
        let mut c = Handshake::new(HandshakeRole::Initiator, client, client_expects, sid).unwrap();
        let mut h = Handshake::new(HandshakeRole::Responder, host, host_expects, sid).unwrap();
        let m1 = c.write_message().unwrap();
        h.read_message(&m1).unwrap();
        let m2 = h.write_message().unwrap();
        c.read_message(&m2).unwrap();
        let m3 = c.write_message().unwrap();
        h.read_message(&m3).unwrap();
        assert!(c.is_finished() && h.is_finished());
        (c.finish(), h.finish())
    }

    #[test]
    fn keys_agree_and_identities_verified() {
        let c = Identity::generate();
        let h = Identity::generate();
        let (ck, hk) = run(&c, &h, Some(&h.public()), Some(&c.public()));
        let (ck, hk) = (ck.unwrap(), hk.unwrap());
        assert_eq!(ck.send, hk.recv);
        assert_eq!(ck.recv, hk.send);
        assert_ne!(ck.send, ck.recv);
        assert_eq!(ck.handshake_hash, hk.handshake_hash);
    }

    #[test]
    fn impostor_rejected() {
        let c = Identity::generate();
        let h = Identity::generate();
        let impostor = Identity::generate();
        let (ck, hk) = run(&c, &impostor, Some(&h.public()), None);
        assert!(matches!(ck, Err(CryptoError::IdentityMismatch)));
        assert!(hk.is_ok());
    }

    #[test]
    fn different_session_ids_fail() {
        let c = Identity::generate();
        let h = Identity::generate();
        let mut ci = Handshake::new(HandshakeRole::Initiator, &c, None, SessionId([1; 16])).unwrap();
        let mut hi = Handshake::new(HandshakeRole::Responder, &h, None, SessionId([2; 16])).unwrap();
        let m1 = ci.write_message().unwrap();
        hi.read_message(&m1).unwrap();
        let m2 = hi.write_message().unwrap();
        // prologue mismatch surfaces at the first encrypted payload
        assert!(ci.read_message(&m2).is_err());
    }
}
