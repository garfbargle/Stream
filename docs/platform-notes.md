# Platform notes

What each platform provides today, what it needs from the user, and what is honestly not implemented yet. Nothing here is faked: unimplemented backends return `CaptureError::Unsupported` and the host UI says so rather than pretending to work.

## Host: macOS — implemented

| Capability | Implementation |
|---|---|
| Display / window / app capture | ScreenCaptureKit (`SCStream`, `SCContentFilter`) |
| Encode | VideoToolbox H.264, hardware-required (`EnableHardwareAcceleratedVideoEncoder`) |
| Input | CGEvent (`kCGHIDEventTap`) |
| Enumeration | SCK shareable content + NSWorkspace |
| Cursor | `NSCursor` + `CGCursorIsVisible`, polled |
| Clipboard | NSPasteboard with `changeCount` polling |
| Autostart | Launch Agent (Tauri autostart plugin) |

**Permissions.** Screen Recording (System Settings → Privacy & Security) and Accessibility (for input injection) — the host window shows a banner with a Grant button until both are granted. macOS requires an app restart after Screen Recording is first granted.

**Deliberate choices.**
* `showsCursor(false)`: the pointer is *not* burned into the video. It travels on the Cursor channel and is drawn by the client, so pointer feedback costs no video latency.
* Frames are `CVPixelBuffer`s retained and handed to VideoToolbox directly — no pixel copy between capture and encode.
* Encode is synchronous per frame (`EncodeFrame` + `CompleteFrames`), which keeps exactly one frame in flight and puts encode time where it can be measured (`host encode ms`) instead of hiding it in a queue.

**Known limits.**
* No system-audio capture yet, so the host advertises `audio: false` and clients never wait for a stream that cannot arrive (`crates/hostcore/src/audio.rs`).
* `focus_window` activates the owning *application*, not an individual window; per-window raise needs the AX API and its own permission prompt.
* Touch events are injected as pointer events — macOS exposes no public touch injection.
* Intra-refresh and long-term references aren't exposed portably by VideoToolbox, so `RepairPolicy` degrades to rate-limited keyframes there (the wire format already carries the flags).

## Host: Windows — not implemented

Planned: Windows Graphics Capture (`GraphicsCaptureItem`, per-HWND and per-display), Media Foundation H.264 hardware encode, `SendInput` for injection, `EnumWindows`/UIA for surfaces, `Run` registry key for autostart. `stream_capture::host_platform()` returns `Unsupported("windows host backend not yet implemented")` and the host UI shows that plainly.

## Host: Linux — not implemented

Planned: PipeWire + `xdg-desktop-portal` ScreenCast (the only sanctioned Wayland path; the portal's window picker is the permission model), VA-API encode, `uinput` for injection under Wayland with XTest as the X11 fallback, `wlr-foreign-toplevel`/`_NET_CLIENT_LIST` for enumeration, and a `.desktop` autostart entry. Returns `Unsupported` today.

## Client: desktop (macOS / Windows / Linux) — implemented

Tauri v2 shell; decode is WebCodecs `VideoDecoder` with `hardwareAcceleration: "prefer-hardware"` and `optimizeForLatency: true`, which maps to VideoToolbox / Media Foundation / VA-API respectively. Input comes from DOM events translated to HID usages via `KeyboardEvent.code` (`ui/keymap.js` mirrors `crates/input/src/web.rs`). Pointer capture uses the Pointer Lock API.

## Client: Android — implemented

* Core: Rust via UniFFI (`crates/mobile-ffi`), built with `scripts/build-android.sh`.
* Decode: `MediaCodec` onto a `SurfaceView`, `KEY_LOW_LATENCY` on API 30+, at most 2 frames pending with newest-wins.
* Identity: seed wrapped by a non-exportable Android Keystore AES-GCM key.
* Keyboard: `KeyEvent.getScanCode()` (evdev) preferred over `keyCode` so layout doesn't distort physical keys; falls back to `keyCode`, then to committed text for IME.
* Mouse: `SOURCE_MOUSE` generic motion plus `requestPointerCapture()` with `AXIS_RELATIVE_X/Y` for captured relative motion; back/forward buttons included.
* Touch: direct-touch and trackpad modes, chosen by posture and switchable in the toolbar.

**Minimum SDK 29**, because pointer capture, `MediaCodec` low-latency mode, and the DeX behaviours all require it.

### Samsung DeX

* `resizeableActivity="true"` and a wide `configChanges` set, so window resizes never restart the session.
* `SessionActivity` uses `singleInstancePerTask` + `documentLaunchMode="intoExisting"`, so each remote session is its own task and DeX gives it its own window.
* `PostureDetector` treats `UI_MODE_TYPE_DESK`, the `android.hardware.type.pc` feature, or Samsung's `semDesktopModeEnabled` config field as desktop mode; in desktop mode the immersive/system-bar hiding is skipped and the app behaves like a normal desktop window.
* The Samsung `keepalive.density` and `multidisplay.keep_process_alive` manifest hints keep density and the process stable when docking/undocking.
* Client shortcuts are `Ctrl+Alt+<key>` (quit, diagnostics, pointer release, toolbar) — chosen because remote applications rarely bind that combination, so we steal as little as possible from the remote OS.

## Networking notes (all hosts and clients)

* **Bind address & candidates.** The peer-link UDP socket binds to `HostConfig::bind` / `ClientConfig::bind` (default `0.0.0.0:0`). Direct candidates are derived from the bound address: a wildcard bind advertises every non-loopback, non-link-local interface; a specific bind advertises exactly that address. `allow_direct: false` turns a peer into relay-only — it advertises no candidates and never punches — for networks where exposing interface addresses is unwanted or punching is known to be futile.
* **macOS content-filter extensions hold new UDP flows.** On a Mac running a network-extension firewall (observed with LuLu), a *new* UDP flow through the machine's own interface address can be stalled for 1–3 s and occasionally black-holed: `sendmsg` succeeds, nothing is delivered in either direction, then everything arrives in a burst — or never. Loopback flows are unaffected. Stream copes (candidates are dialled repeatedly, the relay is raced in parallel, handshake waits abort as soon as the link dies), but it shows up as "direct lost the race" or a one-off connect failure. The in-process integration harness binds `127.0.0.1` for exactly this reason; nothing in production code special-cases it.
* **Losing paths are closed.** Both peers may end up with a direct *and* a relayed connection; whatever the client does not choose — including a path that finishes establishing after the choice — is closed explicitly (`transport::adopt`). A `Link` keeps its QUIC connection alive on its own (its tasks own the connection and keep-alives defeat the idle timeout), so a merely-dropped loser would otherwise linger for the whole session.

## Building

```bash
cargo build --workspace                 # core, services, desktop apps
./scripts/build-android.sh              # Rust core → .so, UniFFI bindings, APK
```

Android needs `ANDROID_HOME`, an NDK, `cargo install cargo-ndk`, and the targets:

```bash
rustup target add aarch64-linux-android x86_64-linux-android
```
