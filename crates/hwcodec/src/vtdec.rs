//! VideoToolbox H.264 decoder: decodes on the media engine and converts to
//! BGRA on the GPU, so the viewer's CPU only copies pixels.

use super::split_annexb;
use anyhow::{bail, Result};
use std::ffi::c_void;

type CFTypeRef = *const c_void;
type CFAllocatorRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFMutableDictionaryRef = *mut c_void;
type CFStringRef = *const c_void;
type OSStatus = i32;
type SessionRef = *mut c_void;
type FormatRef = *mut c_void;
type BlockRef = *mut c_void;
type SampleRef = *mut c_void;
type ImageRef = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

#[repr(C)]
struct CFDictionaryKeyCallBacks {
    _private: [u8; 0],
}
#[repr(C)]
struct CFDictionaryValueCallBacks {
    _private: [u8; 0],
}

type OutputCallback = extern "C" fn(refcon: *mut c_void, frame: *mut c_void, status: OSStatus, flags: u32, image: ImageRef, pts: CMTime, dur: CMTime);

#[repr(C)]
struct CallbackRecord {
    callback: OutputCallback,
    refcon: *mut c_void,
}

const K_CF_NUMBER_SINT32: isize = 3;
const K_CVPIXEL_FORMAT_32BGRA: u32 = u32::from_be_bytes(*b"BGRA");

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFAllocatorDefault: CFAllocatorRef;
    static kCFAllocatorNull: CFAllocatorRef;
    static kCFTypeDictionaryKeyCallBacks: CFDictionaryKeyCallBacks;
    static kCFTypeDictionaryValueCallBacks: CFDictionaryValueCallBacks;
    fn CFDictionaryCreateMutable(a: CFAllocatorRef, cap: isize, k: *const CFDictionaryKeyCallBacks, v: *const CFDictionaryValueCallBacks) -> CFMutableDictionaryRef;
    fn CFDictionarySetValue(d: CFMutableDictionaryRef, k: CFTypeRef, v: CFTypeRef);
    fn CFNumberCreate(a: CFAllocatorRef, kind: isize, v: *const c_void) -> CFTypeRef;
    fn CFRelease(r: CFTypeRef);
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    static kCVPixelBufferPixelFormatTypeKey: CFStringRef;
    static kCVPixelBufferIOSurfacePropertiesKey: CFStringRef;
    fn CVPixelBufferLockBaseAddress(pb: ImageRef, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(pb: ImageRef, flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddress(pb: ImageRef) -> *mut c_void;
    fn CVPixelBufferGetBytesPerRow(pb: ImageRef) -> usize;
    fn CVPixelBufferGetWidth(pb: ImageRef) -> usize;
    fn CVPixelBufferGetHeight(pb: ImageRef) -> usize;
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
        a: CFAllocatorRef,
        count: usize,
        ptrs: *const *const u8,
        sizes: *const usize,
        nal_len: i32,
        out: *mut FormatRef,
    ) -> OSStatus;
    fn CMBlockBufferCreateWithMemoryBlock(
        a: CFAllocatorRef,
        mem: *mut c_void,
        len: usize,
        block_alloc: CFAllocatorRef,
        custom: *const c_void,
        offset: usize,
        data_len: usize,
        flags: u32,
        out: *mut BlockRef,
    ) -> OSStatus;
    fn CMSampleBufferCreateReady(
        a: CFAllocatorRef,
        data: BlockRef,
        fd: FormatRef,
        num_samples: isize,
        num_timing: isize,
        timing: *const c_void,
        num_sizes: isize,
        sizes: *const usize,
        out: *mut SampleRef,
    ) -> OSStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    fn VTDecompressionSessionCreate(
        a: CFAllocatorRef,
        fd: FormatRef,
        decoder_spec: CFDictionaryRef,
        dest_attrs: CFDictionaryRef,
        callback: *const CallbackRecord,
        out: *mut SessionRef,
    ) -> OSStatus;
    fn VTDecompressionSessionDecodeFrame(s: SessionRef, sample: SampleRef, flags: u32, frame_refcon: *mut c_void, info_out: *mut u32) -> OSStatus;
    fn VTDecompressionSessionInvalidate(s: SessionRef);
}

/// Where the callback copies a decoded picture.
struct Target {
    out: *mut u8,
    len: usize,
    width: usize,
    height: usize,
    wrote: bool,
    status: OSStatus,
}

extern "C" fn on_output(_refcon: *mut c_void, frame: *mut c_void, status: OSStatus, _flags: u32, image: ImageRef, _pts: CMTime, _dur: CMTime) {
    // SAFETY: `frame` is the Target passed to DecodeFrame, which (decoding
    // synchronously) outlives this call; the image is valid for its duration.
    unsafe {
        let t = &mut *(frame as *mut Target);
        t.status = status;
        if status != 0 || image.is_null() {
            return;
        }
        if CVPixelBufferGetWidth(image) != t.width || CVPixelBufferGetHeight(image) != t.height {
            t.status = -1;
            return;
        }
        CVPixelBufferLockBaseAddress(image, 1);
        let base = CVPixelBufferGetBaseAddress(image) as *const u8;
        let stride = CVPixelBufferGetBytesPerRow(image);
        if !base.is_null() && t.len >= t.width * t.height * 4 {
            let out = std::slice::from_raw_parts_mut(t.out, t.len);
            for y in 0..t.height {
                let src = std::slice::from_raw_parts(base.add(y * stride), t.width * 4);
                let dst = &mut out[y * t.width * 4..(y + 1) * t.width * 4];
                for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 255;
                }
            }
            t.wrote = true;
        }
        CVPixelBufferUnlockBaseAddress(image, 1);
    }
}

pub struct VtDecoder {
    session: SessionRef,
    format: FormatRef,
    params: (Vec<u8>, Vec<u8>),
}

unsafe impl Send for VtDecoder {}

impl VtDecoder {
    pub fn new() -> Self {
        Self { session: std::ptr::null_mut(), format: std::ptr::null_mut(), params: (Vec::new(), Vec::new()) }
    }

    fn reset(&mut self) {
        // SAFETY: releasing what we created.
        unsafe {
            if !self.session.is_null() {
                VTDecompressionSessionInvalidate(self.session);
                CFRelease(self.session as CFTypeRef);
            }
            if !self.format.is_null() {
                CFRelease(self.format as CFTypeRef);
            }
        }
        self.session = std::ptr::null_mut();
        self.format = std::ptr::null_mut();
    }

    unsafe fn start(&mut self, sps: &[u8], pps: &[u8]) -> Result<()> {
        self.reset();
        let ptrs = [sps.as_ptr(), pps.as_ptr()];
        let sizes = [sps.len(), pps.len()];
        let mut fd: FormatRef = std::ptr::null_mut();
        let st = CMVideoFormatDescriptionCreateFromH264ParameterSets(kCFAllocatorDefault, 2, ptrs.as_ptr(), sizes.as_ptr(), 4, &mut fd);
        if st != 0 || fd.is_null() {
            bail!("bad H.264 parameter sets (error {st})");
        }
        self.format = fd;
        let attrs = CFDictionaryCreateMutable(kCFAllocatorDefault, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
        let fmt = K_CVPIXEL_FORMAT_32BGRA as i32;
        let n = CFNumberCreate(kCFAllocatorDefault, K_CF_NUMBER_SINT32, (&fmt as *const i32).cast());
        CFDictionarySetValue(attrs, kCVPixelBufferPixelFormatTypeKey, n);
        CFRelease(n);
        let io = CFDictionaryCreateMutable(kCFAllocatorDefault, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
        CFDictionarySetValue(attrs, kCVPixelBufferIOSurfacePropertiesKey, io as CFTypeRef);
        CFRelease(io as CFTypeRef);
        let rec = CallbackRecord { callback: on_output, refcon: std::ptr::null_mut() };
        let mut s: SessionRef = std::ptr::null_mut();
        let st = VTDecompressionSessionCreate(kCFAllocatorDefault, fd, std::ptr::null(), attrs as CFDictionaryRef, &rec, &mut s);
        CFRelease(attrs as CFTypeRef);
        if st != 0 || s.is_null() {
            bail!("no hardware H.264 decoder (VideoToolbox error {st})");
        }
        self.session = s;
        self.params = (sps.to_vec(), pps.to_vec());
        Ok(())
    }

    /// Decode Annex-B `data` into `out` (`width × height` RGBA). Returns
    /// whether a picture was written (false before the first keyframe).
    pub fn decode_into(&mut self, data: &[u8], width: u32, height: u32, out: &mut [u8]) -> Result<bool> {
        let units = split_annexb(data);
        let sps = units.iter().find(|u| !u.is_empty() && u[0] & 0x1f == 7);
        let pps = units.iter().find(|u| !u.is_empty() && u[0] & 0x1f == 8);
        // SAFETY: CoreMedia / VideoToolbox calls on buffers that outlive
        // them; the block buffer copies nothing (kCFAllocatorNull), and the
        // decode is synchronous, so `avcc` and `target` live long enough.
        unsafe {
            if let (Some(sps), Some(pps)) = (sps, pps) {
                if self.session.is_null() || (self.params.0.as_slice(), self.params.1.as_slice()) != (*sps, *pps) {
                    self.start(sps, pps)?;
                }
            }
            if self.session.is_null() {
                return Ok(false);
            }
            let mut avcc = Vec::with_capacity(data.len());
            for u in &units {
                if u.is_empty() || matches!(u[0] & 0x1f, 7 | 8 | 9) {
                    continue;
                }
                avcc.extend_from_slice(&(u.len() as u32).to_be_bytes());
                avcc.extend_from_slice(u);
            }
            if avcc.is_empty() {
                return Ok(false);
            }
            let mut bb: BlockRef = std::ptr::null_mut();
            let st = CMBlockBufferCreateWithMemoryBlock(kCFAllocatorDefault, avcc.as_mut_ptr().cast(), avcc.len(), kCFAllocatorNull, std::ptr::null(), 0, avcc.len(), 0, &mut bb);
            if st != 0 {
                bail!("could not wrap the frame (error {st})");
            }
            let size = avcc.len();
            let mut sb: SampleRef = std::ptr::null_mut();
            let st = CMSampleBufferCreateReady(kCFAllocatorDefault, bb, self.format, 1, 0, std::ptr::null(), 1, &size, &mut sb);
            CFRelease(bb as CFTypeRef);
            if st != 0 {
                bail!("could not wrap the frame (error {st})");
            }
            let mut target = Target { out: out.as_mut_ptr(), len: out.len(), width: width as usize, height: height as usize, wrote: false, status: 0 };
            let mut info = 0u32;
            let st = VTDecompressionSessionDecodeFrame(self.session, sb, 0, (&mut target as *mut Target).cast(), &mut info);
            CFRelease(sb as CFTypeRef);
            if st != 0 || target.status != 0 {
                bail!("hardware decoder failed (error {})", if st != 0 { st } else { target.status });
            }
            Ok(target.wrote)
        }
    }
}

impl Drop for VtDecoder {
    fn drop(&mut self) {
        self.reset();
    }
}
