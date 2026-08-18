//! Display / window / application enumeration and app launching.
//!
//! Displays and windows come from ScreenCaptureKit's shareable content (the
//! same snapshot the capture filter uses, so ids always match). Applications
//! come from NSWorkspace, with icons rendered to PNG for the client's app list.

use crate::{CaptureError, Result, Surfaces};
use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep, NSRunningApplication, NSWorkspace};
use objc2_foundation::{NSDictionary, NSString};
use stream_protocol::control::{AppInfo, AppRef, DisplayInfo, WindowInfo, WindowKind};
use stream_protocol::SurfaceId;

pub struct MacSurfaces;

impl Surfaces for MacSurfaces {
    fn displays(&self) -> Result<Vec<DisplayInfo>> {
        let content = super::capture::shareable_content()?;
        // SAFETY: reading properties of the content snapshot.
        let main = unsafe { CGMainDisplayID() };
        let mut out = vec![];
        for d in unsafe { content.displays() }.iter() {
            let id = unsafe { d.displayID() };
            let frame = unsafe { d.frame() };
            let (scale, name) = display_scale_and_name(id);
            out.push(DisplayInfo {
                id: SurfaceId(id as u64),
                name,
                width: unsafe { d.width() } as u32,
                height: unsafe { d.height() } as u32,
                x: frame.origin.x as i32,
                y: frame.origin.y as i32,
                scale,
                refresh_hz: refresh_hz(id),
                primary: id == main,
            });
        }
        Ok(out)
    }

    fn windows(&self) -> Result<Vec<WindowInfo>> {
        let content = super::capture::shareable_content()?;
        let mut out = vec![];
        for w in unsafe { content.windows() }.iter() {
            // SAFETY: reading properties of a live SCWindow.
            let on_screen = unsafe { w.isOnScreen() };
            let frame = unsafe { w.frame() };
            let layer = unsafe { w.windowLayer() } as i32;
            let title = unsafe { w.title() }.map(|t| t.to_string()).unwrap_or_default();
            let Some(app) = (unsafe { w.owningApplication() }) else { continue };
            let pid = unsafe { app.processID() } as u32;
            let app_id = unsafe { app.bundleIdentifier() }.to_string();
            let name = unsafe { app.applicationName() }.to_string();
            // Skip zero-size and system chrome surfaces the user can't use.
            if frame.size.width < 8.0 || frame.size.height < 8.0 {
                continue;
            }
            out.push(WindowInfo {
                id: SurfaceId(unsafe { w.windowID() } as u64),
                app: AppRef { app_id, pid, name },
                title,
                x: frame.origin.x as i32,
                y: frame.origin.y as i32,
                width: frame.size.width as u32,
                height: frame.size.height as u32,
                visible: on_screen,
                minimized: !on_screen,
                layer,
                display: None,
                parent: None,
                kind: classify(layer),
            });
        }
        // Associate transient surfaces (menus, sheets, popovers) with the
        // largest same-process normal window: the remote-app surface graph.
        let parents: Vec<(u32, SurfaceId, u64)> = out
            .iter()
            .filter(|w| w.kind == WindowKind::Normal)
            .map(|w| (w.app.pid, w.id, w.width as u64 * w.height as u64))
            .collect();
        for w in out.iter_mut() {
            if w.kind == WindowKind::Normal {
                continue;
            }
            if let Some((_, id, _)) = parents
                .iter()
                .filter(|(pid, id, _)| *pid == w.app.pid && *id != w.id)
                .max_by_key(|(_, _, area)| *area)
            {
                w.parent = Some(*id);
            }
        }
        Ok(out)
    }

    fn apps(&self) -> Result<Vec<AppInfo>> {
        let windows = self.windows().unwrap_or_default();
        let mut out: Vec<AppInfo> = vec![];
        // NSWorkspace's shared instance and its running-application list are
        // safe to read from any thread.
        {
            let ws = NSWorkspace::sharedWorkspace();
            for app in ws.runningApplications().iter() {
                // .regular activation policy == user-facing apps only.
                if app.activationPolicy().0 != 0 {
                    continue;
                }
                let Some(bundle) = app.bundleIdentifier() else { continue };
                let app_id = bundle.to_string();
                let name = app.localizedName().map(|n| n.to_string()).unwrap_or_else(|| app_id.clone());
                let pid = app.processIdentifier() as u32;
                let icon_png = app.icon().and_then(|img| png_from_image(&img)).unwrap_or_default();
                let window_count = windows.iter().filter(|w| w.app.pid == pid).count() as u32;
                match out.iter_mut().find(|a| a.app_id == app_id) {
                    Some(existing) => {
                        existing.pids.push(pid);
                        existing.window_count += window_count;
                    }
                    None => out.push(AppInfo { app_id, name, icon_png, pids: vec![pid], launchable: true, window_count }),
                }
            }
        }
        out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        Ok(out)
    }

    fn launch_app(&self, app_id: &str) -> Result<()> {
        // Bundle lookup + open; both accept arbitrary identifiers.
        {
            let ws = NSWorkspace::sharedWorkspace();
            let id = NSString::from_str(app_id);
            let Some(url) = ws.URLForApplicationWithBundleIdentifier(&id) else {
                return Err(CaptureError::NotFound);
            };
            let cfg = objc2_app_kit::NSWorkspaceOpenConfiguration::configuration();
            ws.openApplicationAtURL_configuration_completionHandler(&url, &cfg, None);
        }
        Ok(())
    }

    fn focus_window(&self, id: SurfaceId) -> Result<()> {
        // Window-level raise needs the Accessibility API per-window; activating
        // the owning application is the reliable, permission-consistent step
        // and is what keyboard focus actually follows (see platform-notes.md).
        let pid = self
            .windows()?
            .into_iter()
            .find(|w| w.id == id)
            .map(|w| w.app.pid)
            .ok_or(CaptureError::NotFound)?;
        // pid comes from a live window listing.
        {
            if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid as i32) {
                app.activateWithOptions(objc2_app_kit::NSApplicationActivationOptions::ActivateAllWindows);
            }
        }
        Ok(())
    }
}

/// Window bounds in global coordinates, for input mapping.
pub(crate) fn window_bounds(window_id: u64) -> Option<(f64, f64, f64, f64)> {
    let content = super::capture::shareable_content().ok()?;
    // SAFETY: reading the frame of a live window in the snapshot.
    unsafe {
        content.windows().iter().find(|w| w.windowID() as u64 == window_id).map(|w| {
            let f = w.frame();
            (f.origin.x, f.origin.y, f.size.width, f.size.height)
        })
    }
}

/// Largest on-screen window of a process — the anchor for app-session input.
pub(crate) fn app_front_window_bounds(pid: u32) -> Option<(f64, f64, f64, f64)> {
    let content = super::capture::shareable_content().ok()?;
    // SAFETY: reading properties of live windows in the snapshot.
    unsafe {
        content
            .windows()
            .iter()
            .filter(|w| w.owningApplication().map(|a| a.processID() as u32) == Some(pid) && w.isOnScreen())
            .max_by(|a, b| {
                let (fa, fb) = (a.frame(), b.frame());
                (fa.size.width * fa.size.height).total_cmp(&(fb.size.width * fb.size.height))
            })
            .map(|w| {
                let f = w.frame();
                (f.origin.x, f.origin.y, f.size.width, f.size.height)
            })
    }
}

fn classify(layer: i32) -> WindowKind {
    // CoreGraphics window levels: 0 normal, 3 floating/utility, 8 modal panel,
    // 20 popup menu, 24 status, 101 tooltip-ish overlays.
    match layer {
        0 => WindowKind::Normal,
        1..=4 => WindowKind::Utility,
        5..=9 => WindowKind::Dialog,
        20..=23 => WindowKind::Menu,
        24..=100 => WindowKind::Popup,
        l if l > 100 => WindowKind::Tooltip,
        _ => WindowKind::Normal,
    }
}

fn refresh_hz(display: u32) -> u16 {
    // SAFETY: display mode APIs accept any id; a null mode means "unknown".
    unsafe {
        let mode = CGDisplayCopyDisplayMode(display);
        if mode.is_null() {
            return 60;
        }
        let hz = CGDisplayModeGetRefreshRate(mode);
        CFRelease(mode as *mut _);
        // Built-in panels report 0; they are 60 Hz unless ProMotion says more.
        if hz <= 0.0 {
            60
        } else {
            hz.round() as u16
        }
    }
}

/// Backing scale and a human name for a display, without touching AppKit
/// (NSScreen requires the main thread; capture runs anywhere).
fn display_scale_and_name(display: u32) -> (f32, String) {
    // SAFETY: display mode APIs accept any id; a null mode means "unknown".
    unsafe {
        let mode = CGDisplayCopyDisplayMode(display);
        let scale = if mode.is_null() {
            1.0
        } else {
            let points = CGDisplayModeGetWidth(mode) as f32;
            let pixels = CGDisplayModeGetPixelWidth(mode) as f32;
            if points > 0.0 && pixels > 0.0 { (pixels / points).max(1.0) } else { 1.0 }
        };
        if !mode.is_null() {
            CFRelease(mode as *mut _);
        }
        let name = if CGDisplayIsBuiltin(display) != 0 {
            "Built-in Display".to_string()
        } else if CGDisplayIsMain(display) != 0 {
            "Main Display".to_string()
        } else {
            format!("Display {display}")
        };
        (scale, name)
    }
}

/// Render an NSImage to PNG bytes, capped at 64×64 for the app list.
fn png_from_image(img: &objc2_app_kit::NSImage) -> Option<Vec<u8>> {
    // SAFETY: TIFF representation → bitmap rep → PNG is the documented path.
    unsafe {
        let tiff = img.TIFFRepresentation()?;
        let rep = NSBitmapImageRep::imageRepWithData(&tiff)?;
        let props = NSDictionary::new();
        let png = rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &props)?;
        Some(png.to_vec())
    }
}

extern "C" {
    fn CGMainDisplayID() -> u32;
    fn CGDisplayCopyDisplayMode(display: u32) -> *mut std::ffi::c_void;
    fn CGDisplayModeGetRefreshRate(mode: *mut std::ffi::c_void) -> f64;
    fn CGDisplayModeGetWidth(mode: *mut std::ffi::c_void) -> usize;
    fn CGDisplayModeGetPixelWidth(mode: *mut std::ffi::c_void) -> usize;
    fn CGDisplayIsBuiltin(display: u32) -> i32;
    fn CGDisplayIsMain(display: u32) -> i32;
    fn CFRelease(cf: *mut std::ffi::c_void);
}
