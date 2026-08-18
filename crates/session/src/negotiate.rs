//! Capability negotiation: intersect client and host capabilities into the
//! `Negotiated` set the session runs with. Deterministic and order-preserving
//! (codec preference follows the *host* list, since the host encodes).

use stream_protocol::control::{Capabilities, Negotiated};

pub fn negotiate(version: u16, client: &Capabilities, host: &Capabilities) -> Option<Negotiated> {
    // Video: first host-preferred codec the client also supports.
    let video_codec = host.video_codecs.iter().copied().find(|c| client.video_codecs.contains(c))?;
    let audio = host.audio && client.audio;
    let audio_codec = if audio {
        host.audio_codecs.iter().copied().find(|c| client.audio_codecs.contains(c))
    } else {
        None
    };
    let desktop_modes: Vec<_> = host.desktop_modes.iter().copied().filter(|m| client.desktop_modes.contains(m)).collect();
    if desktop_modes.is_empty() {
        return None;
    }
    let extensions: Vec<_> = host.extensions.iter().filter(|e| client.extensions.contains(*e)).cloned().collect();
    Some(Negotiated {
        version,
        video_codec,
        audio_codec: if audio { audio_codec } else { None },
        desktop_modes,
        audio,
        clipboard: host.clipboard && client.clipboard,
        file_transfer: host.file_transfer && client.file_transfer,
        client_cursor: host.client_cursor && client.client_cursor,
        window_streaming: host.window_streaming && client.window_streaming,
        extensions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use stream_protocol::codec::{DesktopMode, VideoCodec};

    #[test]
    fn intersects_and_prefers_host_codec_order() {
        let mut host = Capabilities { video_codecs: vec![VideoCodec::Av1, VideoCodec::H265, VideoCodec::H264], ..Default::default() };
        host.window_streaming = true;
        host.audio = true;
        let client = Capabilities { video_codecs: vec![VideoCodec::H264, VideoCodec::H265], audio: true, ..Default::default() };
        let n = negotiate(1, &client, &host).unwrap();
        assert_eq!(n.video_codec, VideoCodec::H265); // highest common in host order
        assert!(n.audio);
        assert!(!n.window_streaming); // client didn't advertise it
        assert_eq!(n.desktop_modes, vec![DesktopMode::Display]);
    }

    #[test]
    fn no_common_codec_fails() {
        let host = Capabilities { video_codecs: vec![VideoCodec::Av1], ..Default::default() };
        let client = Capabilities { video_codecs: vec![VideoCodec::H264], ..Default::default() };
        assert!(negotiate(1, &client, &host).is_none());
    }
}
