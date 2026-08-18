//! Resolution & coordinate geometry. The client sends a *bounding box*; the
//! host fits its surface inside it preserving aspect ratio (never stretches).
//! The reverse map turns client-local pointer coordinates into normalized
//! surface coordinates the host injects.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub w: u32,
    pub h: u32,
}
impl Rect {
    pub fn new(w: u32, h: u32) -> Self {
        Self { w: w.max(1), h: h.max(1) }
    }
    pub fn aspect(&self) -> f64 {
        self.w as f64 / self.h as f64
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScaleMode {
    /// Whole surface visible, letterboxed. Default.
    Fit,
    /// Fill the viewport, cropping overflow.
    Fill,
    /// One remote pixel per client pixel; pan if larger.
    OneToOne,
}

/// The streamed surface placed inside a client viewport.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewport {
    /// Streamed surface size (what the host encodes).
    pub surface: Rect,
    /// Client area in device pixels.
    pub client: Rect,
    pub mode: ScaleMode,
}

/// The placed rectangle of the surface within the client area, device pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub scale: f64,
}

/// Compute the encode size for a host surface fitted into a client bounding
/// box, preserving the surface's aspect ratio, never upscaling beyond 1:1, and
/// clamped to even dimensions (encoder-friendly) and a hardware cap.
pub fn fit(surface: Rect, max: Rect, cap: Rect) -> Rect {
    let sa = surface.aspect();
    let (mut w, mut h);
    let box_a = max.aspect();
    if box_a > sa {
        // box is wider: height-bound
        h = max.h.min(surface.h);
        w = (h as f64 * sa).round() as u32;
    } else {
        w = max.w.min(surface.w);
        h = (w as f64 / sa).round() as u32;
    }
    w = w.min(cap.w).max(16);
    h = h.min(cap.h).max(16);
    // even dims
    w &= !1;
    h &= !1;
    Rect::new(w, h)
}

impl Viewport {
    pub fn placement(&self) -> Placement {
        let s = self.surface;
        let c = self.client;
        match self.mode {
            ScaleMode::Fit | ScaleMode::Fill => {
                let sx = c.w as f64 / s.w as f64;
                let sy = c.h as f64 / s.h as f64;
                let scale = if self.mode == ScaleMode::Fit { sx.min(sy) } else { sx.max(sy) };
                let w = s.w as f64 * scale;
                let h = s.h as f64 * scale;
                Placement { x: (c.w as f64 - w) / 2.0, y: (c.h as f64 - h) / 2.0, w, h, scale }
            }
            ScaleMode::OneToOne => {
                let w = s.w as f64;
                let h = s.h as f64;
                Placement { x: (c.w as f64 - w) / 2.0, y: (c.h as f64 - h) / 2.0, w, h, scale: 1.0 }
            }
        }
    }

    /// Map a client-local pointer position (device px) to normalized surface
    /// coordinates (0..=65535). Returns None if outside the surface (Fit
    /// letterbox) — the caller suppresses the event or clamps.
    pub fn to_surface_norm(&self, cx: f64, cy: f64) -> Option<(u16, u16)> {
        let p = self.placement();
        let u = (cx - p.x) / p.w;
        let v = (cy - p.y) / p.h;
        if u < 0.0 || u > 1.0 || v < 0.0 || v > 1.0 {
            return None;
        }
        Some(((u * NORM).round() as u16, (v * NORM).round() as u16))
    }

    /// Clamped variant for pointer-captured / relative fallbacks.
    pub fn to_surface_norm_clamped(&self, cx: f64, cy: f64) -> (u16, u16) {
        let p = self.placement();
        let u = ((cx - p.x) / p.w).clamp(0.0, 1.0);
        let v = ((cy - p.y) / p.h).clamp(0.0, 1.0);
        ((u * NORM).round() as u16, (v * NORM).round() as u16)
    }
}

const NORM: f64 = 65535.0;

/// Host side: map normalized surface coords to host-surface pixels given the
/// surface's actual host size (which may differ from the encode size).
pub fn norm_to_host_px(nx: u16, ny: u16, host: Rect) -> (i32, i32) {
    let x = (nx as f64 / NORM * host.w as f64).round() as i32;
    let y = (ny as f64 / NORM * host.h as f64).round() as i32;
    (x.clamp(0, host.w as i32 - 1), y.clamp(0, host.h as i32 - 1))
}

/// Host side for a window/app session: normalized coords are relative to the
/// window; add the window's host-desktop origin to target the global surface.
pub fn norm_to_window_desktop_px(nx: u16, ny: u16, win_origin: (i32, i32), win: Rect) -> (i32, i32) {
    let (lx, ly) = norm_to_host_px(nx, ny, win);
    (win_origin.0 + lx, win_origin.1 + ly)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_aspect_no_stretch() {
        // 2560x1600 (16:10) into 1920x1080 (16:9) → height-bound at 1080 → 1728x1080
        let r = fit(Rect::new(2560, 1600), Rect::new(1920, 1080), Rect::new(4096, 4096));
        assert_eq!(r, Rect::new(1728, 1080));
        assert!((r.aspect() - 1.6).abs() < 0.01);
    }

    #[test]
    fn never_upscales() {
        let r = fit(Rect::new(800, 600), Rect::new(1920, 1080), Rect::new(4096, 4096));
        assert_eq!(r, Rect::new(800, 600));
    }

    #[test]
    fn respects_hardware_cap() {
        let r = fit(Rect::new(8000, 4000), Rect::new(8000, 4000), Rect::new(4096, 4096));
        assert!(r.w <= 4096 && r.h <= 4096);
    }

    #[test]
    fn pointer_roundtrip_center_and_corners() {
        let vp = Viewport { surface: Rect::new(1728, 1080), client: Rect::new(1920, 1080), mode: ScaleMode::Fit };
        let p = vp.placement();
        // center of surface → ~32767
        let (nx, ny) = vp.to_surface_norm(p.x + p.w / 2.0, p.y + p.h / 2.0).unwrap();
        assert!((nx as i32 - 32767).abs() <= 1 && (ny as i32 - 32767).abs() <= 1);
        // top-left of surface → (0,0) within rounding
        let (nx, ny) = vp.to_surface_norm(p.x + 0.01, p.y + 0.01).unwrap();
        assert!(nx <= 1 && ny <= 1);
        // in the letterbox bar → None
        assert!(vp.to_surface_norm(1.0, 540.0).is_none());
    }

    #[test]
    fn norm_maps_into_actual_host_pixels() {
        // encode size differs from host size; input maps to host px.
        let host = Rect::new(2560, 1600);
        assert_eq!(norm_to_host_px(0, 0, host), (0, 0));
        assert_eq!(norm_to_host_px(65535, 65535, host), (2559, 1599));
        assert_eq!(norm_to_host_px(32767, 32767, host), (1280, 800));
    }

    #[test]
    fn window_coords_offset_by_origin() {
        let win = Rect::new(1000, 800);
        assert_eq!(norm_to_window_desktop_px(0, 0, (300, 200), win), (300, 200));
        assert_eq!(norm_to_window_desktop_px(65535, 65535, (300, 200), win), (300 + 999, 200 + 799));
    }
}
