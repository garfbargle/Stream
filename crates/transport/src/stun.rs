//! Server-reflexive address discovery (STUN Binding, RFC 5389).
//!
//! Hole punching needs each peer to know the address its NAT presents to the
//! world. Local interface addresses are useless across a NAT, so without this
//! `Candidates.reflexive` stays empty and `punch` has nothing to aim at.
//!
//! A Binding Request is the whole mechanism: the server echoes back the source
//! address it saw, which *is* the mapping for this exact socket. It therefore
//! has to run on the same socket quinn will use — a second socket gets a second
//! mapping, and the peer would punch at a hole that was never opened. See
//! `endpoint::peer_endpoint_with_reflexive`, which is the only sanctioned way
//! to do that: it probes the bound socket before quinn takes ownership of it.
//!
//! We ask more than one server on purpose. Agreement means the NAT reuses one
//! mapping for every destination, so the address we advertise is the one the
//! peer will actually reach. Disagreement means the NAT picks a fresh port per
//! destination — RFC 4787 calls this address-dependent mapping, older writing
//! calls it symmetric — and then *no* advertised address can work. We report
//! that instead of advertising one, for the same reason `relay` is `Option`:
//! a peer must be able to tell "there is no usable address" from "here is one",
//! or it spends its connect budget punching at a fiction.
//!
//! Binding is unauthenticated by design and every default server is public, so
//! there are no credentials here. The transaction id is random so an off-path
//! attacker cannot forge a response and steer our candidate somewhere useful
//! to them.

use rand::RngCore;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;
use tokio::time::Instant;

/// Public STUN servers, run by two different operators so that comparing their
/// answers actually says something about the NAT. Both are anycast and free;
/// neither sees anything but the fact that some address asked.
pub const DEFAULT_STUN_SERVERS: &[&str] = &["stun.cloudflare.com:3478", "stun.l.google.com:19302"];

/// How the NAT allocates mappings, as far as the probes can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mapping {
    /// Every server that answered saw the same address: one mapping serves all
    /// destinations, so the peer will reach us at it. Punching can work.
    EndpointIndependent,
    /// Only one server answered. The address is probably right — most NATs are
    /// endpoint-independent — but nothing corroborates it.
    Unconfirmed,
    /// Servers disagreed: the NAT allocates per destination. Anything we
    /// advertise is stale the moment the peer uses it, and only a relay helps.
    AddressDependent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reflexive {
    /// The address the first responding server observed.
    pub addr: SocketAddr,
    pub mapping: Mapping,
}

impl Reflexive {
    /// The address worth advertising, if any.
    ///
    /// `AddressDependent` yields `None`: we know the peer cannot reach us there,
    /// and handing it over would only waste the peer's connect budget.
    pub fn advertisable(&self) -> Option<SocketAddr> {
        match self.mapping {
            Mapping::EndpointIndependent | Mapping::Unconfirmed => Some(self.addr),
            Mapping::AddressDependent => None,
        }
    }
}

const MAGIC_COOKIE: u32 = 0x2112_A442;
const BINDING_REQUEST: u16 = 0x0001;
const BINDING_SUCCESS: u16 = 0x0101;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// A STUN header is 20 bytes and its first two bits are zero — which is also
/// how a receiver tells STUN from QUIC, whose every packet sets one of the top
/// two bits (long header 0x80, short header's fixed bit 0x40).
const HEADER_LEN: usize = 20;

type TxId = [u8; 12];

/// Encode a Binding Request with no attributes.
fn binding_request(txid: &TxId) -> [u8; HEADER_LEN] {
    let mut msg = [0u8; HEADER_LEN];
    msg[0..2].copy_from_slice(&BINDING_REQUEST.to_be_bytes());
    msg[2..4].copy_from_slice(&0u16.to_be_bytes()); // no attributes
    msg[4..8].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
    msg[8..20].copy_from_slice(txid);
    msg
}

/// Decode a Binding Success Response, returning its transaction id and the
/// address it reports. Rejects anything that is not a well-formed success
/// response carrying a mapped address.
///
/// The caller must still check the transaction id against one it sent: that
/// check, not this function, is what makes a forged response useless.
fn parse_binding_response(buf: &[u8]) -> Option<(TxId, SocketAddr)> {
    if buf.len() < HEADER_LEN {
        return None;
    }
    let mtype = u16::from_be_bytes([buf[0], buf[1]]);
    let mlen = u16::from_be_bytes([buf[2], buf[3]]) as usize;
    let cookie = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    if mtype != BINDING_SUCCESS || cookie != MAGIC_COOKIE || buf.len() < HEADER_LEN + mlen {
        return None;
    }
    let mut txid: TxId = [0u8; 12];
    txid.copy_from_slice(&buf[8..20]);

    // Attributes are TLV, each padded to a 4-byte boundary. XOR-MAPPED-ADDRESS
    // is what any modern server sends; MAPPED-ADDRESS is the RFC 3489 spelling,
    // kept as a fallback because it costs four lines. XOR wins if both appear:
    // middleboxes that rewrite addresses in payloads cannot find the xor'd one.
    let body = &buf[HEADER_LEN..HEADER_LEN + mlen];
    let mut i = 0usize;
    let mut plain = None;
    while i + 4 <= body.len() {
        let at = u16::from_be_bytes([body[i], body[i + 1]]);
        let al = u16::from_be_bytes([body[i + 2], body[i + 3]]) as usize;
        let val_start = i + 4;
        let val_end = val_start.checked_add(al)?;
        if val_end > body.len() {
            return None;
        }
        let val = &body[val_start..val_end];
        match at {
            ATTR_XOR_MAPPED_ADDRESS => {
                if let Some(a) = decode_address(val, &txid, true) {
                    return Some((txid, a));
                }
            }
            ATTR_MAPPED_ADDRESS => plain = plain.or_else(|| decode_address(val, &txid, false)),
            _ => {}
        }
        i = val_end + (4 - al % 4) % 4;
    }
    plain.map(|a| (txid, a))
}

/// `[reserved][family][port][address]`, optionally xor'd with the cookie (and,
/// for IPv6, the transaction id) as RFC 5389 §15.2 specifies.
fn decode_address(val: &[u8], txid: &TxId, xor: bool) -> Option<SocketAddr> {
    if val.len() < 4 {
        return None;
    }
    let family = val[1];
    let mut port = u16::from_be_bytes([val[2], val[3]]);
    if xor {
        port ^= (MAGIC_COOKIE >> 16) as u16;
    }
    let cookie = MAGIC_COOKIE.to_be_bytes();
    match family {
        0x01 if val.len() >= 8 => {
            let mut o = [0u8; 4];
            o.copy_from_slice(&val[4..8]);
            if xor {
                for (b, k) in o.iter_mut().zip(cookie.iter()) {
                    *b ^= k;
                }
            }
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(o)), port))
        }
        0x02 if val.len() >= 20 => {
            let mut o = [0u8; 16];
            o.copy_from_slice(&val[4..20]);
            if xor {
                let key: Vec<u8> = cookie.iter().chain(txid.iter()).copied().collect();
                for (b, k) in o.iter_mut().zip(key.iter()) {
                    *b ^= k;
                }
            }
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(o)), port))
        }
        _ => None,
    }
}

struct Probe {
    server: String,
    addr: SocketAddr,
    txid: TxId,
    seen: Option<SocketAddr>,
}

/// Learn the reflexive address of `sock` by asking `servers`.
///
/// Returns `None` if nothing answered within `timeout` — a deployment with no
/// reachable STUN server is not an error, it just means this peer advertises
/// local candidates only, exactly as it did before any of this existed.
///
/// `sock` must be the socket the QUIC endpoint will own, and nothing else may
/// be reading it concurrently: this consumes datagrams.
pub async fn observe(sock: &tokio::net::UdpSocket, servers: &[String], timeout: Duration) -> Option<Reflexive> {
    let local = sock.local_addr().ok()?;
    let mut probes = resolve(servers, local.is_ipv4()).await;
    if probes.is_empty() {
        return None;
    }

    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 1500];
    // Three transmissions, spaced widely enough that a slow server is not
    // mistaken for a lost packet. RFC 5389's own RTO is 500 ms; a peer waiting
    // to connect is less patient than that, and a missed probe costs us only
    // the corroboration, not the address.
    for attempt in 0..3u32 {
        for p in probes.iter().filter(|p| p.seen.is_none()) {
            let _ = sock.send_to(&binding_request(&p.txid), p.addr).await;
        }
        let round = Instant::now() + Duration::from_millis(250) * (attempt + 1);
        let mut errors = 0;
        while probes.iter().any(|p| p.seen.is_none()) {
            let until = round.min(deadline);
            match tokio::time::timeout_at(until, sock.recv_from(&mut buf)).await {
                Ok(Ok((n, from))) => {
                    let Some((txid, addr)) = parse_binding_response(&buf[..n]) else { continue };
                    // Match on the transaction id, and only accept it from the
                    // server we sent it to: two checks an off-path forger has
                    // to beat, not one.
                    if let Some(p) = probes.iter_mut().find(|p| p.txid == txid && p.addr == from) {
                        tracing::debug!(server = %p.server, %addr, "stun observed");
                        p.seen = Some(addr);
                    }
                }
                // A read error here is normally an ICMP port-unreachable queued
                // against an earlier send. Keep listening — the other server may
                // still answer — but do not spin on a socket that only errors.
                Ok(Err(e)) => {
                    errors += 1;
                    if errors > 16 {
                        tracing::debug!("stun socket errors: {e}");
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        if probes.iter().all(|p| p.seen.is_some()) || Instant::now() >= deadline {
            break;
        }
    }

    let seen: Vec<SocketAddr> = probes.iter().filter_map(|p| p.seen).collect();
    let addr = *seen.first()?;
    let mapping = if seen.len() < 2 {
        Mapping::Unconfirmed
    } else if seen.iter().all(|a| *a == addr) {
        Mapping::EndpointIndependent
    } else {
        Mapping::AddressDependent
    };
    Some(Reflexive { addr, mapping })
}

/// Resolve each server to one address of the socket's own family. Mixing
/// families would make `send_to` fail on every probe.
async fn resolve(servers: &[String], want_v4: bool) -> Vec<Probe> {
    let mut probes = Vec::new();
    for server in servers {
        let Ok(mut addrs) = tokio::net::lookup_host(server.as_str()).await else {
            tracing::debug!(%server, "stun server did not resolve");
            continue;
        };
        let Some(addr) = addrs.find(|a| a.is_ipv4() == want_v4) else {
            continue;
        };
        let mut txid: TxId = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut txid);
        probes.push(Probe { server: server.clone(), addr, txid, seen: None });
    }
    probes
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 5769 §2.2, the IPv4 sample response, byte for byte. Decoding these
    /// is the whole contract with every STUN server in the world, so the test
    /// is the published vector rather than something we encoded ourselves.
    const RFC5769_IPV4_RESPONSE: &[u8] = &[
        0x01, 0x01, 0x00, 0x3c, 0x21, 0x12, 0xa4, 0x42, 0xb7, 0xe7, 0xa7, 0x01, 0xbc, 0x34, 0xd6, 0x86,
        0xfa, 0x87, 0xdf, 0xae, 0x80, 0x22, 0x00, 0x0b, 0x74, 0x65, 0x73, 0x74, 0x20, 0x76, 0x65, 0x63,
        0x74, 0x6f, 0x72, 0x20, 0x00, 0x20, 0x00, 0x08, 0x00, 0x01, 0xa1, 0x47, 0xe1, 0x12, 0xa6, 0x43,
        0x00, 0x08, 0x00, 0x14, 0x2b, 0x91, 0xf5, 0x99, 0xfd, 0x9e, 0x90, 0xc3, 0x8c, 0x74, 0x89, 0xf9,
        0x2a, 0xf9, 0xba, 0x53, 0xf0, 0x6b, 0xe7, 0xd7, 0x80, 0x28, 0x00, 0x04, 0xc0, 0x7d, 0x4c, 0x96,
    ];

    /// RFC 5769 §2.3, the IPv6 sample response. IPv6 xors with the transaction
    /// id as well as the cookie, which is the part that is easy to get wrong.
    const RFC5769_IPV6_RESPONSE: &[u8] = &[
        0x01, 0x01, 0x00, 0x48, 0x21, 0x12, 0xa4, 0x42, 0xb7, 0xe7, 0xa7, 0x01, 0xbc, 0x34, 0xd6, 0x86,
        0xfa, 0x87, 0xdf, 0xae, 0x80, 0x22, 0x00, 0x0b, 0x74, 0x65, 0x73, 0x74, 0x20, 0x76, 0x65, 0x63,
        0x74, 0x6f, 0x72, 0x20, 0x00, 0x20, 0x00, 0x14, 0x00, 0x02, 0xa1, 0x47, 0x01, 0x13, 0xa9, 0xfa,
        0xa5, 0xd3, 0xf1, 0x79, 0xbc, 0x25, 0xf4, 0xb5, 0xbe, 0xd2, 0xb9, 0xd9, 0x00, 0x08, 0x00, 0x14,
        0xa3, 0x82, 0x95, 0x4e, 0x4b, 0xe6, 0x7b, 0xf1, 0x17, 0x84, 0xc9, 0x7c, 0x82, 0x92, 0xc2, 0x75,
        0xbf, 0xe3, 0xed, 0x41, 0x80, 0x28, 0x00, 0x04, 0xc8, 0xfb, 0x0b, 0x4c,
    ];

    const RFC5769_TXID: TxId = [0xb7, 0xe7, 0xa7, 0x01, 0xbc, 0x34, 0xd6, 0x86, 0xfa, 0x87, 0xdf, 0xae];

    #[test]
    fn it_decodes_the_rfc_5769_ipv4_vector() {
        let (txid, addr) = parse_binding_response(RFC5769_IPV4_RESPONSE).expect("well-formed response");
        assert_eq!(txid, RFC5769_TXID);
        assert_eq!(addr, "192.0.2.1:32853".parse().unwrap());
    }

    #[test]
    fn it_decodes_the_rfc_5769_ipv6_vector() {
        let (txid, addr) = parse_binding_response(RFC5769_IPV6_RESPONSE).expect("well-formed response");
        assert_eq!(txid, RFC5769_TXID);
        assert_eq!(addr, "[2001:db8:1234:5678:11:2233:4455:6677]:32853".parse().unwrap());
    }

    #[test]
    fn a_request_round_trips_its_transaction_id() {
        let txid: TxId = [9u8; 12];
        let req = binding_request(&txid);
        assert_eq!(u16::from_be_bytes([req[0], req[1]]), BINDING_REQUEST);
        assert_eq!(u32::from_be_bytes([req[4], req[5], req[6], req[7]]), MAGIC_COOKIE);
        assert_eq!(&req[8..20], &txid);
        // The top two bits are zero: this is what lets a receiver tell a STUN
        // message from a QUIC packet on a shared socket.
        assert_eq!(req[0] & 0xc0, 0);
    }

    #[test]
    fn it_rejects_responses_it_must_not_believe() {
        // A request, not a success response.
        assert!(parse_binding_response(&binding_request(&[1u8; 12])).is_none());
        // Right shape, wrong magic cookie.
        let mut bad = RFC5769_IPV4_RESPONSE.to_vec();
        bad[4] ^= 0xff;
        assert!(parse_binding_response(&bad).is_none());
        // Truncated below the header, and truncated mid-attribute.
        assert!(parse_binding_response(&RFC5769_IPV4_RESPONSE[..12]).is_none());
        assert!(parse_binding_response(&RFC5769_IPV4_RESPONSE[..HEADER_LEN + 8]).is_none());
        assert!(parse_binding_response(&[]).is_none());
    }

    #[test]
    fn an_attribute_length_cannot_run_off_the_end() {
        // A hostile length field must not panic or index out of bounds.
        let mut evil = RFC5769_IPV4_RESPONSE.to_vec();
        evil[HEADER_LEN + 2] = 0xff;
        evil[HEADER_LEN + 3] = 0xff;
        assert!(parse_binding_response(&evil).is_none());
    }

    #[test]
    fn an_address_dependent_mapping_is_not_advertised() {
        let addr: SocketAddr = "203.0.113.5:4000".parse().unwrap();
        assert_eq!(Reflexive { addr, mapping: Mapping::EndpointIndependent }.advertisable(), Some(addr));
        assert_eq!(Reflexive { addr, mapping: Mapping::Unconfirmed }.advertisable(), Some(addr));
        // Known-wrong beats plausible-wrong: the peer is told nothing rather
        // than told an address it cannot reach.
        assert_eq!(Reflexive { addr, mapping: Mapping::AddressDependent }.advertisable(), None);
    }
}
