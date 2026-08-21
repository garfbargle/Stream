//! H.264 parameter-set construction and bitstream reshaping.
//!
//! Platforms differ in how much of the bitstream they hand back. VideoToolbox
//! produces a complete `avcC` record; VA-API drivers generally emit *slices
//! only* unless the caller supplies packed headers, so the SPS and PPS have to
//! be written by hand. That is what lives here: a bit writer, the two
//! parameter sets, the `avcC` record built from them, and Annex-B → AVCC
//! reshaping.
//!
//! It sits in `stream-video` rather than next to the Linux backend because
//! none of it is platform-specific — and because being platform-independent
//! means it is unit-tested on every machine that runs `cargo test`, not only
//! on one with a GPU.
//!
//! Two choices here are latency decisions rather than defaults:
//!
//! * `pic_order_cnt_type = 2` — POC is implied by decode order, which is only
//!   legal when there is no reordering. We never reorder (no B-frames), and it
//!   removes a per-slice field.
//! * The VUI carries `bitstream_restriction_flag` with `max_num_reorder_frames = 0`
//!   and `max_dec_frame_buffering = 1`. Decoders that honour it stop holding
//!   frames back "in case" a reorder arrives, which is worth a frame or two of
//!   latency on exactly the hardware decoders we target.

/// Writes bits MSB-first, as H.264 syntax elements are defined.
#[derive(Default)]
pub struct BitWriter {
    out: Vec<u8>,
    /// Partially filled byte, bits packed from the top.
    cur: u8,
    /// Bits already placed in `cur`, 0..8.
    used: u8,
}

impl BitWriter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn bit(&mut self, b: bool) {
        self.cur |= (b as u8) << (7 - self.used);
        self.used += 1;
        if self.used == 8 {
            self.out.push(self.cur);
            self.cur = 0;
            self.used = 0;
        }
    }

    /// `n` low bits of `v`, most significant first. `n` must be 0..=32.
    pub fn bits(&mut self, v: u32, n: u8) {
        debug_assert!(n <= 32);
        for i in (0..n).rev() {
            self.bit((v >> i) & 1 == 1);
        }
    }

    pub fn flag(&mut self, b: bool) {
        self.bit(b);
    }

    /// Unsigned Exp-Golomb (`ue(v)`).
    pub fn ue(&mut self, v: u32) {
        // codeNum + 1 written as a zero-prefixed binary of its own length.
        let x = v as u64 + 1;
        let n = 64 - x.leading_zeros() as u8; // bit length of x, >= 1
        for _ in 0..(n - 1) {
            self.bit(false);
        }
        for i in (0..n).rev() {
            self.bit((x >> i) & 1 == 1);
        }
    }

    /// Signed Exp-Golomb (`se(v)`).
    pub fn se(&mut self, v: i32) {
        // 0, 1, -1, 2, -2, ... → 0, 1, 2, 3, 4, ...
        let mapped = if v <= 0 { (-(v as i64) * 2) as u64 } else { (v as i64 * 2 - 1) as u64 };
        self.ue(mapped as u32);
    }

    /// `rbsp_trailing_bits`: a stop bit, then zeros to the byte boundary.
    pub fn trailing(&mut self) {
        self.bit(true);
        while self.used != 0 {
            self.bit(false);
        }
    }

    /// The raw bytes written so far. Call `trailing()` first for a complete
    /// RBSP; any partial byte is emitted zero-padded.
    pub fn finish(mut self) -> Vec<u8> {
        if self.used != 0 {
            self.out.push(self.cur);
            self.cur = 0;
            self.used = 0;
        }
        self.out
    }
}

/// Insert emulation-prevention bytes: any `00 00 00|01|02|03` becomes
/// `00 00 03 0x`, so a start code can never appear inside a NAL payload.
pub fn escape_rbsp(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len() + rbsp.len() / 64 + 4);
    let mut zeros = 0usize;
    for &b in rbsp {
        if zeros >= 2 && b <= 0x03 {
            out.push(0x03);
            zeros = 0;
        }
        out.push(b);
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
    out
}

/// Remove emulation-prevention bytes. Inverse of [`escape_rbsp`].
pub fn unescape_rbsp(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0usize;
    for &b in nal {
        if zeros >= 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        out.push(b);
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
    out
}

/// H.264 profiles we emit. Constrained Baseline is the universal floor;
/// High is what every hardware decoder we target actually prefers.
pub mod profile {
    pub const BASELINE: u8 = 66;
    pub const MAIN: u8 = 77;
    pub const HIGH: u8 = 100;
}

/// The subset of SPS syntax this encoder ever varies.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sps {
    pub profile_idc: u8,
    pub level_idc: u8,
    pub seq_parameter_set_id: u32,
    pub log2_max_frame_num_minus4: u32,
    pub max_num_ref_frames: u32,
    /// Coded size in macroblocks; the visible size is this minus the crop.
    pub width_mbs: u32,
    pub height_mbs: u32,
    /// Visible size in pixels, used to derive frame cropping.
    pub width: u32,
    pub height: u32,
    /// VUI timing: `time_scale / (2 * num_units_in_tick)` is the frame rate.
    pub fps: u32,
}

impl Sps {
    /// A low-latency SPS for `width`x`height` at `fps`.
    pub fn new(width: u32, height: u32, fps: u32, profile_idc: u8, level_idc: u8) -> Self {
        Self {
            profile_idc,
            level_idc,
            seq_parameter_set_id: 0,
            // 16-bit frame_num wraps every 65536 frames — far past any point
            // the stream would have been reset for other reasons.
            log2_max_frame_num_minus4: 12,
            max_num_ref_frames: 1,
            width_mbs: width.div_ceil(16),
            height_mbs: height.div_ceil(16),
            width,
            height,
            fps: fps.max(1),
        }
    }

    /// Cropping needed because the coded size is macroblock-aligned. Units are
    /// chroma samples for 4:2:0, i.e. two luma samples per unit horizontally
    /// and vertically for a frame-only stream.
    pub fn crop(&self) -> (u32, u32) {
        let right = (self.width_mbs * 16 - self.width) / 2;
        let bottom = (self.height_mbs * 16 - self.height) / 2;
        (right, bottom)
    }
}

/// Write the SPS as a complete NAL unit: header byte, escaped payload, no
/// start code and no length prefix.
pub fn write_sps(s: &Sps) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.bits(s.profile_idc as u32, 8);
    // constraint_set0..5 + 2 reserved zero bits. We assert nothing beyond the
    // profile itself, which is always safe.
    w.bits(0, 8);
    w.bits(s.level_idc as u32, 8);
    w.ue(s.seq_parameter_set_id);

    if matches!(s.profile_idc, profile::HIGH | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128) {
        w.ue(1); // chroma_format_idc: 4:2:0
        w.ue(0); // bit_depth_luma_minus8
        w.ue(0); // bit_depth_chroma_minus8
        w.flag(false); // qpprime_y_zero_transform_bypass_flag
        w.flag(false); // seq_scaling_matrix_present_flag
    }

    w.ue(s.log2_max_frame_num_minus4);
    // pic_order_cnt_type 2: display order == decode order. Legal only without
    // reordering, which is exactly our case, and it drops a per-slice field.
    w.ue(2);
    w.ue(s.max_num_ref_frames);
    w.flag(false); // gaps_in_frame_num_value_allowed_flag
    w.ue(s.width_mbs - 1);
    w.ue(s.height_mbs - 1);
    w.flag(true); // frame_mbs_only_flag: progressive only
    w.flag(true); // direct_8x8_inference_flag

    let (crop_r, crop_b) = s.crop();
    let cropping = crop_r != 0 || crop_b != 0;
    w.flag(cropping);
    if cropping {
        w.ue(0); // left
        w.ue(crop_r); // right
        w.ue(0); // top
        w.ue(crop_b); // bottom
    }

    // VUI: timing plus the bitstream restrictions that stop a decoder from
    // buffering frames it will never need to reorder.
    w.flag(true); // vui_parameters_present_flag
    w.flag(false); // aspect_ratio_info_present_flag
    w.flag(false); // overscan_info_present_flag
    // Declare the colour space rather than leaving a decoder to guess. A
    // desktop is mostly text, and "unspecified" gets interpreted as limited
    // range by enough decoders that the result is visibly washed out.
    w.flag(true); // video_signal_type_present_flag
    w.bits(5, 3); // video_format: unspecified
    w.flag(true); // video_full_range_flag
    w.flag(true); // colour_description_present_flag
    w.bits(1, 8); // colour_primaries: BT.709
    w.bits(1, 8); // transfer_characteristics: BT.709
    w.bits(1, 8); // matrix_coefficients: BT.709
    w.flag(false); // chroma_loc_info_present_flag
    w.flag(true); // timing_info_present_flag
    w.bits(1, 32); // num_units_in_tick
    w.bits(s.fps * 2, 32); // time_scale
    w.flag(true); // fixed_frame_rate_flag
    w.flag(false); // nal_hrd_parameters_present_flag
    w.flag(false); // vcl_hrd_parameters_present_flag
    w.flag(false); // pic_struct_present_flag
    w.flag(true); // bitstream_restriction_flag
    w.flag(true); // motion_vectors_over_pic_boundaries_flag
    w.ue(0); // max_bytes_per_pic_denom: unspecified
    w.ue(0); // max_bits_per_mb_denom: unspecified
    w.ue(15); // log2_max_mv_length_horizontal
    w.ue(15); // log2_max_mv_length_vertical
    w.ue(0); // max_num_reorder_frames
    w.ue(1); // max_dec_frame_buffering

    w.trailing();
    let mut nal = vec![0x67]; // forbidden_zero=0, nal_ref_idc=3, type=7 (SPS)
    nal.extend_from_slice(&escape_rbsp(&w.finish()));
    nal
}

/// The subset of PPS syntax this encoder ever varies.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pps {
    pub pic_parameter_set_id: u32,
    pub seq_parameter_set_id: u32,
    /// CABAC. Slower to encode on some fixed-function blocks but materially
    /// smaller at the bitrates a desktop stream runs at.
    pub cabac: bool,
    pub init_qp: i32,
    pub deblocking_filter_control_present: bool,
}

impl Default for Pps {
    fn default() -> Self {
        Self { pic_parameter_set_id: 0, seq_parameter_set_id: 0, cabac: true, init_qp: 26, deblocking_filter_control_present: true }
    }
}

/// Write the PPS as a complete NAL unit, same conventions as [`write_sps`].
pub fn write_pps(p: &Pps) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.ue(p.pic_parameter_set_id);
    w.ue(p.seq_parameter_set_id);
    w.flag(p.cabac); // entropy_coding_mode_flag
    w.flag(false); // bottom_field_pic_order_in_frame_present_flag
    w.ue(0); // num_slice_groups_minus1
    w.ue(0); // num_ref_idx_l0_default_active_minus1
    w.ue(0); // num_ref_idx_l1_default_active_minus1
    w.flag(false); // weighted_pred_flag
    w.bits(0, 2); // weighted_bipred_idc
    w.se(p.init_qp - 26); // pic_init_qp_minus26
    w.se(0); // pic_init_qs_minus26
    w.se(0); // chroma_qp_index_offset
    w.flag(p.deblocking_filter_control_present);
    w.flag(false); // constrained_intra_pred_flag
    w.flag(false); // redundant_pic_cnt_present_flag
    w.trailing();
    let mut nal = vec![0x68]; // nal_ref_idc=3, type=8 (PPS)
    nal.extend_from_slice(&escape_rbsp(&w.finish()));
    nal
}

/// Build an `avcC` (AVCDecoderConfigurationRecord) from one SPS and one PPS.
/// This is what `CodecConfig.extradata` carries, and what WebCodecs and
/// MediaCodec both expect for `avc1`.
pub fn avcc(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(sps.len() + pps.len() + 16);
    out.push(1); // configurationVersion
    // Profile, compatibility and level are read back out of the SPS so the
    // record can never disagree with the parameter set it describes.
    out.push(*sps.get(1).unwrap_or(&profile::HIGH));
    out.push(*sps.get(2).unwrap_or(&0));
    out.push(*sps.get(3).unwrap_or(&0));
    out.push(0xFF); // 6 bits reserved + lengthSizeMinusOne = 3 (4-byte lengths)
    out.push(0xE1); // 3 bits reserved + numOfSequenceParameterSets = 1
    out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    out.extend_from_slice(sps);
    out.push(1); // numOfPictureParameterSets
    out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    out.extend_from_slice(pps);
    out
}

/// Split an Annex-B buffer into NAL units, dropping the start codes.
pub fn split_annex_b(buf: &[u8]) -> Vec<&[u8]> {
    let mut out = vec![];
    let mut starts = vec![];
    let mut i = 0;
    while i + 2 < buf.len() {
        if buf[i] == 0 && buf[i + 1] == 0 {
            if buf[i + 2] == 1 {
                starts.push((i, 3));
                i += 3;
                continue;
            }
            if i + 3 < buf.len() && buf[i + 2] == 0 && buf[i + 3] == 1 {
                starts.push((i, 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    for (n, &(pos, len)) in starts.iter().enumerate() {
        let begin = pos + len;
        let end = starts.get(n + 1).map(|&(p, _)| p).unwrap_or(buf.len());
        if begin < end {
            out.push(&buf[begin..end]);
        }
    }
    out
}

/// `nal_unit_type` of a NAL body (the byte after the start code).
pub fn nal_type(nal: &[u8]) -> u8 {
    nal.first().map(|b| b & 0x1F).unwrap_or(0)
}

pub const NAL_SLICE: u8 = 1;
pub const NAL_IDR: u8 = 5;
pub const NAL_SEI: u8 = 6;
pub const NAL_SPS: u8 = 7;
pub const NAL_PPS: u8 = 8;
pub const NAL_AUD: u8 = 9;

/// Convert Annex-B to 4-byte length-prefixed (AVCC) form, dropping parameter
/// sets and access-unit delimiters — those travel out of band in `avcC`, and
/// repeating them in every frame is pure overhead on a link we are trying to
/// keep thin.
pub fn annex_b_to_avcc(buf: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(buf.len());
    for nal in split_annex_b(buf) {
        match nal_type(nal) {
            NAL_SPS | NAL_PPS | NAL_AUD => continue,
            _ => {}
        }
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }
    out
}

/// The lowest level that admits `width`x`height` at `fps`, as a `level_idc`.
///
/// Levels bound macroblocks per second and frame size; picking one too low
/// makes conformant decoders refuse the stream, and picking the maximum makes
/// some hardware allocate for 4K when it is decoding a 720p window.
pub fn level_for(width: u32, height: u32, fps: u32) -> u8 {
    let mbs = width.div_ceil(16) as u64 * height.div_ceil(16) as u64;
    let mbps = mbs * fps.max(1) as u64;
    // (level_idc, max macroblocks/s, max frame size in macroblocks)
    const LEVELS: &[(u8, u64, u64)] = &[
        (30, 40_500, 1_620),
        (31, 108_000, 3_600),
        (32, 216_000, 5_120),
        (40, 245_760, 8_192),
        (42, 522_240, 8_704),
        (50, 589_824, 22_080),
        (51, 983_040, 36_864),
        (52, 2_073_600, 36_864),
        (60, 4_177_920, 139_264),
        (61, 8_355_840, 139_264),
        (62, 16_711_680, 139_264),
    ];
    for &(idc, max_mbps, max_fs) in LEVELS {
        if mbps <= max_mbps && mbs <= max_fs {
            return idc;
        }
    }
    62
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads back what `BitWriter` writes, so the parameter-set tests can
    /// assert on decoded values rather than on byte patterns.
    struct BitReader<'a> {
        buf: &'a [u8],
        pos: usize,
    }

    impl<'a> BitReader<'a> {
        fn new(buf: &'a [u8]) -> Self {
            Self { buf, pos: 0 }
        }
        fn bit(&mut self) -> u32 {
            let byte = self.buf[self.pos / 8];
            let b = (byte >> (7 - (self.pos % 8))) & 1;
            self.pos += 1;
            b as u32
        }
        fn bits(&mut self, n: u8) -> u32 {
            let mut v = 0;
            for _ in 0..n {
                v = (v << 1) | self.bit();
            }
            v
        }
        fn flag(&mut self) -> bool {
            self.bit() == 1
        }
        fn ue(&mut self) -> u32 {
            let mut zeros = 0;
            while self.bit() == 0 {
                zeros += 1;
                assert!(zeros < 32, "runaway exp-golomb");
            }
            let rest = if zeros == 0 { 0 } else { self.bits(zeros) };
            (1 << zeros) - 1 + rest
        }
        fn se(&mut self) -> i32 {
            let k = self.ue();
            if k % 2 == 1 {
                ((k + 1) / 2) as i32
            } else {
                -((k / 2) as i32)
            }
        }
    }

    #[test]
    fn exp_golomb_round_trips() {
        for v in [0u32, 1, 2, 3, 4, 7, 8, 100, 65_535, 1 << 20] {
            let mut w = BitWriter::new();
            w.ue(v);
            w.trailing();
            assert_eq!(BitReader::new(&w.finish()).ue(), v, "ue({v})");
        }
        for v in [0i32, 1, -1, 2, -2, 500, -500, 1 << 16, -(1 << 16)] {
            let mut w = BitWriter::new();
            w.se(v);
            w.trailing();
            assert_eq!(BitReader::new(&w.finish()).se(), v, "se({v})");
        }
    }

    #[test]
    fn exp_golomb_matches_the_spec_table() {
        // H.264 9.1: codeNum 0 => "1", 1 => "010", 2 => "011", 3 => "00100".
        let cases: &[(u32, &[bool])] = &[
            (0, &[true]),
            (1, &[false, true, false]),
            (2, &[false, true, true]),
            (3, &[false, false, true, false, false]),
        ];
        for (v, expect) in cases {
            let mut w = BitWriter::new();
            w.ue(*v);
            let bytes = w.finish();
            let mut r = BitReader::new(&bytes);
            for (i, b) in expect.iter().enumerate() {
                assert_eq!(r.bit() == 1, *b, "ue({v}) bit {i}");
            }
        }
    }

    #[test]
    fn emulation_prevention_round_trips() {
        let cases: &[&[u8]] = &[
            &[],
            &[0x00, 0x00, 0x01],
            &[0x00, 0x00, 0x00, 0x00, 0x03],
            &[0x67, 0x00, 0x00, 0x02, 0xFF],
            &[0x00; 8],
        ];
        for raw in cases {
            let escaped = escape_rbsp(raw);
            assert_eq!(unescape_rbsp(&escaped), *raw, "round trip {raw:02x?}");
            // No start code may survive inside an escaped payload.
            assert!(
                !escaped.windows(3).any(|w| w == [0, 0, 1]),
                "start code inside escaped payload {escaped:02x?}"
            );
        }
    }

    /// Parse back the fields a decoder actually uses, and check the geometry
    /// survives — including the macroblock cropping, which is where an
    /// off-by-one silently produces a stream that is 8 pixels too wide.
    fn parse_sps_geometry(nal: &[u8]) -> (u8, u8, u32, u32, u32) {
        assert_eq!(nal_type(nal), NAL_SPS);
        let rbsp = unescape_rbsp(&nal[1..]);
        let mut r = BitReader::new(&rbsp);
        let profile_idc = r.bits(8) as u8;
        let _constraints = r.bits(8);
        let level_idc = r.bits(8) as u8;
        let _sps_id = r.ue();
        if matches!(profile_idc, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128) {
            assert_eq!(r.ue(), 1, "chroma_format_idc");
            assert_eq!(r.ue(), 0);
            assert_eq!(r.ue(), 0);
            assert!(!r.flag());
            assert!(!r.flag());
        }
        let _log2_max_frame_num_minus4 = r.ue();
        assert_eq!(r.ue(), 2, "pic_order_cnt_type");
        let _max_ref = r.ue();
        assert!(!r.flag(), "gaps_in_frame_num");
        let w_mbs = r.ue() + 1;
        let h_mbs = r.ue() + 1;
        assert!(r.flag(), "frame_mbs_only_flag");
        assert!(r.flag(), "direct_8x8_inference_flag");
        let (mut cl, mut cr, mut ct, mut cb) = (0, 0, 0, 0);
        if r.flag() {
            cl = r.ue();
            cr = r.ue();
            ct = r.ue();
            cb = r.ue();
        }
        // 4:2:0 frame-only: crop units are 2 luma samples in both directions.
        let width = w_mbs * 16 - (cl + cr) * 2;
        let height = h_mbs * 16 - (ct + cb) * 2;

        assert!(r.flag(), "vui_parameters_present_flag");
        assert!(!r.flag()); // aspect_ratio_info
        assert!(!r.flag()); // overscan
        assert!(r.flag(), "video_signal_type_present_flag");
        assert_eq!(r.bits(3), 5, "video_format");
        assert!(r.flag(), "video_full_range_flag");
        assert!(r.flag(), "colour_description_present_flag");
        assert_eq!(r.bits(8), 1, "colour_primaries BT.709");
        assert_eq!(r.bits(8), 1, "transfer_characteristics BT.709");
        assert_eq!(r.bits(8), 1, "matrix_coefficients BT.709");
        assert!(!r.flag()); // chroma_loc
        assert!(r.flag(), "timing_info_present_flag");
        let num_units_in_tick = r.bits(32);
        let time_scale = r.bits(32);
        let fps = time_scale / (2 * num_units_in_tick);
        (profile_idc, level_idc, width, height, fps)
    }

    #[test]
    fn sps_geometry_survives_a_round_trip() {
        // The last two are deliberately not macroblock-aligned: 1080 is 8 short
        // of 68 macroblocks and 1366 is 6 short of 86.
        for &(w, h, fps) in &[(1280u32, 720u32, 60u32), (3840, 2160, 30), (1920, 1080, 60), (1366, 768, 60)] {
            let level = level_for(w, h, fps);
            let sps = Sps::new(w, h, fps, profile::HIGH, level);
            let nal = write_sps(&sps);
            let (profile_idc, level_idc, gw, gh, gfps) = parse_sps_geometry(&nal);
            assert_eq!(profile_idc, profile::HIGH);
            assert_eq!(level_idc, level);
            assert_eq!((gw, gh), (w, h), "{w}x{h}");
            assert_eq!(gfps, fps);
        }
    }

    #[test]
    fn pps_round_trips() {
        let pps = Pps { init_qp: 30, ..Default::default() };
        let nal = write_pps(&pps);
        assert_eq!(nal_type(&nal), NAL_PPS);
        let rbsp = unescape_rbsp(&nal[1..]);
        let mut r = BitReader::new(&rbsp);
        assert_eq!(r.ue(), 0); // pps id
        assert_eq!(r.ue(), 0); // sps id
        assert!(r.flag(), "cabac");
        assert!(!r.flag());
        assert_eq!(r.ue(), 0);
        assert_eq!(r.ue(), 0);
        assert_eq!(r.ue(), 0);
        assert!(!r.flag());
        assert_eq!(r.bits(2), 0);
        assert_eq!(r.se(), 4, "pic_init_qp_minus26 for qp 30");
    }

    #[test]
    fn avcc_describes_its_parameter_sets() {
        let sps = write_sps(&Sps::new(1280, 720, 60, profile::HIGH, 31));
        let pps = write_pps(&Pps::default());
        let rec = avcc(&sps, &pps);
        assert_eq!(rec[0], 1, "configurationVersion");
        assert_eq!(rec[1], sps[1], "profile matches the SPS");
        assert_eq!(rec[3], sps[3], "level matches the SPS");
        assert_eq!(rec[4] & 0x03, 3, "lengthSizeMinusOne");
        assert_eq!(rec[5] & 0x1F, 1, "one SPS");
        let sps_len = u16::from_be_bytes([rec[6], rec[7]]) as usize;
        assert_eq!(&rec[8..8 + sps_len], &sps[..]);
        let p = 8 + sps_len;
        assert_eq!(rec[p], 1, "one PPS");
        let pps_len = u16::from_be_bytes([rec[p + 1], rec[p + 2]]) as usize;
        assert_eq!(&rec[p + 3..p + 3 + pps_len], &pps[..]);
        assert_eq!(rec.len(), p + 3 + pps_len);
    }

    #[test]
    fn annex_b_converts_and_drops_out_of_band_nals() {
        let mut buf = vec![];
        buf.extend_from_slice(&[0, 0, 0, 1, 0x09, 0x10]); // AUD
        buf.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0x00]); // SPS
        buf.extend_from_slice(&[0, 0, 1, 0x68, 0xCE]); // PPS, 3-byte start code
        buf.extend_from_slice(&[0, 0, 0, 1, 0x65, 0xAA, 0xBB, 0xCC]); // IDR slice

        let nals = split_annex_b(&buf);
        assert_eq!(nals.len(), 4);
        assert_eq!(nals.iter().map(|n| nal_type(n)).collect::<Vec<_>>(), vec![NAL_AUD, NAL_SPS, NAL_PPS, NAL_IDR]);

        let avcc = annex_b_to_avcc(&buf);
        assert_eq!(avcc, vec![0, 0, 0, 4, 0x65, 0xAA, 0xBB, 0xCC], "only the slice, 4-byte length prefixed");
    }

    #[test]
    fn levels_rise_with_pixel_rate() {
        assert_eq!(level_for(1280, 720, 30), 31);
        assert_eq!(level_for(1920, 1080, 30), 40);
        assert_eq!(level_for(1920, 1080, 60), 42);
        assert_eq!(level_for(3840, 2160, 60), 52);
        // Monotonic in frame rate at a fixed size.
        let mut last = 0;
        for fps in [15, 30, 60, 120] {
            let l = level_for(1920, 1080, fps);
            assert!(l >= last, "level fell from {last} to {l} at {fps} fps");
            last = l;
        }
    }
}
