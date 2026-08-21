//! X11 support: XTest injection, and the window/display enumeration that a
//! plain X session can answer.
//!
//! This is the fallback path. On Wayland the portal owns both capture and
//! input and none of this runs; on X11 the portal may still own capture (many
//! desktops route ScreenCast through the portal either way) while injection
//! comes from XTest, which is why the two are independent.
//!
//! `x11rb` speaks the wire protocol directly, so none of this links libX11 or
//! libXtst — building the Linux host needs no X headers at all.

use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{self, ConnectionExt as _};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

use crate::{CaptureError, Result, Target};
use stream_protocol::SurfaceId;

/// X event types used with `XTestFakeInput`.
const KEY_PRESS: u8 = 2;
const KEY_RELEASE: u8 = 3;
const BUTTON_PRESS: u8 = 4;
const BUTTON_RELEASE: u8 = 5;
const MOTION_NOTIFY: u8 = 6;

pub struct XTest {
    conn: RustConnection,
    root: xproto::Window,
    /// A keycode with no mapping, borrowed to type characters that no physical
    /// key produces. `None` if the keyboard map is completely full.
    scratch_keycode: Option<u8>,
}

impl XTest {
    pub fn open() -> Result<Self> {
        if std::env::var_os("DISPLAY").is_none() {
            return Err(CaptureError::Unsupported("no DISPLAY"));
        }
        let (conn, screen_num) = x11rb::connect(None).map_err(|e| CaptureError::Platform(format!("X11 connect: {e}")))?;
        let root = conn.setup().roots[screen_num].root;
        // Fail here rather than at the first keystroke if the server has no
        // XTEST extension.
        conn.xtest_get_version(2, 2)
            .map_err(|e| CaptureError::Platform(format!("XTEST: {e}")))?
            .reply()
            .map_err(|e| CaptureError::Unsupported(super::leak_static(format!("XTEST unavailable: {e}"))))?;
        let scratch_keycode = find_scratch_keycode(&conn);
        Ok(Self { conn, root, scratch_keycode })
    }

    fn fake(&self, ty: u8, detail: u8, x: i16, y: i16) -> Result<()> {
        self.conn
            .xtest_fake_input(ty, detail, 0, self.root, x, y, 0)
            .map_err(|e| CaptureError::Platform(format!("XTestFakeInput: {e}")))?;
        self.conn.flush().map_err(|e| CaptureError::Platform(format!("X11 flush: {e}")))
    }

    pub fn motion_absolute(&mut self, x: i32, y: i32) -> Result<()> {
        self.fake(MOTION_NOTIFY, 0, x as i16, y as i16)
    }

    /// Relative motion. `detail` of 1 marks the coordinates as a delta.
    pub fn motion_relative(&mut self, dx: i32, dy: i32) -> Result<()> {
        self.fake(MOTION_NOTIFY, 1, dx as i16, dy as i16)
    }

    pub fn button(&mut self, button: u8, down: bool) -> Result<()> {
        self.fake(if down { BUTTON_PRESS } else { BUTTON_RELEASE }, button, 0, 0)
    }

    pub fn click(&mut self, button: u8) -> Result<()> {
        self.button(button, true)?;
        self.button(button, false)
    }

    pub fn key(&mut self, keycode: u8, down: bool) -> Result<()> {
        self.fake(if down { KEY_PRESS } else { KEY_RELEASE }, keycode, 0, 0)
    }

    /// Type committed text by temporarily binding each character's keysym to a
    /// spare keycode. This is how `xdotool type` works, and it is the only way
    /// to emit a character the remote layout has no key for.
    pub fn text(&mut self, text: &str) -> Result<()> {
        let Some(code) = self.scratch_keycode else {
            return Err(CaptureError::Unsupported("no spare X keycode to type text with"));
        };
        for ch in text.chars() {
            let keysym = super::keysym_for_char(ch);
            // Bind the same keysym across the whole column so no modifier
            // state can select a different one.
            self.conn
                .change_keyboard_mapping(1, code, 2, &[keysym, keysym])
                .map_err(|e| CaptureError::Platform(format!("ChangeKeyboardMapping: {e}")))?;
            self.conn.flush().map_err(|e| CaptureError::Platform(e.to_string()))?;
            self.key(code, true)?;
            self.key(code, false)?;
        }
        // Hand the keycode back, so a later real key press on it is not
        // silently reinterpreted.
        let _ = self.conn.change_keyboard_mapping(1, code, 2, &[0, 0]);
        let _ = self.conn.flush();
        Ok(())
    }

    /// Global bounds of the surface a session is streaming, so normalized
    /// pointer coordinates land in the right place.
    pub fn target_bounds(&self, target: Target) -> Result<(i32, i32, u32, u32)> {
        match target {
            Target::Window(id) => {
                let win = id.0 as xproto::Window;
                let geom = self
                    .conn
                    .get_geometry(win)
                    .map_err(|e| CaptureError::Platform(e.to_string()))?
                    .reply()
                    .map_err(|_| CaptureError::NotFound)?;
                // Geometry is parent-relative; translate to the root so a
                // moved window still receives clicks in the right place.
                let t = self
                    .conn
                    .translate_coordinates(win, self.root, 0, 0)
                    .map_err(|e| CaptureError::Platform(e.to_string()))?
                    .reply()
                    .map_err(|_| CaptureError::NotFound)?;
                Ok((t.dst_x as i32, t.dst_y as i32, geom.width as u32, geom.height as u32))
            }
            Target::Display(id) => {
                for d in self.displays()? {
                    if d.id == id {
                        return Ok((d.x, d.y, d.width, d.height));
                    }
                }
                self.root_bounds()
            }
            Target::Application { .. } => self.root_bounds(),
        }
    }

    fn root_bounds(&self) -> Result<(i32, i32, u32, u32)> {
        let geom = self
            .conn
            .get_geometry(self.root)
            .map_err(|e| CaptureError::Platform(e.to_string()))?
            .reply()
            .map_err(|e| CaptureError::Platform(e.to_string()))?;
        Ok((0, 0, geom.width as u32, geom.height as u32))
    }

    /// Connected outputs, from RandR.
    pub fn displays(&self) -> Result<Vec<DisplayGeometry>> {
        let res = self
            .conn
            .randr_get_screen_resources_current(self.root)
            .map_err(|e| CaptureError::Platform(e.to_string()))?
            .reply()
            .map_err(|e| CaptureError::Platform(e.to_string()))?;
        let primary = self
            .conn
            .randr_get_output_primary(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.output);

        let mut out = vec![];
        for &crtc in &res.crtcs {
            let Ok(info) = self.conn.randr_get_crtc_info(crtc, res.config_timestamp) else { continue };
            let Ok(info) = info.reply() else { continue };
            if info.width == 0 || info.height == 0 {
                continue;
            }
            let name = info
                .outputs
                .first()
                .and_then(|&o| self.conn.randr_get_output_info(o, res.config_timestamp).ok())
                .and_then(|c| c.reply().ok())
                .map(|r| String::from_utf8_lossy(&r.name).to_string())
                .unwrap_or_else(|| format!("Display {crtc}"));
            let refresh_hz = res
                .modes
                .iter()
                .find(|m| m.id == info.mode)
                .map(|m| {
                    let total = m.htotal as u64 * m.vtotal as u64;
                    if total == 0 { 60 } else { (m.dot_clock as u64 / total) as u16 }
                })
                .unwrap_or(60);
            out.push(DisplayGeometry {
                id: SurfaceId(crtc as u64),
                name,
                x: info.x as i32,
                y: info.y as i32,
                width: info.width as u32,
                height: info.height as u32,
                refresh_hz,
                primary: info.outputs.first().copied() == primary,
            });
        }
        Ok(out)
    }

    /// Top-level windows, from `_NET_CLIENT_LIST` where the window manager
    /// publishes it, falling back to walking the root's children.
    pub fn windows(&self) -> Result<Vec<WindowGeometry>> {
        let ids = self.client_list().unwrap_or_default();
        let ids = if ids.is_empty() {
            self.conn
                .query_tree(self.root)
                .map_err(|e| CaptureError::Platform(e.to_string()))?
                .reply()
                .map_err(|e| CaptureError::Platform(e.to_string()))?
                .children
        } else {
            ids
        };

        let mut out = vec![];
        for win in ids {
            let Ok(attrs) = self.conn.get_window_attributes(win) else { continue };
            let Ok(attrs) = attrs.reply() else { continue };
            if attrs.override_redirect || attrs.map_state != xproto::MapState::VIEWABLE {
                continue;
            }
            let Ok(geom) = self.conn.get_geometry(win) else { continue };
            let Ok(geom) = geom.reply() else { continue };
            if geom.width < 8 || geom.height < 8 {
                continue;
            }
            let t = self
                .conn
                .translate_coordinates(win, self.root, 0, 0)
                .ok()
                .and_then(|c| c.reply().ok());
            let (x, y) = t.map(|t| (t.dst_x as i32, t.dst_y as i32)).unwrap_or((geom.x as i32, geom.y as i32));
            out.push(WindowGeometry {
                id: SurfaceId(win as u64),
                title: self.window_title(win).unwrap_or_default(),
                pid: self.window_pid(win).unwrap_or(0),
                x,
                y,
                width: geom.width as u32,
                height: geom.height as u32,
            });
        }
        Ok(out)
    }

    fn atom(&self, name: &str) -> Option<xproto::Atom> {
        self.conn.intern_atom(true, name.as_bytes()).ok()?.reply().ok().map(|r| r.atom)
    }

    fn client_list(&self) -> Option<Vec<xproto::Window>> {
        let atom = self.atom("_NET_CLIENT_LIST")?;
        let r = self
            .conn
            .get_property(false, self.root, atom, xproto::AtomEnum::WINDOW, 0, u32::MAX)
            .ok()?
            .reply()
            .ok()?;
        // Collect before `r` drops: `value32` borrows the reply's buffer.
        let windows: Vec<xproto::Window> = r.value32()?.collect();
        Some(windows)
    }

    fn window_title(&self, win: xproto::Window) -> Option<String> {
        // `_NET_WM_NAME` is UTF-8 and current; `WM_NAME` is the Latin-1
        // fallback for applications that never adopted EWMH.
        if let Some(atom) = self.atom("_NET_WM_NAME") {
            if let Some(utf8) = self.atom("UTF8_STRING") {
                if let Ok(Ok(r)) = self.conn.get_property(false, win, atom, utf8, 0, 1024).map(|c| c.reply()) {
                    if !r.value.is_empty() {
                        return Some(String::from_utf8_lossy(&r.value).to_string());
                    }
                }
            }
        }
        let r = self
            .conn
            .get_property(false, win, xproto::AtomEnum::WM_NAME, xproto::AtomEnum::STRING, 0, 1024)
            .ok()?
            .reply()
            .ok()?;
        (!r.value.is_empty()).then(|| String::from_utf8_lossy(&r.value).to_string())
    }

    fn window_pid(&self, win: xproto::Window) -> Option<u32> {
        let atom = self.atom("_NET_WM_PID")?;
        let r = self
            .conn
            .get_property(false, win, atom, xproto::AtomEnum::CARDINAL, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        // Bind before `r` drops: `value32` borrows the reply's buffer.
        let pid = r.value32()?.next();
        pid
    }

    /// Raise and focus a window, the EWMH way where the window manager
    /// supports it.
    pub fn focus_window(&self, id: SurfaceId) -> Result<()> {
        let win = id.0 as xproto::Window;
        if let Some(atom) = self.atom("_NET_ACTIVE_WINDOW") {
            let ev = xproto::ClientMessageEvent::new(
                32,
                win,
                atom,
                // source indication 2 = a pager, which window managers honour
                // without the focus-stealing prevention they apply to apps.
                [2, x11rb::CURRENT_TIME, 0, 0, 0],
            );
            let mask = xproto::EventMask::SUBSTRUCTURE_NOTIFY | xproto::EventMask::SUBSTRUCTURE_REDIRECT;
            if self.conn.send_event(false, self.root, mask, ev).is_ok() {
                let _ = self.conn.flush();
                return Ok(());
            }
        }
        self.conn
            .configure_window(win, &xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE))
            .map_err(|e| CaptureError::Platform(e.to_string()))?;
        self.conn.flush().map_err(|e| CaptureError::Platform(e.to_string()))
    }
}

pub struct DisplayGeometry {
    pub id: SurfaceId,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
    pub primary: bool,
}

pub struct WindowGeometry {
    pub id: SurfaceId,
    pub title: String,
    pub pid: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// A keycode the server maps to nothing, safe to borrow for typing text.
fn find_scratch_keycode(conn: &RustConnection) -> Option<u8> {
    let setup = conn.setup();
    let min = setup.min_keycode;
    let max = setup.max_keycode;
    let count = (max - min) as u16 + 1;
    let map = conn.get_keyboard_mapping(min, count as u8).ok()?.reply().ok()?;
    let per = map.keysyms_per_keycode as usize;
    for i in 0..count as usize {
        let row = map.keysyms.get(i * per..(i + 1) * per)?;
        if row.iter().all(|&k| k == 0) {
            return Some(min + i as u8);
        }
    }
    None
}
