//! VideoToolbox H.264 encoder, through its C API.

use super::{avcc_to_annexb, rgba_to_bgra, HwFrame};
use anyhow::{bail, Result};
use std::ffi::c_void;
use std::sync::Mutex;

type CFTypeRef = *const c_void;
type CFAllocatorRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFMutableDictionaryRef = *mut c_void;
type CFStringRef = *const c_void;
type CFNumberRef = *const c_void;
type CFBooleanRef = *const c_void;
type CFArrayRef = *const c_void;
type OSStatus = i32;
type VTCompressionSessionRef = *mut c_void;
type CVPixelBufferRef = *mut c_void;
type CVPixelBufferPoolRef = *mut c_void;
type CMSampleBufferRef = *mut c_void;
type CMBlockBufferRef = *mut c_void;
type CMFormatDescriptionRef = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

const CMTIME_VALID: u32 = 1;
const CMTIME_INVALID: CMTime = CMTime { value: 0, timescale: 0, flags: 0, epoch: 0 };

fn cmtime(value: i64, timescale: i32) -> CMTime {
    CMTime { value, timescale, flags: CMTIME_VALID, epoch: 0 }
}

#[repr(C)]
struct CFDictionaryKeyCallBacks {
    _private: [u8; 0],
}
#[repr(C)]
struct CFDictionaryValueCallBacks {
    _private: [u8; 0],
}

const K_CF_NUMBER_SINT32: isize = 3;
const K_CF_NUMBER_FLOAT64: isize = 6;
const K_CMVIDEO_CODEC_H264: u32 = u32::from_be_bytes(*b"avc1");
const K_CVPIXEL_FORMAT_32BGRA: u32 = u32::from_be_bytes(*b"BGRA");
const K_VT_ENCODE_INFO_FRAME_DROPPED: u32 = 1 << 1;

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFAllocatorDefault: CFAllocatorRef;
    static kCFTypeDictionaryKeyCallBacks: CFDictionaryKeyCallBacks;
    static kCFTypeDictionaryValueCallBacks: CFDictionaryValueCallBacks;
    static kCFBooleanTrue: CFBooleanRef;
    static kCFBooleanFalse: CFBooleanRef;
    fn CFDictionaryCreateMutable(
        alloc: CFAllocatorRef,
        capacity: isize,
        keys: *const CFDictionaryKeyCallBacks,
        values: *const CFDictionaryValueCallBacks,
    ) -> CFMutableDictionaryRef;
    fn CFDictionarySetValue(d: CFMutableDictionaryRef, key: CFTypeRef, value: CFTypeRef);
    fn CFDictionaryGetValue(d: CFDictionaryRef, key: CFTypeRef) -> CFTypeRef;
    fn CFNumberCreate(alloc: CFAllocatorRef, kind: isize, value: *const c_void) -> CFNumberRef;
    fn CFArrayGetCount(a: CFArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(a: CFArrayRef, i: isize) -> CFTypeRef;
    fn CFBooleanGetValue(b: CFBooleanRef) -> u8;
    fn CFRelease(r: CFTypeRef);
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    static kCVPixelBufferPixelFormatTypeKey: CFStringRef;
    static kCVPixelBufferWidthKey: CFStringRef;
    static kCVPixelBufferHeightKey: CFStringRef;
    static kCVPixelBufferIOSurfacePropertiesKey: CFStringRef;
    static kCVImageBufferYCbCrMatrix_ITU_R_601_4: CFStringRef;
    fn CVPixelBufferPoolCreatePixelBuffer(alloc: CFAllocatorRef, pool: CVPixelBufferPoolRef, out: *mut CVPixelBufferRef) -> i32;
    fn CVPixelBufferLockBaseAddress(pb: CVPixelBufferRef, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(pb: CVPixelBufferRef, flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddress(pb: CVPixelBufferRef) -> *mut c_void;
    fn CVPixelBufferGetBytesPerRow(pb: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetHeight(pb: CVPixelBufferRef) -> usize;
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    static kCMSampleAttachmentKey_NotSync: CFStringRef;
    fn CMSampleBufferDataIsReady(sb: CMSampleBufferRef) -> u8;
    fn CMSampleBufferGetDataBuffer(sb: CMSampleBufferRef) -> CMBlockBufferRef;
    fn CMSampleBufferGetFormatDescription(sb: CMSampleBufferRef) -> CMFormatDescriptionRef;
    fn CMSampleBufferGetSampleAttachmentsArray(sb: CMSampleBufferRef, create: u8) -> CFArrayRef;
    fn CMBlockBufferGetDataLength(bb: CMBlockBufferRef) -> usize;
    fn CMBlockBufferCopyDataBytes(bb: CMBlockBufferRef, offset: usize, len: usize, dest: *mut c_void) -> OSStatus;
    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        fd: CMFormatDescriptionRef,
        index: usize,
        ptr: *mut *const u8,
        size: *mut usize,
        count: *mut usize,
        nal_header_len: *mut i32,
    ) -> OSStatus;
}

type OutputCallback = extern "C" fn(refcon: *mut c_void, frame_refcon: *mut c_void, status: OSStatus, flags: u32, sb: CMSampleBufferRef);

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    static kVTVideoEncoderSpecification_EnableLowLatencyRateControl: CFStringRef;
    static kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: CFStringRef;
    static kVTCompressionPropertyKey_RealTime: CFStringRef;
    static kVTCompressionPropertyKey_ProfileLevel: CFStringRef;
    static kVTCompressionPropertyKey_AverageBitRate: CFStringRef;
    static kVTCompressionPropertyKey_ExpectedFrameRate: CFStringRef;
    static kVTCompressionPropertyKey_AllowFrameReordering: CFStringRef;
    static kVTCompressionPropertyKey_MaxKeyFrameInterval: CFStringRef;
    static kVTCompressionPropertyKey_YCbCrMatrix: CFStringRef;
    static kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel: CFStringRef;
    static kVTEncodeFrameOptionKey_ForceKeyFrame: CFStringRef;
    fn VTCompressionSessionCreate(
        alloc: CFAllocatorRef,
        width: i32,
        height: i32,
        codec: u32,
        encoder_spec: CFDictionaryRef,
        source_attrs: CFDictionaryRef,
        compressed_alloc: CFAllocatorRef,
        callback: OutputCallback,
        refcon: *mut c_void,
        out: *mut VTCompressionSessionRef,
    ) -> OSStatus;
    fn VTSessionSetProperty(session: VTCompressionSessionRef, key: CFStringRef, value: CFTypeRef) -> OSStatus;
    fn VTCompressionSessionPrepareToEncodeFrames(session: VTCompressionSessionRef) -> OSStatus;
    fn VTCompressionSessionGetPixelBufferPool(session: VTCompressionSessionRef) -> CVPixelBufferPoolRef;
    fn VTCompressionSessionEncodeFrame(
        session: VTCompressionSessionRef,
        image: CVPixelBufferRef,
        pts: CMTime,
        duration: CMTime,
        frame_props: CFDictionaryRef,
        frame_refcon: *mut c_void,
        info_out: *mut u32,
    ) -> OSStatus;
    fn VTCompressionSessionCompleteFrames(session: VTCompressionSessionRef, until: CMTime) -> OSStatus;
    fn VTCompressionSessionInvalidate(session: VTCompressionSessionRef);
}

/// What the output callback hands back for one frame.
#[derive(Default)]
struct Outbox {
    frames: Vec<Result<Option<HwFrame>>>,
}

extern "C" fn on_output(refcon: *mut c_void, _frame: *mut c_void, status: OSStatus, flags: u32, sb: CMSampleBufferRef) {
    // SAFETY: refcon is the boxed Mutex<Outbox> owned by the encoder, which
    // outlives the session (it is freed only after Invalidate).
    let outbox = unsafe { &*(refcon as *const Mutex<Outbox>) };
    let r = if status != 0 {
        Err(anyhow::anyhow!("VideoToolbox could not encode a frame (error {status})"))
    } else if flags & K_VT_ENCODE_INFO_FRAME_DROPPED != 0 || sb.is_null() {
        Ok(None)
    } else {
        // SAFETY: sb is a valid sample buffer for the duration of the callback.
        unsafe { read_sample(sb) }.map(Some)
    };
    if let Ok(mut o) = outbox.lock() {
        o.frames.push(r);
    }
}

/// Annex-B bytes of a sample buffer, with SPS and PPS before a keyframe.
unsafe fn read_sample(sb: CMSampleBufferRef) -> Result<HwFrame> {
    if CMSampleBufferDataIsReady(sb) == 0 {
        bail!("encoded frame not ready");
    }
    let keyframe = {
        let att = CMSampleBufferGetSampleAttachmentsArray(sb, 0);
        if att.is_null() || CFArrayGetCount(att) == 0 {
            true
        } else {
            let d = CFArrayGetValueAtIndex(att, 0);
            let v = CFDictionaryGetValue(d, kCMSampleAttachmentKey_NotSync);
            v.is_null() || CFBooleanGetValue(v) == 0
        }
    };
    let mut data = Vec::new();
    let fd = CMSampleBufferGetFormatDescription(sb);
    let mut len_size: i32 = 4;
    if !fd.is_null() {
        let mut count = 0usize;
        let st = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fd, 0, std::ptr::null_mut(), std::ptr::null_mut(), &mut count, &mut len_size);
        if st == 0 && keyframe {
            for i in 0..count {
                let (mut p, mut n) = (std::ptr::null(), 0usize);
                if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fd, i, &mut p, &mut n, std::ptr::null_mut(), std::ptr::null_mut()) == 0 && !p.is_null() {
                    data.extend_from_slice(&[0, 0, 0, 1]);
                    data.extend_from_slice(std::slice::from_raw_parts(p, n));
                }
            }
        }
    }
    let bb = CMSampleBufferGetDataBuffer(sb);
    if bb.is_null() {
        bail!("encoded frame has no data");
    }
    let n = CMBlockBufferGetDataLength(bb);
    let mut avcc = vec![0u8; n];
    if CMBlockBufferCopyDataBytes(bb, 0, n, avcc.as_mut_ptr().cast()) != 0 {
        bail!("could not read the encoded frame");
    }
    avcc_to_annexb(&avcc, len_size.clamp(1, 4) as usize, &mut data)?;
    Ok(HwFrame { data, keyframe })
}

pub struct VtEncoder {
    session: VTCompressionSessionRef,
    outbox: *mut Mutex<Outbox>,
    width: u32,
    height: u32,
    fps: u32,
    n: i64,
}

// The session is only used from one thread at a time; VideoToolbox
// sessions may be driven from any thread.
unsafe impl Send for VtEncoder {}

unsafe fn number_i32(v: i32) -> CFNumberRef {
    CFNumberCreate(kCFAllocatorDefault, K_CF_NUMBER_SINT32, (&v as *const i32).cast())
}

unsafe fn number_f64(v: f64) -> CFNumberRef {
    CFNumberCreate(kCFAllocatorDefault, K_CF_NUMBER_FLOAT64, (&v as *const f64).cast())
}

unsafe fn new_dict() -> CFMutableDictionaryRef {
    CFDictionaryCreateMutable(kCFAllocatorDefault, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks)
}

/// Set an owned value (released after).
unsafe fn set_owned(d: CFMutableDictionaryRef, k: CFStringRef, v: CFTypeRef) {
    CFDictionarySetValue(d, k, v);
    CFRelease(v);
}

impl VtEncoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate: u32) -> Result<Self> {
        if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
            bail!("video size must be even and non-zero, got {width}x{height}");
        }
        // SAFETY: plain CoreFoundation / VideoToolbox calls; every object we
        // create is released once VideoToolbox has retained what it keeps.
        unsafe {
            let spec = new_dict();
            CFDictionarySetValue(spec, kVTVideoEncoderSpecification_EnableLowLatencyRateControl, kCFBooleanTrue);
            CFDictionarySetValue(spec, kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder, kCFBooleanTrue);
            let attrs = new_dict();
            set_owned(attrs, kCVPixelBufferPixelFormatTypeKey, number_i32(K_CVPIXEL_FORMAT_32BGRA as i32));
            set_owned(attrs, kCVPixelBufferWidthKey, number_i32(width as i32));
            set_owned(attrs, kCVPixelBufferHeightKey, number_i32(height as i32));
            set_owned(attrs, kCVPixelBufferIOSurfacePropertiesKey, new_dict());

            let outbox = Box::into_raw(Box::new(Mutex::new(Outbox::default())));
            let mut session: VTCompressionSessionRef = std::ptr::null_mut();
            let st = VTCompressionSessionCreate(
                kCFAllocatorDefault,
                width as i32,
                height as i32,
                K_CMVIDEO_CODEC_H264,
                spec,
                attrs,
                std::ptr::null(),
                on_output,
                outbox.cast(),
                &mut session,
            );
            CFRelease(spec);
            CFRelease(attrs);
            if st != 0 || session.is_null() {
                drop(Box::from_raw(outbox));
                bail!("no hardware H.264 encoder (VideoToolbox error {st})");
            }
            let enc = Self { session, outbox, width, height, fps: fps.max(1), n: 0 };
            let set = |k: CFStringRef, v: CFTypeRef| VTSessionSetProperty(session, k, v);
            set(kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
            set(kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
            let st = set(kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel);
            if st != 0 {
                bail!("the hardware encoder refused Constrained Baseline (error {st})");
            }
            // Tether's decoder converts with BT.601, H.264's default.
            set(kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_601_4);
            let n = number_f64(enc.fps as f64);
            set(kVTCompressionPropertyKey_ExpectedFrameRate, n);
            CFRelease(n);
            // Keyframes only when asked for (a viewer lost one, or a stripe
            // starts): they are large.
            let n = number_i32(i32::MAX);
            set(kVTCompressionPropertyKey_MaxKeyFrameInterval, n);
            CFRelease(n);
            let mut enc = enc;
            enc.set_bitrate(bitrate);
            let st = VTCompressionSessionPrepareToEncodeFrames(session);
            if st != 0 {
                bail!("the hardware encoder could not start (error {st})");
            }
            Ok(enc)
        }
    }

    pub fn set_bitrate(&mut self, bps: u32) {
        // SAFETY: setting a property on our live session.
        unsafe {
            let n = number_i32(bps.min(i32::MAX as u32) as i32);
            VTSessionSetProperty(self.session, kVTCompressionPropertyKey_AverageBitRate, n);
            CFRelease(n);
        }
    }

    pub fn encode_rgba(&mut self, rgba: &[u8], keyframe: bool) -> Result<Option<HwFrame>> {
        let (w, h) = (self.width as usize, self.height as usize);
        if rgba.len() != w * h * 4 {
            bail!("frame is {} bytes, expected {}", rgba.len(), w * h * 4);
        }
        // SAFETY: the pixel buffer comes from the session's pool and is
        // written only while locked; the output callback runs before
        // CompleteFrames returns, so the outbox holds this frame's result.
        unsafe {
            let pool = VTCompressionSessionGetPixelBufferPool(self.session);
            if pool.is_null() {
                bail!("the hardware encoder has no buffers");
            }
            let mut pb: CVPixelBufferRef = std::ptr::null_mut();
            let st = CVPixelBufferPoolCreatePixelBuffer(kCFAllocatorDefault, pool, &mut pb);
            if st != 0 || pb.is_null() {
                bail!("could not get a video buffer (error {st})");
            }
            CVPixelBufferLockBaseAddress(pb, 0);
            let stride = CVPixelBufferGetBytesPerRow(pb);
            let rows = CVPixelBufferGetHeight(pb).min(h);
            let base = CVPixelBufferGetBaseAddress(pb) as *mut u8;
            if !base.is_null() && stride >= w * 4 {
                let dst = std::slice::from_raw_parts_mut(base, stride * rows);
                rgba_to_bgra(&rgba[..rows * w * 4], w, rows, dst, stride);
            }
            CVPixelBufferUnlockBaseAddress(pb, 0);

            let props = if keyframe {
                let d = new_dict();
                CFDictionarySetValue(d, kVTEncodeFrameOptionKey_ForceKeyFrame, kCFBooleanTrue);
                d as CFDictionaryRef
            } else {
                std::ptr::null()
            };
            let pts = cmtime(self.n, self.fps as i32);
            self.n += 1;
            let mut info = 0u32;
            let st = VTCompressionSessionEncodeFrame(self.session, pb, pts, cmtime(1, self.fps as i32), props, std::ptr::null_mut(), &mut info);
            if !props.is_null() {
                CFRelease(props);
            }
            CFRelease(pb as CFTypeRef);
            if st != 0 {
                bail!("the hardware encoder failed (error {st})");
            }
            VTCompressionSessionCompleteFrames(self.session, CMTIME_INVALID);
            let mut out = (*self.outbox).lock().map_err(|_| anyhow::anyhow!("encoder output poisoned"))?;
            let mut result = Ok(None);
            for r in out.frames.drain(..) {
                match r {
                    Ok(Some(f)) => {
                        // Normally one frame; join any extras in order.
                        if let Ok(Some(prev)) = &mut result {
                            let prev: &mut HwFrame = prev;
                            prev.data.extend_from_slice(&f.data);
                            prev.keyframe &= f.keyframe;
                        } else if result.is_ok() {
                            result = Ok(Some(f));
                        }
                    }
                    Ok(None) => {}
                    Err(e) => result = Err(e),
                }
            }
            result
        }
    }
}

impl Drop for VtEncoder {
    fn drop(&mut self) {
        // SAFETY: invalidate stops all callbacks before the outbox is freed.
        unsafe {
            VTCompressionSessionInvalidate(self.session);
            CFRelease(self.session as CFTypeRef);
            drop(Box::from_raw(self.outbox));
        }
    }
}
