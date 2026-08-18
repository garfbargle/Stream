//! Clipboard synchronisation. Every change carries an origin so a device never
//! re-applies (and re-broadcasts) content it originated itself.

use crate::DeviceId;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ClipboardContent {
    Text(String),
    /// HTML/RTF alongside plain text.
    Rich { plain: String, html: Option<String>, rtf: Option<String> },
    /// PNG-encoded image.
    ImagePng(#[serde(with = "serde_bytes")] Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClipboardMessage {
    /// Device that produced this content.
    pub origin: DeviceId,
    /// Monotonic per-origin change counter.
    pub seq: u64,
    pub content: ClipboardContent,
}

/// Loop guard: tracks the last (origin, seq) applied locally so that a local
/// clipboard change caused by applying a remote message is not re-sent.
#[derive(Debug, Default, Clone)]
pub struct LoopGuard {
    last_applied: Option<(DeviceId, u64)>,
    /// Hash of the content we last applied from a remote, so a local
    /// clipboard-changed notification carrying identical bytes is suppressed.
    last_applied_hash: Option<u64>,
    local_seq: u64,
}

impl LoopGuard {
    pub fn new() -> Self {
        Self::default()
    }
    /// Returns true if this remote message should be applied.
    pub fn should_apply(&mut self, m: &ClipboardMessage, me: DeviceId) -> bool {
        if m.origin == me {
            return false;
        }
        if self.last_applied == Some((m.origin, m.seq)) {
            return false;
        }
        self.last_applied = Some((m.origin, m.seq));
        self.last_applied_hash = Some(hash_content(&m.content));
        true
    }
    /// Local clipboard changed to `content`. Returns a message to broadcast,
    /// or None if the change is an echo of something we just applied.
    pub fn local_change(&mut self, content: ClipboardContent, me: DeviceId) -> Option<ClipboardMessage> {
        let h = hash_content(&content);
        if self.last_applied_hash == Some(h) {
            return None;
        }
        self.local_seq += 1;
        self.last_applied_hash = None;
        Some(ClipboardMessage { origin: me, seq: self.local_seq, content })
    }
}

fn hash_content(c: &ClipboardContent) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    match c {
        ClipboardContent::Text(t) => {
            0u8.hash(&mut h);
            t.hash(&mut h)
        }
        ClipboardContent::Rich { plain, html, rtf } => {
            1u8.hash(&mut h);
            plain.hash(&mut h);
            html.hash(&mut h);
            rtf.hash(&mut h)
        }
        ClipboardContent::ImagePng(b) => {
            2u8.hash(&mut h);
            b.hash(&mut h)
        }
    }
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn dev(n: u8) -> DeviceId {
        DeviceId([n; 32])
    }
    #[test]
    fn no_loop() {
        let a = dev(1);
        let b = dev(2);
        let mut ga = LoopGuard::new();
        let mut gb = LoopGuard::new();
        // A copies "x", broadcasts.
        let m = ga.local_change(ClipboardContent::Text("x".into()), a).unwrap();
        // B applies it; B's OS clipboard changes; B must not re-broadcast.
        assert!(gb.should_apply(&m, b));
        assert!(gb.local_change(ClipboardContent::Text("x".into()), b).is_none());
        // Duplicate delivery ignored.
        assert!(!gb.should_apply(&m, b));
        // Own message ignored.
        assert!(!ga.should_apply(&m, a));
        // Genuine new change on B propagates.
        assert!(gb.local_change(ClipboardContent::Text("y".into()), b).is_some());
    }
}
