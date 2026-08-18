//! Split an encoded frame into datagram-sized `VideoPacket`s.

use crate::EncodedFrame;
use stream_protocol::codec::VideoCodec;
use stream_protocol::video::{flags, VideoPacket};

/// Split `frame` into packets whose *payload* fits `max_payload` bytes
/// (`Link::max_datagram_payload()` minus the video header).
pub fn packetize(frame: &EncodedFrame, codec: VideoCodec, max_payload: usize) -> Vec<VideoPacket> {
    let max_payload = max_payload.max(256);
    let data = &frame.data;
    let count = data.len().div_ceil(max_payload).max(1);
    assert!(count <= u16::MAX as usize, "frame too large to packetize");
    let mut fl = 0u8;
    if frame.keyframe {
        fl |= flags::KEYFRAME;
    }
    if frame.discardable {
        fl |= flags::DISCARDABLE;
    }
    if frame.echo.0 != 0 {
        fl |= flags::HAS_ECHO;
    }
    (0..count)
        .map(|i| {
            let start = i * max_payload;
            let end = (start + max_payload).min(data.len());
            VideoPacket {
                frame_id: frame.frame_id,
                index: i as u16,
                count: count as u16,
                flags: fl,
                codec,
                echo: frame.echo,
                capture_ts_us: frame.capture_ts_us,
                width: frame.width,
                height: frame.height,
                payload: data.slice(start..end),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use stream_protocol::{EventId, FrameId};

    fn frame(len: usize) -> EncodedFrame {
        EncodedFrame {
            frame_id: FrameId(9),
            keyframe: true,
            discardable: false,
            echo: EventId(5),
            capture_ts_us: 77,
            width: 1920,
            height: 1080,
            data: Bytes::from(vec![0xAB; len]),
            encode_us: 3000,
        }
    }

    #[test]
    fn splits_and_reassembles() {
        let f = frame(3001);
        let pkts = packetize(&f, VideoCodec::H264, 1000);
        assert_eq!(pkts.len(), 4);
        assert!(pkts.iter().all(|p| p.count == 4 && p.is_keyframe()));
        let total: usize = pkts.iter().map(|p| p.payload.len()).sum();
        assert_eq!(total, 3001);
        assert_eq!(pkts[3].payload.len(), 1);
    }

    #[test]
    fn empty_frame_yields_one_packet() {
        let f = frame(0);
        let pkts = packetize(&f, VideoCodec::H264, 1000);
        assert_eq!(pkts.len(), 1);
        assert_eq!(pkts[0].count, 1);
    }
}
