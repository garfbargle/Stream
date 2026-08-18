//! Per-channel AEAD. Each logical channel gets its own key (HKDF from the
//! session root key) and its own 64-bit sequence space, so datagram channels
//! can reorder freely without touching stream channels.
//!
//! Wire: `[seq: u64 LE][ciphertext || tag]`. AAD = channel id.
//! Nonce = seq (LE) || 4 zero bytes; unique per key by construction.
//!
//! Replay: reliable channels require strictly increasing `seq`; datagram
//! channels accept a 1024-message sliding window (each seq at most once).

use crate::{CryptoError, Result, SessionKeys};
use bytes::{BufMut, Bytes, BytesMut};
use chacha20poly1305::aead::{AeadInPlace, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use hkdf::Hkdf;
use parking_lot::Mutex;
use sha2::Sha256;
use std::sync::atomic::{AtomicU64, Ordering};
use stream_protocol::ChannelId;
use zeroize::Zeroize;

pub const OVERHEAD: usize = 8 + 16;

/// Sliding replay window for unordered channels.
#[derive(Debug)]
pub struct ReplayWindow {
    highest: u64,
    /// bit i set ⇒ seq (highest - i) seen. Bit 0 = highest.
    bits: [u64; 16],
}

impl Default for ReplayWindow {
    fn default() -> Self {
        Self::new()
    }
}

impl ReplayWindow {
    pub const SIZE: u64 = 1024;
    pub fn new() -> Self {
        Self { highest: 0, bits: [0; 16] }
    }
    fn get(&self, i: u64) -> bool {
        self.bits[(i / 64) as usize] >> (i % 64) & 1 == 1
    }
    fn set(&mut self, i: u64) {
        self.bits[(i / 64) as usize] |= 1 << (i % 64);
    }
    /// Check-and-mark. Sequence numbers start at 1 (0 is never valid).
    pub fn accept(&mut self, seq: u64) -> bool {
        if seq == 0 {
            return false;
        }
        if seq > self.highest {
            let shift = seq - self.highest;
            if shift >= Self::SIZE {
                self.bits = [0; 16];
            } else {
                // shift bitset left by `shift`
                let words = (shift / 64) as usize;
                let bitsn = (shift % 64) as u32;
                let mut nb = [0u64; 16];
                for i in (0..16).rev() {
                    let src = i as isize - words as isize;
                    if src < 0 {
                        continue;
                    }
                    let mut v = self.bits[src as usize] << bitsn;
                    if bitsn > 0 && src >= 1 {
                        v |= self.bits[src as usize - 1] >> (64 - bitsn);
                    }
                    nb[i] = v;
                }
                self.bits = nb;
            }
            self.highest = seq;
            self.set(0);
            return true;
        }
        let d = self.highest - seq;
        if d >= Self::SIZE || self.get(d) {
            return false;
        }
        self.set(d);
        true
    }
}

struct Dir {
    cipher: ChaCha20Poly1305,
    /// send: next seq to use. recv (ordered): last accepted seq.
    seq: AtomicU64,
    window: Mutex<ReplayWindow>,
}

/// Cipher for one channel in both directions.
pub struct ChannelCipher {
    id: ChannelId,
    send: Dir,
    recv: Dir,
}

impl ChannelCipher {
    fn nonce(seq: u64) -> Nonce {
        let mut n = [0u8; 12];
        n[..8].copy_from_slice(&seq.to_le_bytes());
        Nonce::from(n)
    }

    /// Encrypt `plain` into a framed message.
    pub fn seal(&self, plain: &[u8]) -> Bytes {
        let seq = self.send.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let mut buf = Vec::with_capacity(plain.len() + 16);
        buf.extend_from_slice(plain);
        self.send
            .cipher
            .encrypt_in_place(&Self::nonce(seq), &[self.id as u8], &mut buf)
            .expect("aead encrypt");
        let mut out = BytesMut::with_capacity(8 + buf.len());
        out.put_u64_le(seq);
        out.put_slice(&buf);
        out.freeze()
    }

    /// Decrypt a framed message. Enforces replay protection.
    pub fn open(&self, msg: &[u8]) -> Result<Vec<u8>> {
        if msg.len() < OVERHEAD {
            return Err(CryptoError::Decrypt);
        }
        let seq = u64::from_le_bytes(msg[..8].try_into().unwrap());
        // Check replay *before* decrypting for cheap rejection, but only commit after auth.
        if self.id.is_datagram() {
            let w = self.recv.window.lock();
            if seq == 0 || (seq <= w.highest && (w.highest - seq >= ReplayWindow::SIZE || w.get(w.highest - seq))) {
                return Err(CryptoError::Replay);
            }
        } else if seq <= self.recv.seq.load(Ordering::Relaxed) {
            return Err(CryptoError::Replay);
        }
        let mut buf = msg[8..].to_vec();
        self.recv
            .cipher
            .decrypt_in_place(&Self::nonce(seq), &[self.id as u8], &mut buf)
            .map_err(|_| CryptoError::Decrypt)?;
        if self.id.is_datagram() {
            if !self.recv.window.lock().accept(seq) {
                return Err(CryptoError::Replay);
            }
        } else {
            // strictly increasing; tolerate concurrent readers by max
            let prev = self.recv.seq.fetch_max(seq, Ordering::Relaxed);
            if seq <= prev {
                return Err(CryptoError::Replay);
            }
        }
        Ok(buf)
    }

    pub fn id(&self) -> ChannelId {
        self.id
    }
}

/// All channel ciphers for a session.
pub struct ChannelKeys {
    ciphers: Vec<ChannelCipher>,
}

impl ChannelKeys {
    pub fn derive(keys: &SessionKeys) -> Self {
        let mut ciphers = Vec::with_capacity(ChannelId::ALL.len());
        for ch in ChannelId::ALL {
            let mk = |root: &[u8; 32]| {
                let hk = Hkdf::<Sha256>::new(Some(b"stream-channel-v1"), root);
                let mut k = [0u8; 32];
                hk.expand(&[ch as u8], &mut k).expect("hkdf len");
                let c = ChaCha20Poly1305::new(Key::from_slice(&k));
                k.zeroize();
                c
            };
            ciphers.push(ChannelCipher {
                id: ch,
                send: Dir { cipher: mk(&keys.send), seq: AtomicU64::new(0), window: Mutex::new(ReplayWindow::new()) },
                recv: Dir { cipher: mk(&keys.recv), seq: AtomicU64::new(0), window: Mutex::new(ReplayWindow::new()) },
            });
        }
        Self { ciphers }
    }
    pub fn channel(&self, id: ChannelId) -> &ChannelCipher {
        &self.ciphers[id as usize]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Handshake, HandshakeRole, Identity};
    use stream_protocol::SessionId;

    fn pair() -> (ChannelKeys, ChannelKeys) {
        let c = Identity::generate();
        let h = Identity::generate();
        let sid = SessionId([3; 16]);
        let mut ci = Handshake::new(HandshakeRole::Initiator, &c, Some(&h.public()), sid).unwrap();
        let mut hi = Handshake::new(HandshakeRole::Responder, &h, Some(&c.public()), sid).unwrap();
        hi.read_message(&ci.write_message().unwrap()).unwrap();
        ci.read_message(&hi.write_message().unwrap()).unwrap();
        hi.read_message(&ci.write_message().unwrap()).unwrap();
        (ChannelKeys::derive(&ci.finish().unwrap()), ChannelKeys::derive(&hi.finish().unwrap()))
    }

    #[test]
    fn seal_open_ordered_and_replay() {
        let (a, b) = pair();
        let m1 = a.channel(ChannelId::Input).seal(b"one");
        let m2 = a.channel(ChannelId::Input).seal(b"two");
        assert_eq!(b.channel(ChannelId::Input).open(&m1).unwrap(), b"one");
        assert!(matches!(b.channel(ChannelId::Input).open(&m1), Err(CryptoError::Replay)));
        assert_eq!(b.channel(ChannelId::Input).open(&m2).unwrap(), b"two");
        // Cross-channel confusion fails (different key + AAD).
        assert!(b.channel(ChannelId::Control).open(&m2).is_err());
        // Tampering fails.
        let mut t = m2.to_vec();
        *t.last_mut().unwrap() ^= 1;
        assert!(matches!(b.channel(ChannelId::Input).open(&t), Err(CryptoError::Decrypt) | Err(CryptoError::Replay)));
    }

    #[test]
    fn datagram_reorder_ok_replay_not() {
        let (a, b) = pair();
        let msgs: Vec<_> = (0..5).map(|i| a.channel(ChannelId::Video).seal(&[i])).collect();
        let v = b.channel(ChannelId::Video);
        assert!(v.open(&msgs[4]).is_ok());
        assert!(v.open(&msgs[1]).is_ok());
        assert!(v.open(&msgs[0]).is_ok());
        assert!(matches!(v.open(&msgs[1]), Err(CryptoError::Replay)));
        assert!(v.open(&msgs[3]).is_ok());
        assert!(v.open(&msgs[2]).is_ok());
    }

    #[test]
    fn replay_window_semantics() {
        let mut w = ReplayWindow::new();
        assert!(!w.accept(0));
        assert!(w.accept(1));
        assert!(!w.accept(1));
        assert!(w.accept(1000));
        assert!(w.accept(999));
        assert!(!w.accept(999));
        assert!(w.accept(3000));
        assert!(!w.accept(1000)); // fell out of window
        assert!(w.accept(3000 - 1023));
        assert!(!w.accept(3000 - 1024));
        assert!(w.accept(2999));
        assert!(!w.accept(2999));
        // large jump
        assert!(w.accept(1_000_000));
        assert!(w.accept(999_999));
        assert!(!w.accept(3000));
    }

    #[test]
    fn bidirectional() {
        let (a, b) = pair();
        let m = b.channel(ChannelId::Cursor).seal(b"cursor");
        assert_eq!(a.channel(ChannelId::Cursor).open(&m).unwrap(), b"cursor");
    }
}
