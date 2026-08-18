//! Pairing key exchange: SPAKE2 over the six-digit code.
//!
//! A PAKE (rather than a PSK-Noise pattern) is required because a six-digit
//! code has ~20 bits of entropy: with a PSK the pairing service (or anyone on
//! the path) could brute-force the code offline from one transcript. With
//! SPAKE2 an attacker gets exactly one online guess per pairing session, and
//! the service invalidates the code on the first claim.
//!
//! Flow (service is an opaque mailbox):
//!   client (A) → host (B): pake_msg_a
//!   host   (B) → client (A): pake_msg_b
//!   both derive K. Each side then sends `seal_identity`: an AEAD(K) box with
//!   its public identity, display name, and a signature over
//!   BLAKE3("stream-pair-v1" ‖ session_id ‖ K) proving possession of the
//!   private identity key and binding it to this exact pairing session.

use crate::{CryptoError, Identity, PublicIdentity, Result};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use serde::{Deserialize, Serialize};
use spake2::{Ed25519Group, Spake2};
use zeroize::Zeroize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PakeRole {
    Client,
    Host,
}

pub struct PairingPake {
    role: PakeRole,
    state: Option<Spake2<Ed25519Group>>,
    session_id: [u8; 16],
    key: Option<[u8; 32]>,
}

#[derive(Serialize, Deserialize)]
struct IdentityBox {
    #[serde(with = "serde_bytes")]
    public: [u8; 32],
    name: String,
    #[serde(with = "serde_bytes")]
    sig: Vec<u8>,
    #[serde(default)]
    platform: String,
}

/// What each side learns about the other after pairing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerIdentity {
    pub public: PublicIdentity,
    pub name: String,
    pub platform: String,
}

impl PairingPake {
    /// `code`: the six-digit code. `session_id`: the pairing session issued by
    /// the service (binds the exchange to one transaction).
    pub fn start(role: PakeRole, code: &str, session_id: [u8; 16]) -> (Self, Vec<u8>) {
        let mut pw = code.trim().as_bytes().to_vec();
        pw.extend_from_slice(b"|");
        pw.extend_from_slice(&session_id);
        let password = spake2::Password::new(&pw);
        let a = spake2::Identity::new(b"stream-client");
        let b = spake2::Identity::new(b"stream-host");
        let (state, msg) = match role {
            PakeRole::Client => Spake2::<Ed25519Group>::start_a(&password, &a, &b),
            PakeRole::Host => Spake2::<Ed25519Group>::start_b(&password, &a, &b),
        };
        pw.zeroize();
        (Self { role, state: Some(state), session_id, key: None }, msg)
    }

    /// Consume the peer's PAKE message and derive the shared key.
    pub fn finish(&mut self, peer_msg: &[u8]) -> Result<()> {
        let st = self.state.take().ok_or_else(|| CryptoError::Pake("already finished".into()))?;
        let k = st.finish(peer_msg).map_err(|e| CryptoError::Pake(e.to_string()))?;
        let mut key = [0u8; 32];
        key.copy_from_slice(&blake3::derive_key("stream-pair-key-v1", &k));
        self.key = Some(key);
        Ok(())
    }

    fn cipher(&self) -> Result<ChaCha20Poly1305> {
        let k = self.key.as_ref().ok_or_else(|| CryptoError::Pake("no key".into()))?;
        Ok(ChaCha20Poly1305::new(Key::from_slice(k)))
    }

    fn binding(&self) -> [u8; 32] {
        let mut h = blake3::Hasher::new();
        h.update(b"stream-pair-v1");
        h.update(&self.session_id);
        h.update(self.key.as_ref().expect("key"));
        *h.finalize().as_bytes()
    }

    fn nonce(&self, sender: PakeRole) -> Nonce {
        // One message per direction ⇒ fixed distinct nonces are safe.
        let mut n = [0u8; 12];
        n[0] = match sender {
            PakeRole::Client => 1,
            PakeRole::Host => 2,
        };
        Nonce::from(n)
    }

    /// Encrypt this device's identity for the peer.
    pub fn seal_identity(&self, me: &Identity, name: &str, platform: &str) -> Result<Vec<u8>> {
        let sig = me.sign(&self.binding());
        let boxed = IdentityBox { public: me.public().0, name: name.into(), sig: sig.to_vec(), platform: platform.into() };
        let plain = stream_protocol::to_cbor(&boxed);
        self.cipher()?.encrypt(&self.nonce(self.role), plain.as_slice()).map_err(|_| CryptoError::Pake("seal".into()))
    }

    /// Decrypt and verify the peer's identity box.
    pub fn open_identity(&self, msg: &[u8]) -> Result<PeerIdentity> {
        let peer_role = match self.role {
            PakeRole::Client => PakeRole::Host,
            PakeRole::Host => PakeRole::Client,
        };
        // A wrong code yields a different K ⇒ AEAD failure here. That is the
        // single online guess an attacker gets.
        let plain = self.cipher()?.decrypt(&self.nonce(peer_role), msg).map_err(|_| CryptoError::Pake("wrong code or tampered".into()))?;
        let b: IdentityBox = stream_protocol::from_cbor(&plain).map_err(|e| CryptoError::Pake(e.to_string()))?;
        let public = PublicIdentity::from_bytes(&b.public)?;
        public.verify(&self.binding(), &b.sig)?;
        Ok(PeerIdentity { public, name: b.name, platform: b.platform })
    }
}

impl Drop for PairingPake {
    fn drop(&mut self) {
        if let Some(k) = self.key.as_mut() {
            k.zeroize();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_succeeds_with_same_code() {
        let sid = [5u8; 16];
        let (mut c, ma) = PairingPake::start(PakeRole::Client, "483910", sid);
        let (mut h, mb) = PairingPake::start(PakeRole::Host, "483910", sid);
        c.finish(&mb).unwrap();
        h.finish(&ma).unwrap();
        let ci = Identity::generate();
        let hi = Identity::generate();
        let cbox = c.seal_identity(&ci, "Fold", "android").unwrap();
        let hbox = h.seal_identity(&hi, "Studio", "macos").unwrap();
        let host_seen = h.open_identity(&cbox).unwrap();
        let client_seen = c.open_identity(&hbox).unwrap();
        assert_eq!(host_seen.public, ci.public());
        assert_eq!(client_seen.public, hi.public());
        assert_eq!(client_seen.name, "Studio");
    }

    #[test]
    fn wrong_code_fails_closed() {
        let sid = [5u8; 16];
        let (mut c, ma) = PairingPake::start(PakeRole::Client, "483910", sid);
        let (mut h, mb) = PairingPake::start(PakeRole::Host, "483911", sid);
        c.finish(&mb).unwrap();
        h.finish(&ma).unwrap();
        let ci = Identity::generate();
        let cbox = c.seal_identity(&ci, "Fold", "android").unwrap();
        assert!(h.open_identity(&cbox).is_err());
    }

    #[test]
    fn different_session_fails() {
        let (mut c, ma) = PairingPake::start(PakeRole::Client, "111111", [1; 16]);
        let (mut h, mb) = PairingPake::start(PakeRole::Host, "111111", [2; 16]);
        c.finish(&mb).unwrap();
        h.finish(&ma).unwrap();
        let hi = Identity::generate();
        let hbox = h.seal_identity(&hi, "x", "y").unwrap();
        assert!(c.open_identity(&hbox).is_err());
    }
}
