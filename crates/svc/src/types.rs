//! JSON wire types for the control plane. Mirrors docs/service-api.md; the
//! service (`services/api`) uses these same shapes. Unknown fields ignored.

use serde::{Deserialize, Serialize};
use stream_protocol::DeviceId;
use stream_transport::Candidates;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterRequest {
    pub name: String,
    pub platform: String,
    pub kind: DeviceKind,
    pub version: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceKind {
    Host,
    Client,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterReply {
    pub device_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairStartReply {
    pub session_id: String,
    pub code: String,
    pub expires_in_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairClaimRequest {
    pub code: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairClaimReply {
    pub session_id: String,
    pub host: PeerSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerSummary {
    pub device_id: String,
    pub name: String,
    pub platform: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Computer {
    pub device_id: String,
    pub name: String,
    pub platform: String,
    pub online: bool,
    pub last_seen: u64,
    #[serde(default)]
    pub caps: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComputersReply {
    pub computers: Vec<Computer>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayInfo {
    pub addr: String,
    pub server_name: String,
    /// base64 DER of a pinned relay cert (dev); absent in production.
    #[serde(default)]
    pub cert_pin_der: Option<String>,
    /// base64url Ed25519 service public key (verifies RelayGrants).
    pub service_public: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionCreateRequest {
    pub host: String,
    pub candidates: Candidates,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionCreateReply {
    pub session_id: String,
    pub relay: RelayInfo,
    /// base64 CBOR RelayGrant for *this* device.
    pub grant: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionGetReply {
    pub state: SessionAnswerState,
    #[serde(default)]
    pub host_candidates: Option<Candidates>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionAnswerState {
    Pending,
    Answered,
    Rejected,
}

/// Presence socket messages (host ⇄ api). Tagged with `t`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum PresenceMsg {
    Hello { name: String, platform: String, caps: serde_json::Value, candidates: Candidates },
    Ping,
    Pong {
        #[serde(default)]
        reflexive: Option<String>,
    },
    Offer {
        session_id: String,
        client: PeerSummary,
        candidates: Candidates,
        relay: RelayInfo,
        /// base64 CBOR RelayGrant for the host role.
        grant: String,
    },
    Answer {
        session_id: String,
        accept: bool,
        #[serde(default)]
        candidates: Option<Candidates>,
    },
    /// Host → api: a client device's pairing has been revoked; api deletes the pairing row.
    Revoke { device_id: String },
}

#[derive(Debug, Clone, Deserialize)]
pub struct ApiErrorBody {
    pub error: String,
    #[serde(default)]
    pub message: String,
}

pub fn device_id_hex(id: &DeviceId) -> String {
    id.to_hex()
}
