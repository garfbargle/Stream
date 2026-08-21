//! BGRA/BGRx → NV12 colour conversion.
//!
//! Hardware encoders take NV12; screen capture hands us packed 32-bit BGR.
//! On macOS that gap does not exist — ScreenCaptureKit gives VideoToolbox a
//! `CVPixelBuffer` it ingests directly — but on Linux the VA-API bindings we
//! use expose no video-processing entry point, so the conversion lands on the
//! CPU. It is the one unavoidable per-pixel cost in the Linux host pipeline,
//! so it is written to be cheap and measured honestly as part of encode time.
//!
//! Full-range BT.709, matching what the SPS declares (`h264::write_sps`).
//! Getting this pair out of step is the classic washed-out-desktop bug.
//!
//! Chroma is sampled from the top-left pixel of each 2x2 block rather than
//! averaged. Desktop content is dominated by hard edges — text, window
//! borders, cursors — where averaging chroma across an edge produces coloured
//! fringes that look worse than the aliasing it removes.

/// Fixed-point BT.709 coefficients, full range, in Q16.
mod bt709 {
    pub const YR: i32 = 13_933; // 0.2126
    pub const YG: i32 = 46_871; // 0.7152
    pub const YB: i32 = 4_732; // 0.0722
    pub const UR: i32 = -7_509; // -0.1146
    pub const UG: i32 = -25_259; // -0.3854
    pub const UB: i32 = 32_768; // 0.5
    pub const VR: i32 = 32_768; // 0.5
    pub const VG: i32 = -29_763; // -0.4542
    pub const VB: i32 = -3_005; // -0.0458
}

/// How many rows one worker converts at a time. Chosen so a band is a few
/// hundred KB — small enough to stay in cache, large enough that the split
/// costs nothing.
const BAND_ROWS: usize = 64;

/// Convert packed BGRA (or BGRx; the fourth byte is ignored) into NV12.
///
/// `src_stride` is in bytes. `y_plane` must be `y_stride * height` bytes and
/// `uv_plane` at least `uv_stride * height.div_ceil(2)`.
///
/// Odd widths and heights are handled by reusing the last column/row for the
/// missing half of a chroma block.
// Planes and strides come from the encoder's mapped surface, which describes
// each plane independently; bundling them into a struct here would only move
// the same fields behind another name.
#[allow(clippy::too_many_arguments)]
pub fn bgra_to_nv12(
    src: &[u8],
    src_stride: usize,
    width: usize,
    height: usize,
    y_plane: &mut [u8],
    y_stride: usize,
    uv_plane: &mut [u8],
    uv_stride: usize,
) {
    assert!(src_stride >= width * 4, "source stride too small");
    assert!(y_stride >= width, "luma stride too small");
    assert!(uv_stride >= width.div_ceil(2) * 2, "chroma stride too small");
    assert!(src.len() >= src_stride * height.saturating_sub(1) + width * 4, "source too small");
    assert!(y_plane.len() >= y_stride * height.saturating_sub(1) + width, "luma plane too small");

    // Split into bands of whole chroma rows so no two workers write the same
    // UV row. Each band owns a disjoint slice of both planes.
    let band = BAND_ROWS & !1; // must be even
    let workers = workers_for(width, height);
    if workers <= 1 {
        convert_rows(src, src_stride, width, 0, height, y_plane, y_stride, uv_plane, uv_stride);
        return;
    }

    std::thread::scope(|scope| {
        let mut y_rest: &mut [u8] = y_plane;
        let mut uv_rest: &mut [u8] = uv_plane;
        let mut row = 0usize;
        while row < height {
            let rows = band.min(height - row);
            let y_take = (y_stride * rows).min(y_rest.len());
            let (y_band, y_tail) = y_rest.split_at_mut(y_take);
            let uv_take = (uv_stride * rows.div_ceil(2)).min(uv_rest.len());
            let (uv_band, uv_tail) = uv_rest.split_at_mut(uv_take);
            y_rest = y_tail;
            uv_rest = uv_tail;

            let start = row;
            scope.spawn(move || {
                convert_rows(src, src_stride, width, start, rows, y_band, y_stride, uv_band, uv_stride);
            });
            row += rows;
        }
    });
}

/// One band: `rows` rows starting at absolute row `start`. The plane slices
/// are band-local, so they are indexed from zero.
#[allow(clippy::too_many_arguments)]
fn convert_rows(
    src: &[u8],
    src_stride: usize,
    width: usize,
    start: usize,
    rows: usize,
    y_plane: &mut [u8],
    y_stride: usize,
    uv_plane: &mut [u8],
    uv_stride: usize,
) {
    use bt709::*;
    for r in 0..rows {
        let sy = start + r;
        let src_row = &src[sy * src_stride..][..width * 4];
        let y_row = &mut y_plane[r * y_stride..][..width];
        for x in 0..width {
            let p = &src_row[x * 4..][..4];
            let (b, g, rr) = (p[0] as i32, p[1] as i32, p[2] as i32);
            y_row[x] = (((YR * rr + YG * g + YB * b) + 32_768) >> 16).clamp(0, 255) as u8;
        }
        // Chroma once per 2x2 block, from the block's top-left sample.
        if r % 2 == 0 {
            let uv_row = &mut uv_plane[(r / 2) * uv_stride..];
            for cx in 0..width.div_ceil(2) {
                let p = &src_row[(cx * 2) * 4..][..4];
                let (b, g, rr) = (p[0] as i32, p[1] as i32, p[2] as i32);
                let u = (((UR * rr + UG * g + UB * b) + 32_768) >> 16) + 128;
                let v = (((VR * rr + VG * g + VB * b) + 32_768) >> 16) + 128;
                uv_row[cx * 2] = u.clamp(0, 255) as u8;
                uv_row[cx * 2 + 1] = v.clamp(0, 255) as u8;
            }
        }
    }
}

/// Only parallelise once there is enough work to pay for the threads: below
/// roughly a 720p frame the spawn cost dominates.
fn workers_for(width: usize, height: usize) -> usize {
    let pixels = width * height;
    if pixels < 1 << 19 {
        return 1;
    }
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convert(width: usize, height: usize, px: impl Fn(usize, usize) -> [u8; 4]) -> (Vec<u8>, Vec<u8>) {
        let stride = width * 4;
        let mut src = vec![0u8; stride * height];
        for y in 0..height {
            for x in 0..width {
                src[y * stride + x * 4..][..4].copy_from_slice(&px(x, y));
            }
        }
        let y_stride = width;
        let uv_stride = width.div_ceil(2) * 2;
        let mut yp = vec![0u8; y_stride * height];
        let mut uv = vec![0u8; uv_stride * height.div_ceil(2)];
        bgra_to_nv12(&src, stride, width, height, &mut yp, y_stride, &mut uv, uv_stride);
        (yp, uv)
    }

    #[test]
    fn greys_are_neutral_and_full_range() {
        // Full range: black is 0 and white is 255, not 16 and 235.
        for level in [0u8, 64, 128, 255] {
            let (y, uv) = convert(16, 16, |_, _| [level, level, level, 255]);
            assert!(y.iter().all(|&v| v.abs_diff(level) <= 1), "grey {level} → luma {:?}", &y[..4]);
            assert!(uv.iter().all(|&v| v.abs_diff(128) <= 1), "grey {level} should be chroma-neutral");
        }
    }

    #[test]
    fn primaries_land_where_bt709_says() {
        // BGRA input. Luma weights: R 0.2126, G 0.7152, B 0.0722.
        let (y, _) = convert(8, 8, |_, _| [0, 0, 255, 255]);
        assert!(y[0].abs_diff(54) <= 1, "pure red luma {}", y[0]);
        let (y, _) = convert(8, 8, |_, _| [0, 255, 0, 255]);
        assert!(y[0].abs_diff(182) <= 1, "pure green luma {}", y[0]);
        let (y, _) = convert(8, 8, |_, _| [255, 0, 0, 255]);
        assert!(y[0].abs_diff(18) <= 1, "pure blue luma {}", y[0]);

        // Blue is the U extreme, red the V extreme.
        let (_, uv) = convert(8, 8, |_, _| [255, 0, 0, 255]);
        assert!(uv[0] > 230, "blue should push U high, got {}", uv[0]);
        let (_, uv) = convert(8, 8, |_, _| [0, 0, 255, 255]);
        assert!(uv[1] > 230, "red should push V high, got {}", uv[1]);
    }

    #[test]
    fn luma_is_per_pixel_not_per_block() {
        // A one-pixel-wide vertical line must survive in luma: losing it would
        // mean the conversion is subsampling luma along with chroma, which is
        // exactly how remote desktop text turns to mush.
        let (y, _) = convert(8, 4, |x, _| if x == 3 { [255, 255, 255, 255] } else { [0, 0, 0, 255] });
        for row in 0..4 {
            assert_eq!(y[row * 8 + 3], 255, "line lost on row {row}");
            assert_eq!(y[row * 8 + 2], 0);
            assert_eq!(y[row * 8 + 4], 0);
        }
    }

    #[test]
    fn odd_sizes_are_fully_covered() {
        // 2x2 chroma blocks do not tile an odd frame; every plane byte must
        // still be written, and the planes must be the right size.
        for &(w, h) in &[(1usize, 1usize), (3, 3), (7, 5), (1, 9), (9, 1)] {
            let (y, uv) = convert(w, h, |x, _| [0, 0, if x % 2 == 0 { 255 } else { 0 }, 255]);
            assert_eq!(y.len(), w * h);
            assert_eq!(uv.len(), w.div_ceil(2) * 2 * h.div_ceil(2));
            // Every 2x2 block got a chroma pair (nothing left at the initial 0).
            assert!(uv.chunks(2).all(|c| c[0] != 0 || c[1] != 0), "{w}x{h} left chroma unwritten");
        }
    }

    #[test]
    fn threaded_and_single_threaded_agree() {
        // Large enough to cross the parallel threshold, and not a multiple of
        // the band height, so the tail band is exercised too.
        let (w, h) = (1024usize, 600usize);
        let px = |x: usize, y: usize| [(x % 251) as u8, (y % 253) as u8, ((x * y) % 249) as u8, 255];
        let (y_par, uv_par) = convert(w, h, px);

        let stride = w * 4;
        let mut src = vec![0u8; stride * h];
        for yy in 0..h {
            for xx in 0..w {
                src[yy * stride + xx * 4..][..4].copy_from_slice(&px(xx, yy));
            }
        }
        let uv_stride = w;
        let mut y_seq = vec![0u8; w * h];
        let mut uv_seq = vec![0u8; uv_stride * h.div_ceil(2)];
        convert_rows(&src, stride, w, 0, h, &mut y_seq, w, &mut uv_seq, uv_stride);

        assert!(y_par == y_seq, "luma differs between the threaded and sequential paths");
        assert!(uv_par == uv_seq, "chroma differs between the threaded and sequential paths");
    }
}
