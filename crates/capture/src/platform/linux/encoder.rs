//! VA-API H.264 hardware encoder.
//!
//! The shape mirrors the macOS VideoToolbox encoder: one frame in flight,
//! encoded synchronously so the cost lands where it can be measured
//! (`host encode ms`) instead of hiding in a queue, no periodic keyframes
//! (`stream-video`'s repair policy decides), and AVCC output with an `avcC`
//! record as `CodecConfig.extradata`.
//!
//! Two things differ from macOS, both forced by what libva gives us:
//!
//! * **We write the parameter sets ourselves.** VA-API drivers emit slices
//!   only unless the caller supplies packed headers, so the SPS and PPS come
//!   from `stream_video::h264`. Everything we put in `VAEncSequenceParameterBufferH264`
//!   therefore has to agree with that SPS exactly — `pic_order_cnt_type`,
//!   `log2_max_frame_num_minus4`, the macroblock cropping. `seq_param()` and
//!   `Sps::new` are meant to be read side by side.
//! * **The encoder owns a thread.** `cros_libva`'s handles are `Rc`-based and
//!   not `Send`, but `Encoder` is. So the VA objects live on one thread and
//!   this type is a handle that blocks on it — which is the same
//!   one-frame-in-flight behaviour, just made explicit.
//!
//! Colour conversion (BGRA → NV12) happens on the CPU in
//! `stream_video::convert`, because the libva bindings expose no
//! video-processing entry point to do it on the GPU. It is the one per-pixel
//! cost in the pipeline and it is counted in `encode_us`.

use std::rc::Rc;
use std::sync::mpsc;
use std::time::Instant;

use cros_libva::{
    BufferType, Config, Context, Display, EncMiscParameter, EncMiscParameterFrameRate,
    EncMiscParameterHRD, EncMiscParameterRateControl, EncPictureParameter, EncSequenceParameter, EncSliceParameter,
    H264EncPicFields, H264EncSeqFields, Image, Picture, PictureH264, RcFlags, Surface, UsageHint,
};
use stream_protocol::codec::VideoCodec;
use stream_protocol::video::CodecConfig;
use stream_protocol::{EventId, FrameId};
use stream_video::{h264, CaptureFrame, EncodedFrame, Encoder, EncoderSettings, VideoError};

/// ABI constants from `va.h` that bindgen does not surface as plain consts.
mod va {
    /// `VA_RT_FORMAT_YUV420`
    pub const RT_FORMAT_YUV420: u32 = 0x0000_0001;
    /// `VA_FOURCC_NV12`
    pub const FOURCC_NV12: u32 = u32::from_le_bytes(*b"NV12");
    /// `VA_RC_CBR`
    pub const RC_CBR: u32 = 0x0000_0002;
    /// `VA_PICTURE_H264_SHORT_TERM_REFERENCE`
    pub const PIC_SHORT_TERM_REF: u32 = 0x0000_0008;
    /// `VA_INVALID_ID`
    pub const INVALID_ID: u32 = 0xffff_ffff;
    /// `VA_INVALID_SURFACE`
    pub const INVALID_SURFACE: u32 = 0xffff_ffff;
}

/// Slice types, H.264 table 7-6.
const SLICE_TYPE_P: u8 = 0;
const SLICE_TYPE_I: u8 = 2;

pub fn new_encoder(settings: EncoderSettings) -> stream_video::Result<Box<dyn Encoder>> {
    if settings.codec != VideoCodec::H264 {
        return Err(VideoError::Unsupported("only H.264 is implemented on Linux today"));
    }
    Ok(Box::new(VaEncoder::spawn(settings)?))
}

enum Job {
    Encode {
        frame: CaptureFrame,
        frame_id: FrameId,
        echo: EventId,
        capture_ts_us: u32,
        force_keyframe: bool,
        reply: mpsc::Sender<stream_video::Result<Option<EncodedFrame>>>,
    },
    Reconfigure {
        settings: EncoderSettings,
        reply: mpsc::Sender<stream_video::Result<CodecConfig>>,
    },
}

/// `Send` handle to the VA-API encoder thread.
pub struct VaEncoder {
    tx: Option<mpsc::Sender<Job>>,
    join: Option<std::thread::JoinHandle<()>>,
    config: CodecConfig,
}

impl VaEncoder {
    fn spawn(settings: EncoderSettings) -> stream_video::Result<Self> {
        let (tx, rx) = mpsc::channel::<Job>();
        let (ready_tx, ready_rx) = mpsc::channel::<stream_video::Result<CodecConfig>>();
        let join = std::thread::Builder::new()
            .name("stream-vaapi".into())
            .spawn(move || {
                let mut enc = match Inner::new(settings) {
                    Ok(e) => {
                        let _ = ready_tx.send(Ok(e.codec_config()));
                        e
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                while let Ok(job) = rx.recv() {
                    match job {
                        Job::Encode { frame, frame_id, echo, capture_ts_us, force_keyframe, reply } => {
                            let r = enc.encode(frame, frame_id, echo, capture_ts_us, force_keyframe);
                            let _ = reply.send(r);
                        }
                        Job::Reconfigure { settings, reply } => {
                            let r = enc.reconfigure(settings).map(|_| enc.codec_config());
                            let _ = reply.send(r);
                        }
                    }
                }
            })
            .map_err(|e| VideoError::Encoder(e.to_string()))?;

        let config = ready_rx
            .recv()
            .map_err(|_| VideoError::Encoder("VA-API encoder thread died during init".into()))??;
        Ok(Self { tx: Some(tx), join: Some(join), config })
    }

    fn send(&self, job: Job) -> stream_video::Result<()> {
        self.tx
            .as_ref()
            .ok_or_else(|| VideoError::Encoder("encoder is shut down".into()))?
            .send(job)
            .map_err(|_| VideoError::Encoder("VA-API encoder thread died".into()))
    }
}

impl Drop for VaEncoder {
    fn drop(&mut self) {
        self.tx = None;
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Encoder for VaEncoder {
    fn reconfigure(&mut self, settings: EncoderSettings) -> stream_video::Result<()> {
        let (reply, rx) = mpsc::channel();
        self.send(Job::Reconfigure { settings, reply })?;
        self.config = rx.recv().map_err(|_| VideoError::Encoder("VA-API encoder thread died".into()))??;
        Ok(())
    }

    fn encode(
        &mut self,
        frame: CaptureFrame,
        frame_id: FrameId,
        echo: EventId,
        capture_ts_us: u32,
        force_keyframe: bool,
    ) -> stream_video::Result<Option<EncodedFrame>> {
        let (reply, rx) = mpsc::channel();
        self.send(Job::Encode { frame, frame_id, echo, capture_ts_us, force_keyframe, reply })?;
        rx.recv().map_err(|_| VideoError::Encoder("VA-API encoder thread died".into()))?
    }

    fn config(&self) -> Option<CodecConfig> {
        Some(self.config.clone())
    }
}

/// Everything that must stay on the VA-API thread.
struct Inner {
    /// Kept so the VA display outlives the context and surfaces even if they
    /// are rebuilt; every VA object also holds its own reference.
    _display: Rc<Display>,
    context: Rc<Context>,
    _config: Config,
    /// NV12 surface we upload the captured frame into; the encoder reads it.
    input: Surface<()>,
    /// Reconstructed surfaces, used round-robin: one holds the reference the
    /// next frame predicts from, the other receives this frame.
    recon: Vec<Surface<()>>,
    settings: EncoderSettings,
    sps: Vec<u8>,
    pps: Vec<u8>,
    /// Coded size, macroblock-aligned.
    coded_w: u32,
    coded_h: u32,
    /// `frame_num`, reset at every IDR.
    frame_num: u16,
    /// Alternates between IDRs so a decoder can tell two IDRs apart.
    idr_pic_id: u16,
    /// Index into `recon` for the frame being encoded.
    slot: usize,
    /// False until the first frame has been encoded, which forces an IDR.
    started: bool,
}

impl Inner {
    fn new(settings: EncoderSettings) -> stream_video::Result<Self> {
        let display = Display::open().ok_or_else(|| {
            VideoError::Encoder("no VA-API display (install the driver for this GPU and check /dev/dri)".into())
        })?;

        let (w, h) = (settings.width as u32, settings.height as u32);
        let (coded_w, coded_h) = (w.div_ceil(16) * 16, h.div_ceil(16) * 16);

        // Constrained rate control: CBR is what a live stream wants, because
        // the link budget is fixed and a VBR spike is a dropped frame.
        let attrs = vec![cros_libva::VAConfigAttrib {
            type_: cros_libva::VAConfigAttribType::VAConfigAttribRateControl,
            value: va::RC_CBR,
        }];
        let profile = cros_libva::VAProfile::VAProfileH264High;
        let entrypoint = cros_libva::VAEntrypoint::VAEntrypointEncSlice;
        let config = display.create_config(attrs, profile, entrypoint).map_err(|e| {
            VideoError::Encoder(format!("no H.264 hardware encode entrypoint on this GPU: {e}"))
        })?;

        let mut surfaces = display
            .create_surfaces(
                va::RT_FORMAT_YUV420,
                Some(va::FOURCC_NV12),
                coded_w,
                coded_h,
                Some(UsageHint::USAGE_HINT_ENCODER),
                vec![(), (), ()],
            )
            .map_err(|e| VideoError::Encoder(format!("vaCreateSurfaces: {e}")))?;
        let input = surfaces.remove(0);
        let recon = surfaces;

        let context = display
            .create_context(&config, coded_w, coded_h, Some(&recon), true)
            .map_err(|e| VideoError::Encoder(format!("vaCreateContext: {e}")))?;

        let mut this = Self {
            _display: display,
            context,
            _config: config,
            input,
            recon,
            settings,
            sps: vec![],
            pps: vec![],
            coded_w,
            coded_h,
            frame_num: 0,
            idr_pic_id: 0,
            slot: 0,
            started: false,
        };
        this.rebuild_parameter_sets();
        Ok(this)
    }

    /// The SPS and PPS this stream is coded against. Kept in one place so the
    /// bitstream we advertise and the parameters we hand the driver cannot
    /// drift apart.
    fn rebuild_parameter_sets(&mut self) {
        let (w, h, fps) = (self.settings.width as u32, self.settings.height as u32, self.settings.fps as u32);
        let level = h264::level_for(w, h, fps);
        let sps = h264::Sps::new(w, h, fps, h264::profile::HIGH, level);
        self.sps = h264::write_sps(&sps);
        self.pps = h264::write_pps(&h264::Pps::default());
    }

    fn codec_config(&self) -> CodecConfig {
        CodecConfig {
            codec: VideoCodec::H264,
            width: self.settings.width,
            height: self.settings.height,
            extradata: h264::avcc(&self.sps, &self.pps),
            fps_target: self.settings.fps,
            // Length-prefixed, matching macOS and what WebCodecs/MediaCodec want.
            annex_b: false,
        }
    }

    fn reconfigure(&mut self, settings: EncoderSettings) -> stream_video::Result<()> {
        if settings.codec != VideoCodec::H264 {
            return Err(VideoError::Unsupported("only H.264 is implemented on Linux today"));
        }
        if settings.width != self.settings.width || settings.height != self.settings.height {
            // A VA context is fixed-size, so a resolution change rebuilds
            // everything and the next frame is necessarily an IDR.
            let rebuilt = Inner::new(settings)?;
            *self = rebuilt;
            return Ok(());
        }
        // Bitrate and frame rate live-apply through misc parameter buffers on
        // the next frame; only the VUI timing in the SPS has to be rewritten.
        let refresh_sps = settings.fps != self.settings.fps;
        self.settings = settings;
        if refresh_sps {
            self.rebuild_parameter_sets();
            // A new SPS means the client needs a fresh IDR to apply it.
            self.started = false;
        }
        Ok(())
    }

    /// `VAEncSequenceParameterBufferH264`, matching `h264::Sps` field for field.
    fn seq_param(&self) -> EncSequenceParameter {
        let (w, h) = (self.settings.width as u32, self.settings.height as u32);
        let sps = h264::Sps::new(w, h, self.settings.fps as u32, h264::profile::HIGH, h264::level_for(w, h, self.settings.fps as u32));
        let (crop_r, crop_b) = sps.crop();
        let seq_fields = H264EncSeqFields::new(
            1, // chroma_format_idc: 4:2:0
            1, // frame_mbs_only_flag
            0, // mb_adaptive_frame_field_flag
            0, // seq_scaling_matrix_present_flag
            1, // direct_8x8_inference_flag
            sps.log2_max_frame_num_minus4,
            2, // pic_order_cnt_type: display order == decode order
            0, // log2_max_pic_order_cnt_lsb_minus4 (unused at type 2)
            0, // delta_pic_order_always_zero_flag
        );
        let crop = (crop_r != 0 || crop_b != 0)
            .then(|| cros_libva::H264EncFrameCropOffsets::new(0, crop_r, 0, crop_b));
        EncSequenceParameter::H264(cros_libva::EncSequenceParameterBufferH264::new(
            0,               // seq_parameter_set_id
            sps.level_idc,   // level_idc
            0,               // intra_period: the repair policy owns keyframes, not a timer
            0,               // intra_idr_period
            1,               // ip_period: I and P only, never a B frame
            self.settings.bitrate_bps.min(u32::MAX as u64) as u32,
            sps.max_num_ref_frames,
            sps.width_mbs as u16,
            sps.height_mbs as u16,
            &seq_fields,
            0, // bit_depth_luma_minus8
            0, // bit_depth_chroma_minus8
            0, // num_ref_frames_in_pic_order_cnt_cycle
            0, // offset_for_non_ref_pic
            0, // offset_for_top_to_bottom_field
            [0; 256],
            crop,
            None, // VUI: ours lives in the SPS we write by hand
            0,    // aspect_ratio_idc
            0,
            0,
            1,                             // num_units_in_tick
            self.settings.fps as u32 * 2,  // time_scale
        ))
    }

    /// Rate control, frame rate and HRD, pushed every frame so the adaptive
    /// controller's changes take effect on the very next picture.
    fn misc_params(&self) -> Vec<EncMiscParameter> {
        let bps = self.settings.bitrate_bps.min(u32::MAX as u64) as u32;
        vec![
            EncMiscParameter::RateControl(EncMiscParameterRateControl::new(
                bps,
                100, // target_percentage: CBR
                // A one-frame rate window. A longer window smooths bitrate at
                // the cost of letting a burst sit in the pipe, which is the
                // opposite of what a latency-first stream wants.
                (1000 / self.settings.fps.max(1) as u32).max(1),
                0,  // initial_qp: let the driver choose
                10, // min_qp: floor quality so a static desktop does not go soft
                0,  // basic_unit_size
                RcFlags::default(),
                0, // icq_quality_factor
                51, // max_qp
                0,  // quality_factor
                0,  // target_frame_size
            )),
            EncMiscParameter::FrameRate(EncMiscParameterFrameRate::new(self.settings.fps.max(1) as u32, 0)),
            EncMiscParameter::HRD(EncMiscParameterHRD::new(
                // Keep the coded picture buffer to roughly one frame: a large
                // CPB is exactly the buffering we are trying not to have.
                bps / self.settings.fps.max(1) as u32,
                bps / self.settings.fps.max(1) as u32 * 2,
            )),
        ]
    }

    fn encode(
        &mut self,
        frame: CaptureFrame,
        frame_id: FrameId,
        echo: EventId,
        capture_ts_us: u32,
        force_keyframe: bool,
    ) -> stream_video::Result<Option<EncodedFrame>> {
        let started = Instant::now();
        self.upload(&frame)?;

        let keyframe = force_keyframe || !self.started;
        if keyframe {
            self.frame_num = 0;
            self.idr_pic_id ^= 1;
        }

        let coded_size = (self.coded_w as usize * self.coded_h as usize * 3 / 2).max(1 << 20);
        let coded = self
            .context
            .create_enc_coded(coded_size)
            .map_err(|e| VideoError::Encoder(format!("coded buffer: {e}")))?;

        let recon_id = self.recon[self.slot].id();
        let ref_id = if keyframe { va::INVALID_SURFACE } else { self.recon[1 - self.slot].id() };
        // With pic_order_cnt_type 2 the POC is implied, but the driver still
        // reads these fields, and 2*frame_num is the value that type implies.
        let poc = 2 * self.frame_num as i32;

        let curr_pic = PictureH264::new(recon_id, self.frame_num as u32, va::PIC_SHORT_TERM_REF, poc, poc);
        let mut reference_frames: [PictureH264; 16] =
            std::array::from_fn(|_| PictureH264::new(va::INVALID_SURFACE, 0, 0, 0, 0));
        if !keyframe {
            reference_frames[0] =
                PictureH264::new(ref_id, self.frame_num.wrapping_sub(1) as u32, va::PIC_SHORT_TERM_REF, poc - 2, poc - 2);
        }

        let pic_fields = H264EncPicFields::new(
            keyframe as u32, // idr_pic_flag
            1,               // reference_pic_flag: every frame is a reference
            1,               // entropy_coding_mode_flag: CABAC, matching the PPS
            0,               // weighted_pred_flag
            0,               // weighted_bipred_idc
            0,               // constrained_intra_pred_flag
            1,               // transform_8x8_mode_flag: High profile
            1,               // deblocking_filter_control_present_flag, matching the PPS
            0,               // redundant_pic_cnt_present_flag
            0,               // pic_order_present_flag
            0,               // pic_scaling_matrix_present_flag
        );
        let pic_param = EncPictureParameter::H264(cros_libva::EncPictureParameterBufferH264::new(
            curr_pic,
            reference_frames,
            coded.id(),
            0, // pic_parameter_set_id
            0, // seq_parameter_set_id
            1, // last_picture: this is the only picture in the access unit
            self.frame_num,
            h264::Pps::default().init_qp as u8,
            0, // num_ref_idx_l0_active_minus1
            0, // num_ref_idx_l1_active_minus1
            0, // chroma_qp_index_offset
            0, // second_chroma_qp_index_offset
            &pic_fields,
        ));

        let mb_total = (self.coded_w / 16) * (self.coded_h / 16);
        let mut ref_list_0: [PictureH264; 32] =
            std::array::from_fn(|_| PictureH264::new(va::INVALID_SURFACE, 0, 0, 0, 0));
        if !keyframe {
            ref_list_0[0] =
                PictureH264::new(ref_id, self.frame_num.wrapping_sub(1) as u32, va::PIC_SHORT_TERM_REF, poc - 2, poc - 2);
        }
        let slice_param = EncSliceParameter::H264(cros_libva::EncSliceParameterBufferH264::new(
            0, // macroblock_address
            mb_total,
            va::INVALID_ID, // macroblock_info
            if keyframe { SLICE_TYPE_I } else { SLICE_TYPE_P },
            0, // pic_parameter_set_id
            self.idr_pic_id,
            0, // pic_order_cnt_lsb (unused at pic_order_cnt_type 2)
            0, // delta_pic_order_cnt_bottom
            [0, 0],
            0, // direct_spatial_mv_pred_flag
            0, // num_ref_idx_active_override_flag
            0, // num_ref_idx_l0_active_minus1
            0, // num_ref_idx_l1_active_minus1
            ref_list_0,
            std::array::from_fn(|_| PictureH264::new(va::INVALID_SURFACE, 0, 0, 0, 0)),
            0, // luma_log2_weight_denom
            0, // chroma_log2_weight_denom
            0,
            [0; 32],
            [0; 32],
            0,
            [[0; 2]; 32],
            [[0; 2]; 32],
            0,
            [0; 32],
            [0; 32],
            0,
            [[0; 2]; 32],
            [[0; 2]; 32],
            0, // cabac_init_idc
            0, // slice_qp_delta: rate control owns QP
            0, // disable_deblocking_filter_idc: filter on
            0,
            0,
        ));

        // vaBeginPicture takes the *source* surface; the reconstructed surface
        // is named by `curr_pic`. Getting these the wrong way round produces a
        // stream that decodes to garbage rather than an error, so it is worth
        // saying out loud.
        let mut picture = Picture::new(frame_id.0 as u64, Rc::clone(&self.context), &self.input);
        if keyframe {
            picture.add_buffer(
                self.context
                    .create_buffer(BufferType::EncSequenceParameter(self.seq_param()))
                    .map_err(|e| VideoError::Encoder(format!("seq param: {e}")))?,
            );
        }
        for misc in self.misc_params() {
            picture.add_buffer(
                self.context
                    .create_buffer(BufferType::EncMiscParameter(misc))
                    .map_err(|e| VideoError::Encoder(format!("misc param: {e}")))?,
            );
        }
        picture.add_buffer(
            self.context
                .create_buffer(BufferType::EncPictureParameter(pic_param))
                .map_err(|e| VideoError::Encoder(format!("pic param: {e}")))?,
        );
        picture.add_buffer(
            self.context
                .create_buffer(BufferType::EncSliceParameter(slice_param))
                .map_err(|e| VideoError::Encoder(format!("slice param: {e}")))?,
        );

        let picture = picture
            .begin::<()>()
            .map_err(|e| VideoError::Encoder(format!("vaBeginPicture: {e}")))?
            .render()
            .map_err(|e| VideoError::Encoder(format!("vaRenderPicture: {e}")))?
            .end()
            .map_err(|e| VideoError::Encoder(format!("vaEndPicture: {e}")))?;
        let _picture = picture.sync::<()>().map_err(|(e, _)| VideoError::Encoder(format!("vaSyncSurface: {e}")))?;

        let annex_b = {
            let mapped = cros_libva::MappedCodedBuffer::new(&coded)
                .map_err(|e| VideoError::Encoder(format!("map coded buffer: {e}")))?;
            let mut out = Vec::new();
            for seg in mapped.iter() {
                out.extend_from_slice(seg.buf);
            }
            out
        };
        if annex_b.is_empty() {
            return Ok(None);
        }
        let data = h264::annex_b_to_avcc(&annex_b);

        self.started = true;
        self.frame_num = self.frame_num.wrapping_add(1) & ((1 << (self.sps_log2_max_frame_num())) - 1);
        self.slot = 1 - self.slot;

        Ok(Some(EncodedFrame {
            frame_id,
            keyframe,
            // Every frame is a reference here, so nothing may be discarded.
            discardable: false,
            echo,
            capture_ts_us,
            width: self.settings.width,
            height: self.settings.height,
            data: bytes::Bytes::from(data),
            encode_us: started.elapsed().as_micros().min(u32::MAX as u128) as u32,
        }))
    }

    fn sps_log2_max_frame_num(&self) -> u32 {
        h264::Sps::new(
            self.settings.width as u32,
            self.settings.height as u32,
            self.settings.fps as u32,
            h264::profile::HIGH,
            0,
        )
        .log2_max_frame_num_minus4
            + 4
    }

    /// BGRA → NV12, straight into the input surface's memory.
    fn upload(&mut self, frame: &CaptureFrame) -> stream_video::Result<()> {
        let CaptureFrame::Raw { width, height, bgra } = frame else {
            return Err(VideoError::Unsupported(
                "the Linux capture path delivers shared-memory frames; native surfaces are not imported yet",
            ));
        };
        let (w, h) = (*width as usize, *height as usize);
        if w == 0 || h == 0 {
            return Ok(());
        }
        let src_stride = w * 4;

        let mut image = Image::derive_from(&self.input, (self.coded_w, self.coded_h))
            .map_err(|e| VideoError::Encoder(format!("vaDeriveImage: {e}")))?;
        let (y_stride, uv_stride, y_off, uv_off) = {
            let va = image.image();
            (
                va.pitches[0] as usize,
                va.pitches[1] as usize,
                va.offsets[0] as usize,
                va.offsets[1] as usize,
            )
        };
        let planes = image.as_mut();
        if uv_off < y_off || planes.len() < uv_off {
            return Err(VideoError::Encoder("unexpected NV12 plane layout".into()));
        }
        let (y_plane, uv_plane) = planes.split_at_mut(uv_off);
        let y_plane = &mut y_plane[y_off..];

        let rows = h.min(self.coded_h as usize);
        let cols = w.min(self.coded_w as usize);
        stream_video::convert::bgra_to_nv12(bgra, src_stride, cols, rows, y_plane, y_stride, uv_plane, uv_stride);
        Ok(())
    }
}
