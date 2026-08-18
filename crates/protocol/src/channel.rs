use serde::{Deserialize, Serialize};

/// Logical channels. Each maps to an independent QUIC stream or to datagrams,
/// so no channel can block another.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ChannelId {
    /// Session control, negotiation, keepalives, display/window lists. Bidi stream.
    Control = 0,
    /// Mouse/keyboard/touch, client → host. Uni stream, tiny queue.
    Input = 1,
    /// Clipboard sync, both directions. Bidi stream.
    Clipboard = 2,
    /// Encoded video, host → client. Datagrams; parameter sets & repair over a stream.
    Video = 3,
    /// Encoded audio, host → client. Datagrams.
    Audio = 4,
    /// File transfer, both directions. One bidi stream per transfer.
    File = 5,
    /// Diagnostics snapshots, both directions. Uni streams, best effort.
    Diagnostics = 6,
    /// Cursor position/shape/visibility, host → client. Uni stream, coalesced.
    Cursor = 7,
    /// Frame / audio acknowledgements, client → host. Uni stream, tiny.
    Ack = 8,
    /// Microphone upstream, client → host. Datagrams.
    AudioUp = 9,
    /// Session handshake (Noise). Uni stream, **never** encrypted by the
    /// channel layer — it is what establishes the channel keys. Keeping it off
    /// Control removes any window in which a peer could send an encrypted
    /// frame on a channel whose keys the receiver has not installed yet.
    Handshake = 10,
}

impl ChannelId {
    pub const ALL: [ChannelId; 11] = [
        Self::Control,
        Self::Input,
        Self::Clipboard,
        Self::Video,
        Self::Audio,
        Self::File,
        Self::Diagnostics,
        Self::Cursor,
        Self::Ack,
        Self::AudioUp,
        Self::Handshake,
    ];

    pub fn from_u8(v: u8) -> Option<Self> {
        Self::ALL.iter().copied().find(|c| *c as u8 == v)
    }

    /// Whether messages on this channel are carried as unreliable datagrams
    /// (freshness-sensitive) rather than a reliable stream.
    pub fn is_datagram(self) -> bool {
        matches!(self, Self::Video | Self::Audio | Self::AudioUp)
    }

    /// Scheduling class, used by transport queues and relay prioritisation.
    /// True for channels the channel-layer cipher never touches.
    pub fn always_plaintext(self) -> bool {
        matches!(self, Self::Handshake)
    }

    pub fn class(self) -> TrafficClass {
        match self {
            Self::Control | Self::Input | Self::Ack | Self::Handshake => TrafficClass::Interactive,
            Self::Audio | Self::AudioUp => TrafficClass::Realtime,
            Self::Video | Self::Cursor => TrafficClass::Fresh,
            Self::Clipboard | Self::Diagnostics => TrafficClass::Moderate,
            Self::File => TrafficClass::Bulk,
        }
    }

    /// Bounded send-queue depth for this channel (messages).
    pub fn queue_depth(self) -> usize {
        match self.class() {
            TrafficClass::Interactive => 8,
            TrafficClass::Realtime => 4,
            TrafficClass::Fresh => 2,
            TrafficClass::Moderate => 32,
            TrafficClass::Bulk => 1024,
        }
    }
}

/// Traffic classes get different queueing policies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum TrafficClass {
    /// Extremely latency sensitive: control, input, acks. Never dropped, never behind video.
    Interactive,
    /// Latency sensitive & continuous: audio.
    Realtime,
    /// Freshness sensitive: video, cursor. Newest wins; stale dropped.
    Fresh,
    /// Moderately latency sensitive: clipboard, diagnostics.
    Moderate,
    /// Throughput sensitive: file transfer. Large buffers, lowest priority.
    Bulk,
}
