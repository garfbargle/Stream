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

## Host: Linux — implemented

| Capability | Implementation |
|---|---|
| Display / window capture | `xdg-desktop-portal` ScreenCast → PipeWire (`crates/capture/src/platform/linux/{portal,pw}.rs`) |
| Encode | VA-API H.264, hardware-required (`linux/encoder.rs`) |
| Input | `xdg-desktop-portal` RemoteDesktop, with XTest and `uinput` fallbacks (`linux/{input,x11,uinput}.rs`) |
| Enumeration | RandR + `_NET_CLIENT_LIST` on X11; `.desktop` files + `/proc` for applications |
| Cursor | PipeWire buffer metadata (`CursorMode::Metadata`) |
| Clipboard | Portal `Clipboard` on the same session |
| Autostart | `.desktop` entry in `~/.config/autostart` (Tauri autostart plugin) |

**One session for everything.** `RemoteDesktop.CreateSession`, then `ScreenCast.SelectSources` *and* `RemoteDesktop.SelectDevices` against that same handle, then a single `RemoteDesktop.Start`. That yields capture, input and clipboard from one consent dialog. This differs from the earlier plan of `uinput` under Wayland, and it is strictly better: no root, no udev rule, and the compositor keeps its own picker as the permission model.

**Permissions.** The portal dialog is the permission. With `PersistMode::ExplicitlyRevoked` the portal returns a restore token, which the host saves under its data directory (`portal-restore-token`); every later start is silent. That is what lets a Linux host survive a reboot with nobody at its keyboard — the equivalent of granting Screen Recording once on macOS. `Capturer::permission_granted()` reports whether that token exists, so the host UI can distinguish "will start silently" from "will prompt". A token the portal rejects is deleted and the next start prompts cleanly rather than failing the same way forever.

**Deliberate choices.**
* `CursorMode::Metadata`: the pointer is *not* composited into the video. It arrives as PipeWire buffer metadata and is drawn by the client, so pointer feedback costs no video latency — the same decision as `showsCursor(false)` on macOS. The consequence is that cursor events only exist while capture is running; there is no way to observe the Wayland pointer otherwise.
* The SPS and PPS are written by hand (`crates/video/src/h264.rs`). VA-API drivers emit slices only unless the caller supplies packed headers, so the parameter sets are ours — which also means everything in `VAEncSequenceParameterBufferH264` must agree with them exactly (`pic_order_cnt_type`, `log2_max_frame_num_minus4`, macroblock cropping). `seq_param()` and `Sps::new` are meant to be read side by side.
* The SPS declares BT.709 full range, and `stream_video::convert` converts to match. Leaving the colour space unspecified gets interpreted as limited range by enough decoders that the desktop comes out visibly washed out.
* The VUI carries `max_num_reorder_frames = 0` and `max_dec_frame_buffering = 1`, so decoders that honour it stop holding frames back for a reorder that never comes.
* The encoder owns a thread. `cros_libva`'s handles are `Rc`-based and not `Send`, but `Encoder` is; the thread keeps the same one-frame-in-flight behaviour and makes it explicit.
* The portal session is never torn down between client connections. Closing it would buy nothing — the restore token already makes a restart silent — and some compositors show a "screen is being shared" notification on every `Start`.

**Known limits.**
* **Frames are copied, not zero-copy.** We negotiate shared-memory PipeWire buffers (`MemFd`/`MemPtr`) rather than DMA-BUF. PipeWire reclaims a buffer as soon as it is queued back and `pipewire-rs` requeues on `Drop`, so a DMA-BUF handed across the capture/encode split would be overwritten while the encoder reads it. Doing it properly means deferring the requeue to the PipeWire thread until the encoder is finished with the frame. Until then there is one full-frame copy that macOS does not have.
* **Colour conversion is on the CPU.** `cros-libva` 0.0.13 exposes no video-processing entrypoint (`VAProcPipelineParameterBuffer` is not even in its bindings), so BGRA → NV12 runs in `stream_video::convert`, parallelised across row bands. It is counted honestly in `encode_us` rather than hidden.
* **Wayland cannot enumerate windows**, and no client may raise another client's window. `Surfaces::windows()` returns an empty list there and `focus_window` reports `Unsupported`; both work under X11. The portal's own picker is the sanctioned selection UI.
* Text injection uses the portal's keysym call (`0x01000000 + codepoint` for anything past Latin-1). Under XTest it borrows a spare keycode, as `xdotool type` does. Under `uinput` it is unsupported and says so — a virtual keyboard can only press keys, and the layout that turns those into characters lives in the compositor.
* Touch is injected as touch where the portal grants a touchscreen, and falls back to the pointer otherwise.
* No system-audio capture, same as macOS: the host advertises `audio: false`.
* **The runtime path is not yet verified on hardware.** Everything here compiles for Linux and its logic is unit-tested, but the portal, PipeWire and VA-API paths need a real desktop session and a GPU. See "Building and checking the Linux host" below.

**What the host needs at runtime.** A running `xdg-desktop-portal` with a ScreenCast backend (`xdg-desktop-portal-gnome`, `-kde`, or `-wlr`), PipeWire, and a VA-API driver for the GPU (`intel-media-va-driver`, `mesa-va-drivers`, or `nvidia-vaapi-driver`) with access to `/dev/dri/renderD128`. `vainfo` should list `VAProfileH264High` with `VAEntrypointEncSlice`; if it does not, the encoder reports that plainly instead of falling back to software.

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

### Building and checking the Linux host

Native build needs the development packages behind the backend:

```bash
sudo apt install pkg-config clang libpipewire-0.3-dev libspa-0.2-dev \
  libva-dev libdrm-dev libdbus-1-dev libxkbcommon-dev
```

From a non-Linux machine, `scripts/linux/Dockerfile` is a toolchain image that compiles and unit-tests the Linux code without a Linux desktop:

```bash
docker build -t stream-linux-build -f scripts/linux/Dockerfile scripts/linux
docker run --rm -v "$PWD":/src -v stream-linux-target:/target \
  -e CARGO_TARGET_DIR=/target -w /src stream-linux-build \
  cargo test -p stream-capture -p stream-video
```

That checks compilation and the platform-independent logic. It cannot exercise the portal, PipeWire or VA-API, which need a session bus, a compositor and a GPU.

Android needs `ANDROID_HOME`, an NDK, `cargo install cargo-ndk`, and the targets:

```bash
rustup target add aarch64-linux-android x86_64-linux-android
```
