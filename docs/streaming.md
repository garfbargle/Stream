# Streaming

The pipeline is built around one rule: **the newest useful state wins**. A remote desktop is not a movie; a late frame is a lie about the present.

## Pipeline & queue bounds

```
capture (SCK queue 3, chan cap 2, newest-wins)
  → encode (1 in flight; skipped if client in-flight > 3)
  → packetize (≤ datagram size)
  → QUIC datagrams (256 KB send buffer; drops counted, never block input)
  → reassembly (≤4 partials, stale/superseded dropped)
  → decoder feed (≤2 pending, oldest dropped)
  → hardware decode (1–2 frames)
  → present (immediate render; SurfaceView/canvas at next scanout)
```

Every stage is bounded; nothing accumulates seconds of latency. When any stage falls behind, older work is discarded at the earliest possible point (cheapest place to drop is before encode).

## Freshness decisions

* Host: capture events drain to the newest frame; skipped frames are counted as `dropped_stale`.
* Host: if acked in-flight frames exceed 3, the frame isn't even encoded.
* Client: reassembly delivers the newest decodable state; incomplete frames behind a newer complete frame die after 200 ms or on cap pressure.
* Client decoder feed drops oldest-pending, keeps latest.

## Static desktops

ScreenCaptureKit emits nothing when pixels don't change (and an explicit idle status); the host then sends `Control::Idle` keepalives (~1/5 s, few bytes) instead of frames. A static desktop costs ≈0 bandwidth. Cursor-only movement never re-encodes the screen: cursor position/shape travel on the Cursor channel and the client renders the pointer locally.

## Acks (know what the client consumed)

Send-complete ≠ seen. Every frame id is acked at Received / Decoded / **Presented** / Dropped, with the client's decoder-queue depth and per-frame decode time. The host's `FrameTracker` uses this for the in-flight bound, congestion detection, repair confirmation, and the transit-time metric. `Presented` acks carry the frame's echo id so both sides can measure the interaction loop.

## Interaction latency

Measured, not inferred: input `EventId` → host injects → next captured frame carries `echo = newest injected id` → client presents that frame → `now - input.created`. Reported as `interaction_ms` (EWMA + last), separate from network RTT. This is the number the whole system is tuned against.

## Adaptation

`AdaptiveController` ticks 4×/s on: RTT vs session-min baseline, loss, host in-flight, client decoder queue, client decode time, interaction latency.

* Congestion → bitrate ×0.6 immediately; persisting → fps ×⅔; still persisting → resolution step (1.0 → 0.75 → 0.5).
* Recovery is slow (8 clean ticks per step) and ordered: resolution first, then fps (capped by measured client decode speed), then bitrate (+20% steps).
* Priority order is fixed: interaction latency > frame rate > visual quality.

## Recovery

No periodic keyframes at steady state (`MaxKeyFrameInterval` effectively ∞). Keyframes happen at session start, target/resolution switch, and as *rate-limited* repair responses. `RepairPolicy`:

* Packet loss / decode error → intra-refresh when the encoder supports it, else a keyframe at most every 700 ms.
* Decoder reset / resume → keyframe (references are gone).
* Repair storms coalesce: one outstanding repair until the client acks progress past it.
* Frame flags already reserve `DISCARDABLE`, `LTR`, `REPAIR`, `INTRA_REFRESH` so long-term-reference and partial-repair strategies slot into the same wire format (VideoToolbox H.264 currently exposes none of these portably; the policy degrades to rate-limited keyframes).

## Codec path

H.264 hardware end-to-end: VideoToolbox encode (macOS host) → AVCC length-prefixed NALs + avcC extradata → WebCodecs `VideoDecoder` (desktop clients) / MediaCodec low-latency mode (Android). Codec negotiation is capability-ordered by the host, so H.265/AV1 arrive by adding encoder/decoder implementations and listing them — no protocol change.

## Bulk traffic (file transfer) — design requirement

Stream priorities order what has *not yet been sent*. Once QUIC hands packets to the socket they are FIFO, so an interactive packet waits behind every bulk byte already in the pipe: measured on loopback, an unpaced 64 KB-chunk file stream on the same connection costs keystrokes ~45 ms (p50–p90) against ~65 µs with video alone; shrinking the QUIC stream window from 1.25 MB to 256 KB brings it to ~3 ms, i.e. delay = bulk bytes in flight ÷ pipe rate. Video is unaffected because it is datagrams with a 128 KB ceiling and freshness drops.

Therefore, when file transfer is wired, bulk streams must be **paced at the application layer** so bytes in flight stay ≤ delivery rate × a few milliseconds (a delay-based bulk lane), or run on a separate QUIC connection. A small static window is not the answer: it would cap WAN throughput at window ÷ RTT while still allowing tens of ms of queueing on slow links. `crates/transport/tests/congestion.rs::keyboard_survives_video_and_file_congestion` pins the current measured bound (p90 < 100 ms, never lost or reordered) and should tighten to the interactive budget when pacing lands.

## Cursor

Server cursor is excluded from capture; the client renders the pointer from Cursor-channel updates (position coalesced to newest; shapes cached by id). Pointer feedback therefore has network latency but zero video-pipeline latency — under pointer capture the local pointer is hidden and the remote cursor (rendered by the host into its own UI state) is authoritative. The `interaction_ms` metric is the honest measure of how far ahead the local cursor runs.
