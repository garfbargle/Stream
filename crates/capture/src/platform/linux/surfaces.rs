//! Display, window and application enumeration.
//!
//! How much of this can be answered honestly depends on the session:
//!
//! * **Displays** come from RandR on X11. On Wayland there is no protocol for
//!   an ordinary client to enumerate outputs, so we report what the portal
//!   actually shared — which is the only thing this host can capture anyway.
//! * **Windows** come from `_NET_CLIENT_LIST` on X11. Wayland deliberately has
//!   no equivalent: a client cannot see other clients' windows, and the
//!   portal's picker is the sanctioned selection UI. We return an empty list
//!   there rather than inventing one, and the client shows the shared surface.
//! * **Applications** come from `.desktop` files, which is the same data the
//!   desktop's own launcher uses, cross-referenced with `/proc` for what is
//!   running. This works identically under X11 and Wayland.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use stream_protocol::control::{AppInfo, AppRef, DisplayInfo, WindowInfo, WindowKind};
use stream_protocol::SurfaceId;

use super::portal::portal;
use super::x11;
use crate::{CaptureError, Result, Surfaces};

pub struct LinuxSurfaces;

impl Surfaces for LinuxSurfaces {
    fn displays(&self) -> Result<Vec<DisplayInfo>> {
        if let Ok(x) = x11::XTest::open() {
            if let Ok(geoms) = x.displays() {
                if !geoms.is_empty() {
                    return Ok(geoms
                        .into_iter()
                        .map(|d| DisplayInfo {
                            id: d.id,
                            name: d.name,
                            width: d.width,
                            height: d.height,
                            x: d.x,
                            y: d.y,
                            // X11 reports pixels; the logical/physical ratio
                            // lives in toolkit settings, not in the protocol.
                            scale: 1.0,
                            refresh_hz: d.refresh_hz,
                            primary: d.primary,
                        })
                        .collect());
                }
            }
        }

        // Wayland: report the streams the portal granted. Reporting nothing
        // would leave the client with no surface to pick even though capture
        // works fine.
        let info = portal().ensure()?;
        Ok(info
            .streams
            .iter()
            .enumerate()
            .map(|(i, s)| DisplayInfo {
                id: SurfaceId(s.node_id as u64),
                name: if s.is_monitor { format!("Shared display {}", i + 1) } else { format!("Shared window {}", i + 1) },
                width: s.width,
                height: s.height,
                x: s.x,
                y: s.y,
                scale: 1.0,
                // The portal does not report a refresh rate; 60 is the honest
                // default and the session renegotiates from measured pacing.
                refresh_hz: 60,
                primary: i == 0,
            })
            .collect())
    }

    fn windows(&self) -> Result<Vec<WindowInfo>> {
        let Ok(x) = x11::XTest::open() else {
            // Wayland has no window enumeration for third-party clients.
            return Ok(vec![]);
        };
        let procs = process_names();
        Ok(x
            .windows()?
            .into_iter()
            .map(|w| {
                let name = procs.get(&w.pid).cloned().unwrap_or_default();
                WindowInfo {
                    id: w.id,
                    app: AppRef { app_id: name.clone(), pid: w.pid, name },
                    title: w.title,
                    x: w.x,
                    y: w.y,
                    width: w.width,
                    height: w.height,
                    visible: true,
                    minimized: false,
                    layer: 0,
                    display: None,
                    parent: None,
                    kind: WindowKind::Normal,
                }
            })
            .collect())
    }

    fn apps(&self) -> Result<Vec<AppInfo>> {
        let running = process_names();
        let mut by_id: HashMap<String, AppInfo> = HashMap::new();
        let windows = self.windows().unwrap_or_default();

        for entry in desktop_entries() {
            let pids: Vec<u32> = running
                .iter()
                .filter(|(_, name)| entry.matches_process(name))
                .map(|(pid, _)| *pid)
                .collect();
            let window_count = windows.iter().filter(|w| pids.contains(&w.app.pid)).count() as u32;
            by_id.insert(
                entry.id.clone(),
                AppInfo {
                    app_id: entry.id,
                    name: entry.name,
                    icon_png: vec![],
                    pids,
                    launchable: true,
                    window_count,
                },
            );
        }
        let mut out: Vec<AppInfo> = by_id.into_values().collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    fn launch_app(&self, app_id: &str) -> Result<()> {
        let entry = desktop_entries()
            .into_iter()
            .find(|e| e.id == app_id)
            .ok_or(CaptureError::NotFound)?;
        let mut parts = entry.exec_argv();
        if parts.is_empty() {
            return Err(CaptureError::Platform(format!("{app_id} has no runnable Exec line")));
        }
        let program = parts.remove(0);
        std::process::Command::new(program)
            .args(parts)
            .spawn()
            .map(|_| ())
            .map_err(|e| CaptureError::Platform(format!("launching {app_id}: {e}")))
    }

    fn focus_window(&self, id: SurfaceId) -> Result<()> {
        match x11::XTest::open() {
            Ok(x) => x.focus_window(id),
            // Raising another client's window is not something Wayland lets an
            // application do; the compositor owns focus.
            Err(_) => Err(CaptureError::Unsupported("focusing a window needs X11")),
        }
    }
}

/// Running processes, by pid and executable name.
fn process_names() -> HashMap<u32, String> {
    let mut out = HashMap::new();
    let Ok(dir) = std::fs::read_dir("/proc") else { return out };
    for entry in dir.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else { continue };
        if let Ok(comm) = std::fs::read_to_string(entry.path().join("comm")) {
            out.insert(pid, comm.trim().to_string());
        }
    }
    out
}

struct DesktopEntry {
    /// The desktop-file id, e.g. `org.gnome.Nautilus` — the stable identifier
    /// the protocol's `app_id` wants.
    id: String,
    name: String,
    exec: String,
}

impl DesktopEntry {
    /// The `Exec` line, split into argv with the field codes (`%f`, `%U`, …)
    /// removed. They expand to files and URLs we are not passing.
    fn exec_argv(&self) -> Vec<String> {
        self.exec
            .split_whitespace()
            .filter(|t| !(t.starts_with('%') && t.len() == 2))
            .map(|t| t.trim_matches('"').to_string())
            .collect()
    }

    /// Whether a running process name plausibly belongs to this entry. Process
    /// names are truncated to 15 characters in `/proc/<pid>/comm`, so this
    /// compares against the truncated executable name.
    fn matches_process(&self, comm: &str) -> bool {
        let Some(program) = self.exec_argv().into_iter().next() else { return false };
        let base = Path::new(&program).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or(program);
        !comm.is_empty() && (base == comm || base.chars().take(15).collect::<String>() == comm)
    }
}

/// Every `.desktop` file the desktop itself would show in a launcher.
fn desktop_entries() -> Vec<DesktopEntry> {
    let mut out = vec![];
    let mut seen = std::collections::HashSet::new();
    for dir in application_dirs() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let path = e.path();
            if path.extension().and_then(|s| s.to_str()) != Some("desktop") {
                continue;
            }
            let Some(id) = path.file_stem().map(|s| s.to_string_lossy().to_string()) else { continue };
            // Earlier directories win, matching XDG precedence.
            if !seen.insert(id.clone()) {
                continue;
            }
            if let Some(entry) = parse_desktop(&path, id) {
                out.push(entry);
            }
        }
    }
    out
}

fn application_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![];
    if let Some(home) = std::env::var_os("XDG_DATA_HOME") {
        dirs.push(PathBuf::from(home).join("applications"));
    } else if let Some(home) = std::env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join(".local/share/applications"));
    }
    let data_dirs = std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    for d in data_dirs.split(':').filter(|s| !s.is_empty()) {
        dirs.push(PathBuf::from(d).join("applications"));
    }
    dirs
}

/// Read the `[Desktop Entry]` group only, which is where `Name` and `Exec`
/// live; later groups are per-action overrides we do not want to pick up.
fn parse_desktop(path: &Path, id: String) -> Option<DesktopEntry> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut name = None;
    let mut exec = None;
    let mut in_entry = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        match key.trim() {
            "Name" if name.is_none() => name = Some(value.trim().to_string()),
            "Exec" if exec.is_none() => exec = Some(value.trim().to_string()),
            // Entries the desktop itself would not show, we do not show either.
            "NoDisplay" | "Hidden" if value.trim() == "true" => return None,
            "Type" if value.trim() != "Application" => return None,
            _ => {}
        }
    }
    Some(DesktopEntry { id, name: name?, exec: exec? })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(exec: &str) -> DesktopEntry {
        DesktopEntry { id: "test".into(), name: "Test".into(), exec: exec.into() }
    }

    #[test]
    fn field_codes_are_stripped_from_exec() {
        assert_eq!(entry("firefox %u").exec_argv(), vec!["firefox"]);
        assert_eq!(entry("/usr/bin/code --new-window %F").exec_argv(), vec!["/usr/bin/code", "--new-window"]);
        // A bare "%" argument is not a field code and must survive.
        assert_eq!(entry("calc %").exec_argv(), vec!["calc", "%"]);
    }

    #[test]
    fn processes_match_through_the_comm_truncation() {
        // /proc/<pid>/comm is capped at 15 characters, so a long binary name
        // never compares equal without the truncation.
        let e = entry("/usr/bin/gnome-system-monitor");
        assert!(e.matches_process("gnome-system-mo"), "truncated comm should match");
        assert!(e.matches_process("gnome-system-monitor"), "untruncated comm should match too");
        assert!(!e.matches_process("firefox"));
        assert!(!e.matches_process(""), "an empty comm must never match");
    }
}
