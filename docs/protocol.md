# Protocol

Version 1. Definitions live in `crates/protocol`; this file explains the wire.

## Carriers

A session runs over one QUIC connection (direct peer link or through the relay — identical either way). Each logical channel is one uni stream or the datagram space, tagged by a leading channel byte:

* uni stream: `[channel u8]` then repeated `[len u32 LE][frame]`
* datagram: `[channel u8][frame]`

| id | channel | carrier | class |
|---|---|---|---|
| 0 | Control | bidi-equivalent (one uni each way) | interactive |
| 1 | Input | uni → host | interactive |
| 2 | Clipboard | uni each way | moderate |
| 3 | Video | datagrams + reliable control | fresh |
| 4 | Audio | datagrams | realtime |
| 5 | File | one uni stream per transfer | bulk |
| 6 | Diagnostics | uni each way | moderate |
| 7 | Cursor | uni → client | fresh |
| 8 | Ack | uni → host | interactive |
| 9 | AudioUp | datagrams → host | realtime |
| 10 | Handshake | uni stream, both ways | interactive (never encrypted) |

QUIC stream priorities: interactive 100 > realtime 80 > fresh 60 > moderate 40 > bulk 0. Input never shares a stream with anything else, so no amount of video or file traffic can delay it (verified by `crates/transport/tests/link.rs::input_is_not_blocked_by_video_flood`).

## Path selection

Both peers try a direct hole-punch and a relay attach at the same time, and both can succeed. Two rules keep them on the *same* link — without them each side can hold a different live link and no bytes ever flow:

1. **Direct punching is correlated.** Both peers dial (that is what opens the NAT mapping), so several connections can exist. The client picks one and marks it with a `stream-punch/1` datagram; the host adopts the marked connection and closes the rest.
2. **The client decides, the host follows the traffic.** The client prefers direct if it lands within 1.2 s of the relay, closes the other, and speaks on its choice. The host adopts whichever link delivers the first handshake message (`transport::adopt`).

## Encryption

After the QUIC hop (TLS is unauthenticated peer-to-peer; authenticated to the relay), the session runs Noise `XX_25519_ChaChaPoly_BLAKE2s` on the dedicated **Handshake** channel. Static keys are the X25519 form of each device's Ed25519 identity; the prologue binds `SessionId` + protocol version. The raw split keys feed HKDF-SHA256 with the channel id to derive one ChaCha20-Poly1305 key per channel per direction.

Every frame on every other channel is `[seq u64 LE][ciphertext+tag]`, AAD = channel id, nonce = seq. Reliable channels require strictly increasing seq; datagram channels use a 1024-entry sliding replay window. See `crates/crypto/src/channel.rs`.

The handshake has its own channel precisely so that no channel ever transitions from plaintext to ciphertext mid-stream. Such a transition is racy in both directions, and both races are real:

* **Sending**: a message queued while plaintext must not be sealed because keys arrived before the sender drained it. The encryption decision is therefore captured when a message is *enqueued* (`queue::Outgoing`), not when it is sent.
* **Receiving**: a peer can send its first encrypted frame before we finish installing our own keys. Readers on encrypted channels therefore *wait* for keys instead of treating an early frame as plaintext.

## Encodings

* **Hot paths** (Input, Video packets, Audio, Cursor position, Acks): fixed little-endian binary, structs in `protocol::{input,video,audio,cursor}`.
* **Everything else** (Control, Clipboard, Diagnostics, video config): CBOR with named fields. Decoders ignore unknown fields; new fields must be `#[serde(default)]`. Unknown Control messages are ignored, not errors.

## Negotiation

Client sends `Hello{version, min_version, device, caps, name}` as the first Control message after Noise. Host computes the intersection (`stream_session::negotiate`) and answers `HelloAck{negotiated, host_caps}` or `Reject{reason}`. Codec preference follows the host list order. `negotiate_version` picks the highest common version; v1 peers must accept unknown trailing enum variants by ignoring them.

## Video

`StartDesktop(DesktopRequest)` → `DesktopStarted{width,height,surface,host_width,host_height}` → stream.

Video channel messages carry a discriminator byte: `0` + CBOR `VideoControl` (Config with avcC extradata, Reset) sent reliably; `1` + binary `VideoPacket` as datagrams. A frame is split into `count` packets of ≤ one datagram each; header carries `frame_id, index/count, flags (keyframe/discardable/intra-refresh/LTR/repair), codec, echo, capture_ts, WxH`.

The client reassembles with a freshness policy (`stream_session::reassembly`): at most 4 partial frames, stale partials dropped once superseded, keyframes re-anchor across gaps, lost references trigger `RepairRequest`.

Acks (`AckMessage::Frame`) report Received / Decoded / Presented / Dropped with decoder queue depth and decode time. `RepairRequest{last_good, reason}` and `ReferenceAck` drive the host's `RepairPolicy` (intra-refresh preferred, keyframes rate-limited to ≥700 ms under repair pressure).

### Echo / interaction latency

Every input message carries a monotonic `EventId`. The host stamps each encoded frame with the newest event id injected before that frame's capture (`echo`). When the client *presents* a frame whose echo matches a pending input, the elapsed client-clock time is the end-to-end interaction latency: input → network → inject → capture → encode → network → decode → present.

## Input

`InputMessage = [event_id u32][client_ts_us u32][type u8][body]`. Pointer positions are normalized (0..=65535) to the streamed surface — clients never learn host pixel geometry, hosts never learn client window layout. Relative motion is remote pixels. Keys are USB HID usages (layout-independent scan-code semantics); `Text` carries committed Unicode for IME. Coalescing rules: consecutive absolute moves replace, relative moves/wheels sum, buttons/keys are never dropped or reordered.

## Pairing

Independent of everything above; runs over the service's pairing mailbox WS. `PairMsg` CBOR: `PakeA/PakeB` (SPAKE2 over code+session-id), then AEAD identity boxes signed over `BLAKE3("stream-pair-v1" ‖ session_id ‖ K)`, then `Done`. See docs/security.md for why a PAKE.

## Versioning rules

1. Never reuse or renumber channel ids, message type bytes, or flag bits.
2. New CBOR fields: `#[serde(default)]`.
3. New binary messages: new type byte; old peers drop unknown types.
4. New capabilities: add to `Capabilities` with default `false`, gate behavior on the negotiated result.
5. Breaking changes bump `PROTOCOL_VERSION`; `MIN_PROTOCOL_VERSION` moves only when support is genuinely removed.
