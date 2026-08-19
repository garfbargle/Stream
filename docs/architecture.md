# Architecture

Stream is a low-latency interactive computing system: one Host per computer, any number of paired Clients, a thin control plane, and a dumb encrypted relay. The whole design bends around one measurement — the time from a physical key/mouse event to the photon that reflects it.

## Decisions (and why)

| Area | Choice | Why |
|---|---|---|
| Shared core | Rust workspace (`crates/*`) | One protocol/crypto/session implementation for every platform; testable state machines. |
| Desktop apps | Tauri v2 (`apps/host`, `apps/desktop-client`) | Native shell + tiny UI; Rust core in-process; hardware decode via WebCodecs (VideoToolbox / Media Foundation) with the Rust core owning transport. |
| Android | Kotlin + Jetpack Compose over the Rust core via UniFFI (`crates/mobile-ffi`) | DeX, pointer capture, `MediaCodec`, `SurfaceView`, posture and lifecycle need direct Android APIs. |
| Transport | QUIC (quinn): one stream per logical channel + datagrams for video/audio | Independent streams and datagrams remove head-of-line blocking between input and video. Same code path for direct and relayed links. |
| Relay | QUIC relay that forwards streams/datagrams 1:1 between two peer connections | Relaying preserves per-channel independence; the relay only sees opaque ciphertext. |
| E2E crypto | Noise `XX` (snow) over the control stream binding Ed25519 device identities; per-channel ChaCha20-Poly1305 with monotonic sequence numbers | Mutual authentication from paired identities, forward secrecy per session, replay protection per channel; the relay's TLS is only hop security. |
| Pairing | 6-digit single-use code → short-lived pairing session on the service; identities exchanged inside a Noise `NN`+PSK(code) handshake | The code authenticates one transaction and never becomes a credential. |
| Video | Native H.264 hardware pipeline first (ScreenCaptureKit + VideoToolbox on macOS); RFB is *not* used | Owning the pipeline is what makes frame acks, freshness, cursor separation, and repair strategies possible. `DesktopTransport` remains a trait so RFB/other transports can be slotted in. |
| Wire format | Fixed binary headers for hot paths (input, video, audio, acks); CBOR (`ciborium`) for control/clipboard/diagnostics | Zero-alloc parsing where latency matters, forward-compatible maps everywhere else. |
| Control plane | axum + SQLite (`services/api`: device, pairing, presence, signaling) | One deployable at first, modules split along the documented seams. |

## Layers

```
apps/host ─┐                       ┌─ apps/desktop-client
           │   crates/hostcore     │   crates/clientcore
           │   crates/capture      │   crates/mobile-ffi ── apps/android-client
           ├── crates/video  ── encoder / decoder / packetizer
           ├── crates/input  ── keys, mice, touch, mapping, coordinate transforms
           ├── crates/session ── state machine, negotiation, acks, echo, adaptation
           ├── crates/transport ── Link (direct QUIC | relay QUIC), channels, queues
           ├── crates/crypto ── identity, Noise, channel AEAD, keystore
           ├── crates/pairing ── codes, pairing transaction
           ├── crates/protocol ── versions, channel ids, message types
           └── crates/diagnostics ── metrics, ring buffers, snapshot
services/api    device · pairing · presence · signaling  (HTTP + WebSocket)
services/relay  opaque QUIC stream/datagram forwarding
```

Path selection is asymmetric on purpose: the client chooses (preferring direct within a short grace period) and the host adopts whichever link carries the first handshake message. Both peers dial during punching, so without an explicit agreement step they can end up holding different links — connected, but mute. Every path that is not chosen — including one that finishes establishing after the choice — is closed explicitly, because a `Link` keeps its own connection alive. Either peer can be configured relay-only (`allow_direct: false`). See `crates/transport/src/adopt.rs`.

Nothing above `transport` knows whether a link is direct or relayed. Nothing above `video` knows which codec is in use. Nothing in `pairing` knows about video.

## Session lifecycle

```
Idle → ResolvingDevice → Negotiating → AttemptingDirect ⇄ ConnectingRelay
     → Authenticating → EstablishingStreams → Streaming ⇄ Reconnecting → Closed
```

`session::StateMachine` is pure (input event → output actions) and unit-tested. Drivers in `hostcore`/`clientcore` feed it real I/O.

## Channels

| Channel | Carrier | Queue policy |
|---|---|---|
| control | bidi stream | small, ordered |
| input (mouse/keyboard/touch) | uni stream, host-bound | depth 4, coalesce moves |
| clipboard | bidi stream | small |
| video | datagrams (+ stream for parameter sets/repair) | newest-wins per frame, depth 1 |
| audio | datagrams | depth 2 |
| file | bidi streams per transfer | large, flow-controlled by QUIC |
| diagnostics | uni streams | best-effort |
| cursor | uni stream, client-bound | coalesce |
| handshake | uni stream, both ways | small; never encrypted (it establishes the keys) |

Input never shares a stream with video. When video datagrams are dropped by QUIC's send buffer, input streams still flow because QUIC schedules streams independently and the relay forwards them independently.

## Freshness

Every stage owns a bounded queue: capture (1) → encode (1) → packetize (per-frame) → send (datagram) → reassemble (2 frames) → decode (1) → present. A newer frame supersedes an older un-processed one everywhere. Frame IDs are monotonic per session; acks report `received / decoded / presented` so the host learns real consumption.

## Remote apps

Window sessions are desktop sessions whose capture target is a *surface group* (application + child windows) instead of a display. `capture::Target::{Display, Window, Application}`; the input transform maps client coordinates into host coordinates using the tracked bounds of the focused surface. See `remote-apps.md`.

## Repository

See the workspace `Cargo.toml`. Every crate is buildable and tested on macOS/Linux/Windows; platform-native code is behind `cfg` and clearly reports `Unsupported` where a platform is not yet implemented (see `platform-notes.md`).
