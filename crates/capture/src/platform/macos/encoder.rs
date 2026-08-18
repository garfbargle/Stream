//! VideoToolbox H.264 hardware encoder.
//!
//! * Zero-copy: encodes the `CVPixelBuffer` handed over by ScreenCaptureKit.
//! * Realtime mode, no frame reordering, no periodic keyframes (the repair
//!   policy in `stream-video` decides when a keyframe is worth its cost).
//! * Output is AVCC (4-byte length-prefixed NALs) with an `avcC` record as
//!   `CodecConfig.extradata` — what WebCodecs and MediaCodec both want.
//!
//! The encoder is driven synchronously: `encode()` submits one frame and
//! completes it before returning, so the caller owns pacing and the pipeline
//! keeps exactly one frame in flight. The cost is that encode latency shows up
//! as caller latency (measured and reported as `host encode ms`), which is the
//! honest place for it.

use objc2_core_foundation::{CFDictionary, CFRetained, CFString};
use objc2_core_media::{kCMVideoCodecType_H264, CMSampleBuffer, CMTime, CMTimeFlags};
use objc2_core_video::CVImageBuffer;
use objc2_video_toolbox::{VTCompressionSession, VTEncodeInfoFlags};
use parking_lot::Mutex;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::Instant;
use stream_protocol::codec::VideoCodec;
use stream_protocol::video::CodecConfig;
use stream_protocol::{EventId, FrameId};
use stream_video::{CaptureFrame, EncodedFrame, Encoder, EncoderSettings, VideoError};

pub fn new_encoder(settings: EncoderSettings) -> stream_video::Result<Box<dyn Encoder>> {
    if settings.codec != VideoCodec::H264 {
        return Err(VideoError::Unsupported("only H.264 is implemented on macOS today"));
    }
    Ok(Box::new(VtEncoder::new(settings)?))
}

/// Output of one encode, collected by the VT callback.
#[derive(Default)]
struct Collected {
    data: Option<Vec<u8>>,
    keyframe: bool,
    /// avcC record, extracted from the first sample's format description.
    avcc: Option<Vec<u8>>,
    error: Option<String>,
}

/// Shared with the VideoToolbox output callback. Allocated before the session
/// so its address can serve as the callback's `ref_con`.
struct Inner {
    collected: Mutex<Collected>,
}
// SAFETY: the only shared state is behind a Mutex.
unsafe impl Send for Inner {}
unsafe impl Sync for Inner {}

/// A compression session plus the callback state it points at. The session
/// holds a strong `Arc<Inner>` (as a raw pointer); `Drop` reclaims it after
/// invalidating the session, so no callback can outlive the allocation.
struct Session {
    session: CFRetained<VTCompressionSession>,
    inner: Arc<Inner>,
    ref_con: *const Inner,
}
// SAFETY: VTCompressionSession is thread-safe for encode/property calls.
unsafe impl Send for Session {}
unsafe impl Sync for Session {}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: invalidate first so no further callbacks can fire, then
        // reclaim the strong reference we handed to VideoToolbox.
        unsafe {
            let _ = self.session.complete_frames(CMTime { value: 0, timescale: 0, flags: CMTimeFlags(0), epoch: 0 });
            VTCompressionSessionInvalidate(CFRetained::as_ptr(&self.session).as_ptr() as *mut c_void);
            drop(Arc::from_raw(self.ref_con));
        }
    }
}

pub struct VtEncoder {
    session: Session,
    settings: EncoderSettings,
    config: Option<CodecConfig>,
    frame_index: i64,
}

impl VtEncoder {
    fn new(settings: EncoderSettings) -> stream_video::Result<Self> {
        let session = create_session(&settings)?;
        configure_session(&session.session, &settings)?;
        Ok(Self { session, settings, config: None, frame_index: 0 })
    }
}

/// The VT output callback: runs on VideoToolbox's thread, fills `Collected`.
unsafe extern "C-unwind" fn output_callback(
    output_ref_con: *mut c_void,
    _source_frame_ref_con: *mut c_void,
    status: i32,
    _flags: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    if output_ref_con.is_null() {
        return;
    }
    // SAFETY: ref_con is the Arc<Inner> pointer we passed to create(); the
    // session (and thus this pointer) outlives every callback because we
    // complete frames before dropping the encoder.
    let inner = unsafe { &*(output_ref_con as *const Inner) };
    let mut g = inner.collected.lock();
    if status != 0 {
        g.error = Some(format!("VideoToolbox encode status {status}"));
        return;
    }
    if sample.is_null() {
        return; // frame dropped by the encoder
    }
    // SAFETY: non-null sample buffer owned by VideoToolbox for the callback.
    let sample_ref: &CMSampleBuffer = unsafe { &*sample };
    g.keyframe = is_keyframe(sample_ref);
    if g.avcc.is_none() {
        g.avcc = extract_avcc(sample_ref);
    }
    match copy_sample_data(sample_ref) {
        Some(d) => g.data = Some(d),
        None => g.error = Some("could not read encoded sample".into()),
    }
}

impl Encoder for VtEncoder {
    fn reconfigure(&mut self, settings: EncoderSettings) -> stream_video::Result<()> {
        if settings.width != self.settings.width || settings.height != self.settings.height || settings.codec != self.settings.codec {
            // Resolution change: VT sessions are fixed-size, so rebuild.
            let session = create_session(&settings)?;
            configure_session(&session.session, &settings)?;
            self.session = session;
            self.settings = settings;
            self.config = None;
            return Ok(());
        }
        if settings.bitrate_bps != self.settings.bitrate_bps || settings.fps != self.settings.fps {
            set_rate(&self.session.session, &settings)?;
            self.settings = settings;
        }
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
        let t0 = Instant::now();
        let pixel_buffer_ptr = match &frame {
            CaptureFrame::Native(s) => s.as_ptr(),
            CaptureFrame::Raw { width, height, bgra } => {
                // Software path for tests and non-SCK sources.
                return self.encode_raw(*width, *height, bgra.clone(), frame_id, echo, capture_ts_us, force_keyframe, t0);
            }
        };

        {
            let mut g = self.session.inner.collected.lock();
            *g = Collected { avcc: g.avcc.take(), ..Default::default() };
        }

        self.frame_index += 1;
        let pts = CMTime { value: self.frame_index, timescale: 90_000, flags: CMTimeFlags::Valid, epoch: 0 };
        let duration = CMTime { value: 90_000 / self.settings.fps.max(1) as i64, timescale: 90_000, flags: CMTimeFlags::Valid, epoch: 0 };
        let props = force_keyframe.then(force_keyframe_dict);
        let props_ref = props.as_ref().map(|(d, _)| unsafe { &*(d.0 as *const CFDictionary) });

        // SAFETY: pixel_buffer_ptr is a retained CVPixelBuffer owned by the
        // caller's CaptureFrame for the duration of this call.
        let image: &CVImageBuffer = unsafe { &*(pixel_buffer_ptr as *const CVImageBuffer) };
        let status = unsafe {
            self.session.session.encode_frame(
                image,
                pts,
                duration,
                props_ref,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if status != 0 {
            return Err(VideoError::Encoder(format!("VTCompressionSessionEncodeFrame: {status}")));
        }
        // SAFETY: completes any frames pending for this session.
        let status = unsafe { self.session.session.complete_frames(pts) };
        if status != 0 {
            return Err(VideoError::Encoder(format!("VTCompressionSessionCompleteFrames: {status}")));
        }
        drop(frame); // release the pixel buffer as soon as the encoder is done

        self.take_result(frame_id, echo, capture_ts_us, t0)
    }

    fn config(&self) -> Option<CodecConfig> {
        self.config.clone()
    }
}

impl VtEncoder {
    fn take_result(&mut self, frame_id: FrameId, echo: EventId, capture_ts_us: u32, t0: Instant) -> stream_video::Result<Option<EncodedFrame>> {
        let mut g = self.session.inner.collected.lock();
        if let Some(e) = g.error.take() {
            return Err(VideoError::Encoder(e));
        }
        if self.config.is_none() {
            if let Some(avcc) = g.avcc.clone() {
                self.config = Some(CodecConfig {
                    codec: VideoCodec::H264,
                    width: self.settings.width,
                    height: self.settings.height,
                    extradata: avcc,
                    fps_target: self.settings.fps,
                    annex_b: false,
                });
            }
        }
        let Some(data) = g.data.take() else { return Ok(None) };
        let keyframe = g.keyframe;
        Ok(Some(EncodedFrame {
            frame_id,
            keyframe,
            // Every frame is a reference in baseline VT output; nothing is
            // safely droppable, so the client must repair rather than skip.
            discardable: false,
            echo,
            capture_ts_us,
            width: self.settings.width,
            height: self.settings.height,
            data: bytes::Bytes::from(data),
            encode_us: t0.elapsed().as_micros() as u32,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_raw(
        &mut self,
        width: u32,
        height: u32,
        bgra: bytes::Bytes,
        frame_id: FrameId,
        echo: EventId,
        capture_ts_us: u32,
        force_keyframe: bool,
        t0: Instant,
    ) -> stream_video::Result<Option<EncodedFrame>> {
        let pb = create_pixel_buffer(width, height, &bgra)?;
        {
            let mut g = self.session.inner.collected.lock();
            *g = Collected { avcc: g.avcc.take(), ..Default::default() };
        }
        self.frame_index += 1;
        let pts = CMTime { value: self.frame_index, timescale: 90_000, flags: CMTimeFlags::Valid, epoch: 0 };
        let duration = CMTime { value: 90_000 / self.settings.fps.max(1) as i64, timescale: 90_000, flags: CMTimeFlags::Valid, epoch: 0 };
        let props = force_keyframe.then(force_keyframe_dict);
        let props_ref = props.as_ref().map(|(d, _)| unsafe { &*(d.0 as *const CFDictionary) });
        // SAFETY: pb is a live CVPixelBuffer we just created and still own.
        let image: &CVImageBuffer = unsafe { &*(pb as *const CVImageBuffer) };
        let status = unsafe {
            self.session
                .session
                .encode_frame(image, pts, duration, props_ref, std::ptr::null_mut(), std::ptr::null_mut())
        };
        let complete = unsafe { self.session.session.complete_frames(pts) };
        // SAFETY: we own the only reference created above.
        unsafe { cf_release(pb as *mut c_void) };
        if status != 0 || complete != 0 {
            return Err(VideoError::Encoder(format!("VT encode raw: {status}/{complete}")));
        }
        self.take_result(frame_id, echo, capture_ts_us, t0)
    }
}

// ---------------------------------------------------------------- session setup

fn create_session(settings: &EncoderSettings) -> stream_video::Result<Session> {
    // The callback state must exist before the session, because VideoToolbox
    // wants the `ref_con` up front. We hand it a strong Arc reference as a raw
    // pointer and reclaim it in `Session::drop` after invalidation.
    let inner = Arc::new(Inner { collected: Mutex::new(Collected::default()) });
    let ref_con = Arc::into_raw(inner.clone());

    let mut out: *mut VTCompressionSession = std::ptr::null_mut();
    // Require hardware: a silent software 4K fallback would blow the latency
    // budget, which the design forbids.
    let (spec, _spec_key) = hardware_encoder_spec();
    // SAFETY: all pointers are valid; `ref_con` outlives the session.
    let status = unsafe {
        VTCompressionSession::create(
            None,
            settings.width as i32,
            settings.height as i32,
            kCMVideoCodecType_H264,
            (!spec.0.is_null()).then(|| &*(spec.0 as *const CFDictionary)),
            None,
            None,
            Some(output_callback),
            ref_con as *mut c_void,
            NonNull::new(&mut out).expect("stack pointer"),
        )
    };
    if status != 0 || out.is_null() {
        // SAFETY: the session never took ownership; reclaim immediately.
        unsafe { drop(Arc::from_raw(ref_con)) };
        return Err(VideoError::Encoder(format!("VTCompressionSessionCreate failed: {status}")));
    }
    // SAFETY: VT returned a +1 reference.
    let session = unsafe { CFRetained::from_raw(NonNull::new(out).expect("checked non-null")) };
    Ok(Session { session, inner, ref_con })
}

fn configure_session(session: &VTCompressionSession, settings: &EncoderSettings) -> stream_video::Result<()> {
    set_bool(session, "RealTime", true)?;
    set_bool(session, "AllowFrameReordering", false)?;
    set_string(session, "ProfileLevel", "H264_High_AutoLevel")?;
    // No periodic keyframes: recovery is driven by the repair policy.
    set_i32(session, "MaxKeyFrameInterval", i32::MAX)?;
    set_i32(session, "MaxKeyFrameIntervalDuration", i32::MAX)?;
    set_rate(session, settings)?;
    Ok(())
}

fn set_rate(session: &VTCompressionSession, settings: &EncoderSettings) -> stream_video::Result<()> {
    set_i32(session, "AverageBitRate", settings.bitrate_bps.min(i32::MAX as u64) as i32)?;
    set_i32(session, "ExpectedFrameRate", settings.fps as i32)?;
    Ok(())
}

// ---------------------------------------------------------------- CF helpers
//
// VideoToolbox's property API is CoreFoundation-typed. The objc2 wrappers add
// little here (every value is immediately erased to `CFTypeRef`), so these
// helpers speak the C ABI directly and keep ownership explicit.

fn cf(s: &str) -> CFRetained<CFString> {
    CFString::from_str(s)
}

fn cf_ptr(s: &CFRetained<CFString>) -> *const c_void {
    CFRetained::as_ptr(s).as_ptr() as *const c_void
}

/// A CF object we own and must release.
struct OwnedCf(*const c_void);
impl Drop for OwnedCf {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: we hold the only reference created below.
            unsafe { CFRelease(self.0 as *mut c_void) };
        }
    }
}

fn cf_number_i32(v: i32) -> OwnedCf {
    // kCFNumberSInt32Type = 3
    // SAFETY: value pointer matches the declared type.
    OwnedCf(unsafe { CFNumberCreate(std::ptr::null(), 3, &v as *const i32 as *const c_void) })
}

fn cf_bool(v: bool) -> *const c_void {
    // SAFETY: the boolean singletons are immortal.
    unsafe {
        if v {
            kCFBooleanTrue
        } else {
            kCFBooleanFalse
        }
    }
}

/// One-entry dictionary; VideoToolbox never needs more here.
fn cf_dict1(key: *const c_void, value: *const c_void) -> OwnedCf {
    // SAFETY: single-element parallel arrays of valid CF objects.
    unsafe {
        let keys = [key];
        let values = [value];
        OwnedCf(CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            1,
            &kCFTypeDictionaryKeyCallBacks as *const _ as *const c_void,
            &kCFTypeDictionaryValueCallBacks as *const _ as *const c_void,
        ))
    }
}

fn hardware_encoder_spec() -> (OwnedCf, CFRetained<CFString>) {
    let key = cf("EnableHardwareAcceleratedVideoEncoder");
    let dict = cf_dict1(cf_ptr(&key), cf_bool(true));
    (dict, key)
}

fn force_keyframe_dict() -> (OwnedCf, CFRetained<CFString>) {
    let key = cf("ForceKeyFrame");
    let dict = cf_dict1(cf_ptr(&key), cf_bool(true));
    (dict, key)
}

fn set_property(session: &VTCompressionSession, key: &str, value: *const c_void) -> stream_video::Result<()> {
    let k = cf(key);
    // SAFETY: session and key are valid for the call; value is a valid CF object.
    let status = unsafe { VTSessionSetProperty(session as *const VTCompressionSession as *mut c_void, cf_ptr(&k), value) };
    if status != 0 {
        return Err(VideoError::Encoder(format!("VTSessionSetProperty({key}) failed: {status}")));
    }
    Ok(())
}

fn set_bool(session: &VTCompressionSession, key: &str, v: bool) -> stream_video::Result<()> {
    set_property(session, key, cf_bool(v))
}

fn set_i32(session: &VTCompressionSession, key: &str, v: i32) -> stream_video::Result<()> {
    let n = cf_number_i32(v);
    set_property(session, key, n.0)
}

fn set_string(session: &VTCompressionSession, key: &str, v: &str) -> stream_video::Result<()> {
    let s = cf(v);
    set_property(session, key, cf_ptr(&s))
}

// ---------------------------------------------------------------- sample parsing

fn is_keyframe(sample: &CMSampleBuffer) -> bool {
    // A sync sample has no `NotSync` attachment.
    // SAFETY: attachments array may be absent, which we treat as "keyframe".
    unsafe {
        let Some(arr) = sample.sample_attachments_array(false) else { return true };
        if arr.is_empty() {
            return true;
        }
        let dict: *const c_void = objc2::msg_send![&*arr, objectAtIndex: 0usize];
        if dict.is_null() {
            return true;
        }
        let key = cf("NotSync");
        let value = CFDictionaryGetValue(dict, CFRetained::as_ptr(&key).as_ptr() as *const c_void);
        if value.is_null() {
            return true;
        }
        !CFBooleanGetValue(value)
    }
}

/// Build an `avcC` record from the sample's H.264 parameter sets.
fn extract_avcc(sample: &CMSampleBuffer) -> Option<Vec<u8>> {
    // SAFETY: format description belongs to the sample buffer for this call.
    unsafe {
        let fd = CMSampleBufferGetFormatDescription(sample as *const CMSampleBuffer as *const c_void);
        if fd.is_null() {
            return None;
        }
        let mut sps: *const u8 = std::ptr::null();
        let mut sps_len: usize = 0;
        let mut count: usize = 0;
        let mut nal_len: i32 = 0;
        if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fd, 0, &mut sps, &mut sps_len, &mut count, &mut nal_len) != 0 {
            return None;
        }
        let mut pps: *const u8 = std::ptr::null();
        let mut pps_len: usize = 0;
        if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fd, 1, &mut pps, &mut pps_len, std::ptr::null_mut(), std::ptr::null_mut()) != 0 {
            return None;
        }
        if sps.is_null() || pps.is_null() || sps_len < 4 {
            return None;
        }
        let sps = std::slice::from_raw_parts(sps, sps_len);
        let pps = std::slice::from_raw_parts(pps, pps_len);
        let mut out = Vec::with_capacity(11 + sps_len + pps_len);
        out.push(1); // configurationVersion
        out.push(sps[1]); // AVCProfileIndication
        out.push(sps[2]); // profile_compatibility
        out.push(sps[3]); // AVCLevelIndication
        out.push(0xFC | ((nal_len as u8).saturating_sub(1) & 0x03)); // lengthSizeMinusOne
        out.push(0xE0 | 1); // numOfSequenceParameterSets
        out.extend_from_slice(&(sps_len as u16).to_be_bytes());
        out.extend_from_slice(sps);
        out.push(1); // numOfPictureParameterSets
        out.extend_from_slice(&(pps_len as u16).to_be_bytes());
        out.extend_from_slice(pps);
        Some(out)
    }
}

/// Copy the encoded bytes out of the sample's block buffer (AVCC as produced).
fn copy_sample_data(sample: &CMSampleBuffer) -> Option<Vec<u8>> {
    // SAFETY: the block buffer is valid for the callback's duration; we copy
    // rather than retain so the encoder can recycle it immediately.
    unsafe {
        let bb = CMSampleBufferGetDataBuffer(sample as *const CMSampleBuffer as *const c_void);
        if bb.is_null() {
            return None;
        }
        let len = CMBlockBufferGetDataLength(bb);
        if len == 0 {
            return None;
        }
        let mut out = vec![0u8; len];
        if CMBlockBufferCopyDataBytes(bb, 0, len, out.as_mut_ptr() as *mut c_void) != 0 {
            return None;
        }
        Some(out)
    }
}

fn create_pixel_buffer(width: u32, height: u32, bgra: &[u8]) -> stream_video::Result<*mut c_void> {
    let mut pb: *mut c_void = std::ptr::null_mut();
    // kCVPixelFormatType_32BGRA
    const BGRA: u32 = u32::from_be_bytes(*b"BGRA");
    // SAFETY: creating an owned pixel buffer and filling its base address.
    unsafe {
        let status = CVPixelBufferCreate(std::ptr::null(), width as usize, height as usize, BGRA, std::ptr::null(), &mut pb);
        if status != 0 || pb.is_null() {
            return Err(VideoError::Encoder(format!("CVPixelBufferCreate: {status}")));
        }
        CVPixelBufferLockBaseAddress(pb, 0);
        let base = CVPixelBufferGetBaseAddress(pb) as *mut u8;
        let stride = CVPixelBufferGetBytesPerRow(pb);
        let row = (width as usize) * 4;
        for y in 0..height as usize {
            let src = y * row;
            if src + row <= bgra.len() {
                std::ptr::copy_nonoverlapping(bgra.as_ptr().add(src), base.add(y * stride), row);
            }
        }
        CVPixelBufferUnlockBaseAddress(pb, 0);
    }
    Ok(pb)
}

// C entry points not exposed (or not conveniently typed) by the objc2 crates.
extern "C" {
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    static kCFBooleanTrue: *const c_void;
    static kCFBooleanFalse: *const c_void;
    fn CFNumberCreate(allocator: *const c_void, the_type: isize, value_ptr: *const c_void) -> *const c_void;
    fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        num_values: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> *const c_void;
    fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
    fn CFBooleanGetValue(b: *const c_void) -> bool;
    fn CFRelease(cf: *mut c_void);
    fn VTSessionSetProperty(session: *mut c_void, key: *const c_void, value: *const c_void) -> i32;
    fn VTCompressionSessionInvalidate(session: *mut c_void);
    fn CMSampleBufferGetFormatDescription(sample: *const c_void) -> *const c_void;
    fn CMSampleBufferGetDataBuffer(sample: *const c_void) -> *const c_void;
    fn CMBlockBufferGetDataLength(bb: *const c_void) -> usize;
    fn CMBlockBufferCopyDataBytes(bb: *const c_void, offset: usize, length: usize, dest: *mut c_void) -> i32;
    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        fd: *const c_void,
        index: usize,
        out_ptr: *mut *const u8,
        out_size: *mut usize,
        out_count: *mut usize,
        out_nal_length: *mut i32,
    ) -> i32;
    fn CVPixelBufferCreate(
        allocator: *const c_void,
        width: usize,
        height: usize,
        pixel_format: u32,
        attrs: *const c_void,
        out: *mut *mut c_void,
    ) -> i32;
    fn CVPixelBufferLockBaseAddress(pb: *mut c_void, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(pb: *mut c_void, flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddress(pb: *mut c_void) -> *mut c_void;
    fn CVPixelBufferGetBytesPerRow(pb: *mut c_void) -> usize;
}

unsafe fn cf_release(p: *mut c_void) {
    CFRelease(p)
}
