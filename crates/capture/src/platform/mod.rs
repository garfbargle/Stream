#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "macos")]
pub fn host_platform() -> crate::Result<crate::HostPlatform> {
    macos::host_platform()
}

#[cfg(target_os = "windows")]
pub fn host_platform() -> crate::Result<crate::HostPlatform> {
    // Windows Graphics Capture + Media Foundation + SendInput backend is not
    // yet implemented. Documented in docs/platform-notes.md.
    Err(crate::CaptureError::Unsupported("windows host backend not yet implemented"))
}

#[cfg(target_os = "linux")]
pub fn host_platform() -> crate::Result<crate::HostPlatform> {
    // PipeWire/xdg-desktop-portal + VA-API + uinput backend is not yet
    // implemented. Documented in docs/platform-notes.md.
    Err(crate::CaptureError::Unsupported("linux host backend not yet implemented"))
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub fn host_platform() -> crate::Result<crate::HostPlatform> {
    Err(crate::CaptureError::Unsupported("no host backend for this platform"))
}
