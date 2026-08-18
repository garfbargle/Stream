# Remote applications

The long-term abstraction: *your computers are a pool of applications*. Whole-desktop access stays a first-class mode, but application forwarding is an architectural capability, not a veneer over it.

## Model

A desktop session and an app session differ only in their capture target and coordinate transform. Everything else — identity, pairing, transport, channels, acks, adaptation, diagnostics — is untouched.

```
Session
├── Identity / encryption / transport      (identical)
├── Input / clipboard / diagnostics        (identical)
└── Desktop transport
    └── target: Display | Window | Application
```

`capture::Target` carries the distinction; `ControlMessage::StartDesktop{ mode, target }` selects it; `DesktopStarted` reports the surface's host size so input maps correctly.

## Surface groups

Real applications are not one rectangle. A single logical app session covers a *graph* of surfaces:

* main window
* dialogs and sheets (modal, owned)
* popup menus, context menus
* tooltips and popovers
* secondary/utility windows

`WindowInfo` carries `kind` (`Normal`, `Dialog`, `Sheet`, `Popup`, `Menu`, `Tooltip`, `Utility`), `layer`, and `parent`. On macOS the host classifies by CoreGraphics window level and associates transient surfaces with the largest same-process normal window (`surfaces.rs`). ScreenCaptureKit's `initWithDisplay:includingApplications:exceptingWindows:` filter captures *all* of an application's surfaces together, so a menu opening over the main window appears in the stream without a new session.

The host pushes `WindowChanged` / `WindowClosed` as the graph evolves, so the client can follow surfaces appearing and disappearing rather than assuming a fixed rectangle.

## Input transform

For a window or application session the host maps normalized coordinates through the *currently tracked* bounds of the target surface:

1. look up the live window frame (SCK snapshot; refreshed per event)
2. scale normalized `0..=65535` into that frame
3. offset by the frame's origin in the host's virtual desktop
4. post the event globally

Because bounds are resolved per event, moving or resizing the remote window mid-session doesn't misplace clicks. `norm_to_window_desktop_px` in `stream-session` encodes the arithmetic and is unit-tested.

Keyboard focus follows the session: `ControlMessage::FocusSurface` activates the owning application before keys are injected.

## Launching

`ListApps` returns launchable applications with icons (`AppInfo { app_id, name, icon_png, pids, launchable, window_count }`), whether or not they are running. `LaunchApp { app_id }` starts one. The intended flow:

```
Client picks "VS Code" → Host launches it → Host observes the new window →
Host starts a window session on it → the app appears in its own client window
```

Today the host implements enumeration, launching, and window/application capture. The automatic "observe the window that just appeared and attach a session to it" step is the remaining piece; the client currently selects the resulting window from the refreshed list.

## Client presentation

The client UI is organised as **Computers / Apps / Recent** precisely so the app list can become the primary surface. On Android, each session already runs in its own task (`singleInstancePerTask` + `documentLaunchMode`), which means DeX gives every remote application its own window — the end state the product is aimed at:

```
VS Code      — Linux Workstation
Safari       — Mac Studio
Photoshop    — Windows PC
Terminal     — Linux Workstation
```

The desktop client's Apps tab is present but disabled until window sessions are wired through its UI; the protocol, host, and Android side already support them.
