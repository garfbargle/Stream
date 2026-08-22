# Stream — session handoff

Continue building **Stream**, a low-latency remote-computing system (Jump/Parsec/RustDesk/RemoteApp-class,
own architecture). Rust workspace + Tauri v2 desktop apps +
Kotlin/Compose Android client. Primary target: Galaxy Z Fold in DeX with physical keyboard/mouse,
controlling macOS/Windows/Linux over the internet — must feel like a local desktop window.

Read first: `docs/architecture.md`, `docs/protocol.md`, `docs/security.md`, `docs/streaming.md`,
`docs/service-api.md`. They are current and describe the design decisions and their rationale.

## What exists and is verified

Everything below builds; `cargo test -p <crate>` passes per-crate.

- **crates/**: `protocol` (channels, wire formats, CBOR control), `crypto` (Ed25519 identity, Noise XX,
  per-channel ChaCha20-Poly1305 + replay windows, SPAKE2 pairing, OS keystores), `pairing` (6-digit
  single-use codes, registry with expiry/rate-limit, PAKE transaction, paired store), `transport`
  (QUIC links, per-channel queues + coalescing, relay attach, correlated hole punching, link adoption),
  `session` (state machine, negotiation, frame tracker, echo/interaction latency, adaptive controller,
  reassembly, geometry), `video` (encoder trait, packetizer, repair policy), `input` (HID tables,
  Android/web keymaps, modifier schemes, pressed-state), `diagnostics`, `capture` (traits +
  **full macOS backend**: ScreenCaptureKit, VideoToolbox H.264, CGEvent, NSPasteboard, cursor),
  `svc` (control-plane client), `hostcore`, `clientcore`, `mobile-ffi` (UniFFI).
- **services/**: `api` (axum + SQLite: device auth, pairing mailbox, presence, signaling, relay info),
  `relay` (QUIC, verifies RelayGrants, forwards streams/datagrams 1:1, never decrypts).
- **apps/**: `host` (Tauri tray app: pairing code, approval, paired devices, permissions, autostart),
  `desktop-client` (Tauri + WebCodecs hardware decode, pointer capture, diagnostics overlay),
  `android-client` (Compose UI, MediaCodec low-latency decode, DeX posture detection, pointer capture,
  Android Keystore-wrapped identity seed).
- **The vertical slice passes end to end**: `cargo test -p stream-hostcore --test vertical_slice`
  → host registers → shows code → client pairs → identities persist → client connects (direct with
  relay fallback) → Noise → negotiate → H.264 frames stream with config-before-frames and a leading
  keyframe → input injected on the host → diagnostics → disconnect → **reconnect without re-pairing**.
  It runs the real API, real relay, real protocol stack; only capture/encode/inject are swapped via
  `stream_hostcore::session::set_platform_factory` (a test platform), so the transport, crypto,
  pairing, session and service layers are all exercised for real.

## Hard-won invariants — do not regress these

1. **Input never behind video.** Verified by `crates/transport/tests/{link,congestion}.rs`
   (worst-case input latency stayed ~185 µs under a 620k-datagram video flood).
2. **Both peers must agree on one link.** Both sides dial while punching; the client marks its chosen
   connection (`stream-punch/1`) and the host adopts the marked one, then the host adopts whichever
   *link* delivers the first handshake message (`crates/transport/src/adopt.rs`). Without this both
   sides end up "connected" on different connections and nothing flows.
3. **No channel switches plaintext→ciphertext mid-stream.** The Noise handshake has its own
   `ChannelId::Handshake` (never encrypted). The encrypt decision is captured at *enqueue*
   (`queue::Outgoing`), and readers on encrypted channels *wait* for keys rather than guessing.
   Both races were real bugs; there are regression tests.
4. **Tests must never touch the macOS Keychain** — use `Host::with_seed` / `Client::with_seed`.
5. Freshness over completeness everywhere; bounded queues at every stage; acks report what the client
   actually presented; interaction latency measured via input-echo on frames.

## Onboarding and the deployment

The app used to open on "No computers yet" and tell you to go install a host,
with no link and no command — a dead end, and a pairing flow that could only
start on the host. There is now a second flow going the other way: the client
issues a high-entropy code, it travels inside a one-line install command, and
the host claims it when it first runs. Both flows meet in the same mailbox and
run the same PAKE, so `crates/pairing/src/transaction.rs` is untouched.

* `apps/hostd` is the host that command installs: headless, file-backed
  identity, no approval prompt, reads its code from a 0600 file the installer
  leaves rather than from argv.
* `scripts/install.sh` is served by the Worker at `/i` (bundled into it, so the
  script and the service it hands codes to always ship together).
* `services/edge` is the same control plane as a Cloudflare Worker, deployed at
  `stream.c0di.com`, which the Android app now points at.

Two implementations of one protocol drift, so the shared formats are pinned by
fixtures generated from the Rust types (`cargo test -p stream-pairing --test
edge_fixtures`), and there is a live test that enrolls a real host through the
real deployment:

```bash
STREAM_LIVE_API=https://stream.c0di.com \
  cargo test -p stream-hostcore --test vertical_slice -- --ignored live
```

That live test is worth keeping green: it caught a bug every in-process test
missed, because nothing in them hangs up as fast as a real host does.

## Where to pick up

- `cargo test --workspace` is green and repeatable (~45 s). Two flakes were found and fixed:
  the transport congestion tests measured each other's CPU floods (now serialised), and the
  vertical slice raced direct punching over the Mac's own `en0` address, where a network-extension
  firewall (LuLu) stalls new UDP flows — the harness now binds loopback (`bind` is a real config
  option), and a relay-only slice test (`allow_direct: false`) keeps the relayed path covered.
  Along the way: non-chosen links were never closed (`transport::adopt`, now fixed + tested), the
  relay could miss its peer-ready notification (fixed), and handshake waits now abort on link loss.
- **Before wiring file transfer**, read docs/streaming.md "Bulk traffic": an unpaced bulk stream
  costs input ~45 ms on loopback (kernel FIFO ahead of input); bulk must be paced (in-flight ≤ rate
  × few ms) or moved to its own connection. Also: the per-channel AEAD sequence check is strict per
  *channel*, so concurrent File streams would need per-stream sequence spaces.
- **NAT traversal: reflexive discovery is in, the relay is still not deployed.**
  `crates/transport/src/stun.rs` sends a STUN Binding Request from the peer
  socket itself — before quinn takes ownership of it, since the answer is only
  meaningful for *that* socket's mapping — and `HostSession::start` /
  `ClientSession::connect` advertise the result as `Candidates.reflexive`. No
  protocol change was needed: the field already existed and both control-plane
  implementations pass candidates through opaquely, so `stream.c0di.com` carries
  it without a redeploy. Peers ask two STUN servers (`stun.cloudflare.com`,
  `stun.l.google.com`; `--stun` / `STREAM_STUN` override, `--no-stun` disables).
  Agreement means the NAT reuses one mapping and the address is punchable;
  disagreement means it allocates per destination and *nothing* is advertised,
  because a known-unreachable candidate is worse than none.
    - Proof it works off loopback: `cargo test -p stream-transport --test
      reflexive -- --ignored` punches between two peers that are told nothing
      but each other's public address, and the live slice test below carries a
      host's public address through the real deployment and punches at it.
    - Still missing: the relay, for address-dependent NATs and for carrier-grade
      NAT. `services/relay` is written and tested but runs nowhere.

- **Cloudflare cannot host the relay — checked, not assumed.** Containers take
  no inbound UDP: "Because all Container requests are passed through a Worker,
  end-users cannot make non-HTTP TCP or UDP requests to a Container instance"
  (developers.cloudflare.com/containers/platform-details/architecture/). The
  `network.assign_ipv4` field on the container config belongs to the underlying
  Cloudchamber API, whose deployment endpoints answer `401 Unauthorized:
  Account is not authorized` on this account — so the raw public-IP VM path is
  shut too. Workers cannot listen on UDP at all. The one remaining Cloudflare
  option is Realtime TURN (`turn.cloudflare.com`), which is a real UDP relay,
  but the wrangler OAuth token has no `calls` scope (see `wrangler whoami`), so
  it needs a dashboard-created API token — and adopting it means an
  `AsyncUdpSocket` in `crates/transport` that wraps every datagram in TURN
  ChannelData framing, plus replacing `RelayGrant` with TURN credentials minted
  by the Worker. **A small VPS running `services/relay` unchanged is less work
  and fewer moving parts.** Recommend that unless TURN is wanted for its
  anycast footprint.
- Not yet implemented (deliberately, and marked as such — no fakes): the Windows
  capture/inject backend (`crates/capture/src/platform/mod.rs` returns
  `Unsupported`), host audio capture
  (`crates/hostcore/src/audio.rs`, hosts advertise `audio: false`), file transfer wiring (protocol +
  channel exist), remote-app window sessions beyond capture targets (`docs/remote-apps.md`).
- Android: `scripts/build-android.sh` (needs `cargo-ndk`, installed) builds the .so + regenerates
  UniFFI bindings + assembles the APK; it has not been run on a device yet.

## How to run locally

```bash
cargo run -p stream-api      -- --bind 127.0.0.1:8080          # control plane
cargo run -p stream-relay    -- --bind 127.0.0.1:4443 --self-signed-dir ./data
STREAM_API=http://127.0.0.1:8080 cargo run -p stream-host-app          # host
STREAM_API=http://127.0.0.1:8080 cargo run -p stream-desktop-client    # client
```

Keep every stage runnable, write tests for non-trivial protocol/state logic, document platform
requirements and security decisions, and never silently replace a hard requirement with a placeholder.
