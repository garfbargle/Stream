//! Service authentication tokens.
//!
//! * `DeviceAuth`: a device proves ownership of its identity to the API with a
//!   fresh signed timestamp+nonce (no passwords, no long-lived bearer secrets).
//! * `RelayGrant`: the signaling service issues a short-lived grant, signed with
//!   the service key, that lets a device attach to one relay session in one
//!   role. The relay verifies grants offline and never talks to the API.

use crate::{CryptoError, Identity, PublicIdentity, Result};
use serde::{Deserialize, Serialize};
use stream_protocol::{DeviceId, SessionId};

const AUTH_CONTEXT: &[u8] = b"stream-device-auth-v1";
const GRANT_CONTEXT: &[u8] = b"stream-relay-grant-v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceAuth {
    pub public: PublicIdentity,
    pub ts: u64,
    #[serde(with = "serde_bytes")]
    pub nonce: [u8; 16],
    #[serde(with = "serde_bytes")]
    pub sig: Vec<u8>,
}

fn auth_msg(public: &PublicIdentity, ts: u64, nonce: &[u8; 16]) -> Vec<u8> {
    let mut m = AUTH_CONTEXT.to_vec();
    m.extend_from_slice(&public.0);
    m.extend_from_slice(&ts.to_le_bytes());
    m.extend_from_slice(nonce);
    m
}

impl DeviceAuth {
    pub fn create(id: &Identity, now_unix: u64) -> Self {
        let mut nonce = [0u8; 16];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut nonce);
        let public = id.public();
        let sig = id.sign(&auth_msg(&public, now_unix, &nonce)).to_vec();
        Self { public, ts: now_unix, nonce, sig }
    }
    /// Verify signature and freshness (±`skew_secs`). Nonce replay must be
    /// tracked by the caller (see `services/api`).
    pub fn verify(&self, now_unix: u64, skew_secs: u64) -> Result<DeviceId> {
        if self.ts.abs_diff(now_unix) > skew_secs {
            return Err(CryptoError::Signature);
        }
        self.public.verify(&auth_msg(&self.public, self.ts, &self.nonce), &self.sig)?;
        Ok(self.public.device_id())
    }
    pub fn to_header(&self) -> String {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(stream_protocol::to_cbor(self))
    }
    pub fn from_header(s: &str) -> Result<Self> {
        use base64::Engine;
        let b = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s.trim()).map_err(|_| CryptoError::Signature)?;
        stream_protocol::from_cbor(&b).map_err(|_| CryptoError::Signature)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GrantRole {
    Host,
    Client,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayGrant {
    pub session: SessionId,
    pub device: DeviceId,
    pub role: GrantRole,
    pub exp: u64,
    #[serde(with = "serde_bytes")]
    pub sig: Vec<u8>,
}

fn grant_msg(session: &SessionId, device: &DeviceId, role: GrantRole, exp: u64) -> Vec<u8> {
    let mut m = GRANT_CONTEXT.to_vec();
    m.extend_from_slice(&session.0);
    m.extend_from_slice(&device.0);
    m.push(match role {
        GrantRole::Host => 0,
        GrantRole::Client => 1,
    });
    m.extend_from_slice(&exp.to_le_bytes());
    m
}

impl RelayGrant {
    pub fn issue(service: &Identity, session: SessionId, device: DeviceId, role: GrantRole, exp: u64) -> Self {
        let sig = service.sign(&grant_msg(&session, &device, role, exp)).to_vec();
        Self { session, device, role, exp, sig }
    }
    pub fn verify(&self, service: &PublicIdentity, now_unix: u64) -> Result<()> {
        if now_unix > self.exp {
            return Err(CryptoError::Signature);
        }
        service.verify(&grant_msg(&self.session, &self.device, self.role, self.exp), &self.sig)
    }
    pub fn encode(&self) -> Vec<u8> {
        stream_protocol::to_cbor(self)
    }
    pub fn decode(b: &[u8]) -> Result<Self> {
        stream_protocol::from_cbor(b).map_err(|_| CryptoError::Signature)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn device_auth() {
        let id = Identity::generate();
        let a = DeviceAuth::create(&id, 1000);
        let h = a.to_header();
        let b = DeviceAuth::from_header(&h).unwrap();
        assert_eq!(b.verify(1010, 60).unwrap(), id.device_id());
        assert!(b.verify(2000, 60).is_err());
    }
    #[test]
    fn relay_grant() {
        let svc = Identity::generate();
        let dev = Identity::generate();
        let g = RelayGrant::issue(&svc, SessionId([1; 16]), dev.device_id(), GrantRole::Host, 500);
        let g2 = RelayGrant::decode(&g.encode()).unwrap();
        g2.verify(&svc.public(), 400).unwrap();
        assert!(g2.verify(&svc.public(), 600).is_err());
        assert!(g2.verify(&dev.public(), 400).is_err());
    }
}
