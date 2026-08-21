# Stream

Low-latency remote computing. Install a host on a computer, pair it once with a six-digit code, and use that computer from Android, macOS, Windows, or Linux — optimized for a Galaxy Z Fold in DeX with a real keyboard and mouse.

The bar: controlling a remote machine should feel like another local desktop window, not like watching a screen.

## Layout

```
crates/
  protocol    wire format: channels, messages, versioning
  crypto      device identity, Noise session, per-channel AEAD, PAKE, keystores
  pairing     six-digit codes, pairing transaction, paired-device store
  transport   QUIC links, per-channel queues, relay attach, hole punching
  session     state machine, negotiation, frame acks, echo latency, adaptation
  video       encoder trait, packetizer, keyframe/repair policy
  input       HID keycodes, platform tables, modifier remapping, pressed state
  capture     capture/inject/enumerate traits + macOS backend (SCK, VideoToolbox, CGEvent)
  diagnostics rate/throughput/latency estimators
  svc         typed client for the control plane
  hostcore    host orchestration and session driver
  clientcore  client orchestration and session driver
  mobile-ffi  UniFFI surface for Android
  uniffi-bindgen  Kotlin binding generator, standalone so it links nothing
services/
  api         devices, pairing mailbox, presence, signaling
  relay       opaque QUIC forwarder
apps/
  host            Tauri host app
  desktop-client  Tauri client (WebCodecs decode)
  android-client  Kotlin/Compose + MediaCodec, DeX-aware
docs/           architecture, protocol, security, streaming, platform notes, remote apps
```

## Running it locally

```bash
cargo run -p stream-api -- --data-dir ./data --relay-addr 127.0.0.1:4443
```

```bash
cargo run -p stream-relay -- --service-key-file ./data/service.key --self-signed-dir ./relay-certs
```

Point the API at the relay's development certificate so clients can pin it:

```bash
cargo run -p stream-api -- --data-dir ./data --relay-addr 127.0.0.1:4443 --relay-cert ./relay-certs/cert.der
```

Then the host and a client (both read `STREAM_API`, default `http://127.0.0.1:8080`):

```bash
STREAM_API=http://127.0.0.1:8080 cargo run -p stream-host-app
```

```bash
STREAM_API=http://127.0.0.1:8080 cargo run -p stream-desktop-client
```

Press **Show pairing code** on the host, **Add computer** on the client, type the six digits.

Android:

```bash
./scripts/build-android.sh
```

## Tests

```bash
cargo test --workspace
```

The ones that encode the product's non-negotiables:

* `crates/transport/tests/congestion.rs` — 100 keystrokes arrive in order, none dropped, worst case well under 100 ms, while video floods the link *and* a file transfer runs.
* `crates/transport/tests/link.rs` — per-channel encryption, datagram + stream + per-transfer streams, input latency under video load.
* `crates/session/src/{state,reassembly,adapt,echo,geometry}.rs` — state machine, freshness policy, adaptation ordering, interaction latency, aspect-preserving geometry.
* `crates/crypto/src/{handshake,channel,pake}.rs` — identity pinning, replay windows, wrong-code failure.
* `crates/pairing/src/registry.rs` — single-use codes, expiry, online-guess rate limiting.
* `services/api/tests/api.rs` — a real PAKE pairing driven through the service mailbox, plus signaling authorization.
* `services/relay/tests/relay.rs` — relayed streams and datagrams, forged/expired/duplicate grant rejection.

## Android releases

The Android client is distributed through Library with **managed signing**: no production
signing key lives in this repository. `assembleRelease` deliberately produces an unsigned
APK, and [`.library.json`](.library.json) declares the package name Library signs under.

Every push to `main` runs [`Build Library APK`](.github/workflows/library-apk.yml), which
builds the Rust core for `arm64-v8a`, assembles the unsigned release APK, verifies it
carries no signature, and uploads it as the artifact `library-unsigned-apk`. Library reads
that artifact from the successful run, signs those exact bytes, and publishes the signed
GitHub Release; the catalog refreshes from the release webhook.

To cut a release, bump `versionCode` (and `versionName`) in
[`apps/android-client/app/build.gradle.kts`](apps/android-client/app/build.gradle.kts) —
Library rejects a version that does not increase over the published one — and merge to
`main`. Locally the same build is:

```bash
scripts/build-android.sh assembleRelease
```

## Design in one paragraph

Every logical channel — control, input, keyboard, clipboard, video, audio, file, diagnostics, cursor, acks — is an independent QUIC stream or datagram flow with its own queue policy, so input never waits behind a video frame. Video is freshness-first: bounded queues everywhere, stale frames dropped rather than delivered late. The client acknowledges frames at received/decoded/**presented**, so the host knows what was actually seen, and every frame carries an echo of the last input it reflects, which yields a true input-to-photon *interaction latency* metric separate from ping. Sessions are end-to-end encrypted with Noise between paired device identities; the relay forwards opaque ciphertext and could not decrypt if it wanted to.

Details: [architecture](docs/architecture.md) · [protocol](docs/protocol.md) · [security](docs/security.md) · [streaming](docs/streaming.md) · [platform notes](docs/platform-notes.md) · [remote apps](docs/remote-apps.md) · [service API](docs/service-api.md)

## Status

Working end to end: identity, pairing, presence, signaling, relayed and direct QUIC sessions, macOS capture/encode/input, desktop and Android clients, diagnostics.

Not yet implemented, and reported as such rather than stubbed: Windows and Linux **hosts** (clients work), system-audio capture, file transfer UI (the channel and protocol exist), and automatic session attach after `LaunchApp`.
