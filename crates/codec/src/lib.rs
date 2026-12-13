//! H.264 video for remote desktop.
//!
//! v1 uses OpenH264 (software, built from source) on both ends, so the same
//! code runs on Windows, macOS and Linux. Hardware encoders (Media
//! Foundation, VideoToolbox) can implement [`VideoEncoder`] later.

use anyhow::{bail, Result};
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;

/// A tightly packed RGBA8 image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl RgbaImage {
    pub fn new(width: u32, height: u32) -> Self {
        Self { width, height, data: vec![0; (width * height * 4) as usize] }
    }
}

/// Largest size that fits in `max_w × max_h` keeping aspect ratio, never
/// upscaling, with even dimensions (required by 4:2:0 video).
pub fn fit_size(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let scale = (max_w as f64 / w as f64).min(max_h as f64 / h as f64).min(1.0);
    let ow = ((w as f64 * scale) as u32).max(2) & !1;
    let oh = ((h as f64 * scale) as u32).max(2) & !1;
    (ow, oh)
}

/// Resizes images with a proper filter: area averaging when shrinking
/// (keeps small text readable, unlike dropping pixels) and bilinear when
/// enlarging. Keep one per video stream; it reuses its buffers.
pub struct Scaler {
    resizer: fast_image_resize::Resizer,
}

impl Default for Scaler {
    fn default() -> Self {
        Self { resizer: fast_image_resize::Resizer::new() }
    }
}

impl Scaler {
    /// Resize `src` into `dst`, which must be `w × h` RGBA.
    pub fn resize_into(&mut self, src: &RgbaImage, dst: &mut [u8], w: u32, h: u32) -> Result<()> {
        use fast_image_resize::{images::Image, images::ImageRef, FilterType, PixelType, ResizeAlg, ResizeOptions};
        if (src.width, src.height) == (w, h) {
            dst.copy_from_slice(&src.data);
            return Ok(());
        }
        let shrinking = w < src.width || h < src.height;
        let filter = if shrinking { FilterType::Box } else { FilterType::Bilinear };
        let opts = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(filter)).use_alpha(false);
        let from = ImageRef::new(src.width, src.height, &src.data, PixelType::U8x4)?;
        let mut to = Image::from_slice_u8(w, h, dst, PixelType::U8x4)?;
        self.resizer.resize(&from, &mut to, &opts)?;
        Ok(())
    }

    pub fn resize(&mut self, src: &RgbaImage, w: u32, h: u32) -> RgbaImage {
        let mut out = RgbaImage::new(w, h);
        if self.resize_into(src, &mut out.data, w, h).is_err() {
            // Only fails on size/alignment mismatches, which the types rule out.
            out.data.fill(0);
        }
        out
    }
}

/// Resize with a filter (see [`Scaler`]); for repeated use keep a `Scaler`.
pub fn resize(src: &RgbaImage, w: u32, h: u32) -> RgbaImage {
    if src.width == w && src.height == h {
        return src.clone();
    }
    Scaler::default().resize(src, w, h)
}

/// Peak signal-to-noise ratio between two same-sized images, in dB (higher
/// is closer; above ~40 dB differences are hard to see).
pub fn psnr(a: &RgbaImage, b: &RgbaImage) -> f64 {
    assert_eq!((a.width, a.height), (b.width, b.height));
    let mut sum = 0f64;
    let mut n = 0u64;
    for (pa, pb) in a.data.chunks_exact(4).zip(b.data.chunks_exact(4)) {
        for c in 0..3 {
            let d = pa[c] as f64 - pb[c] as f64;
            sum += d * d;
        }
        n += 3;
    }
    let mse = sum / n as f64;
    if mse == 0.0 {
        return 99.0;
    }
    10.0 * (255.0f64 * 255.0 / mse).log10()
}

/// BT.601 limited-range colour conversion, the same in both directions
/// (H.264's default when a stream doesn't say otherwise).
mod color {
    /// A 4:2:0 frame: full-size Y, then quarter-size U and V.
    pub struct I420 {
        pub width: usize,
        pub height: usize,
        pub data: Vec<u8>,
    }

    impl I420 {
        pub fn new(width: usize, height: usize) -> Self {
            Self { width, height, data: vec![0; width * height * 3 / 2] }
        }

        /// Fill from RGBA. Colour is averaged over each 2×2 block. Bands of
        /// rows are converted on several threads.
        pub fn read_rgba(&mut self, rgba: &[u8], threads: usize) {
            let (w, h) = (self.width, self.height);
            let (y_buf, uv) = self.data.split_at_mut(w * h);
            let (u_buf, v_buf) = uv.split_at_mut(w * h / 4);
            // Rows per band: even, so each band owns whole chroma rows.
            let band = (h / 2).div_ceil(threads.max(1)) * 2;
            if threads <= 1 {
                rgba_band_to_i420(rgba, y_buf, u_buf, v_buf, w);
                return;
            }
            std::thread::scope(|sc| {
                let bands = rgba
                    .chunks(band * w * 4)
                    .zip(y_buf.chunks_mut(band * w))
                    .zip(u_buf.chunks_mut(band / 2 * (w / 2)))
                    .zip(v_buf.chunks_mut(band / 2 * (w / 2)));
                for (((src, y), u), v) in bands {
                    sc.spawn(move || rgba_band_to_i420(src, y, u, v, w));
                }
            });
        }
    }

    /// Two rows at a time: luma for each pixel, chroma from each 2×2 block.
    fn rgba_band_to_i420(src: &[u8], y: &mut [u8], u: &mut [u8], v: &mut [u8], w: usize) {
        let luma = |p: &[u8]| (((66 * p[0] as i32 + 129 * p[1] as i32 + 25 * p[2] as i32 + 128) >> 8) + 16) as u8;
        for (((rows, yrows), urow), vrow) in src.chunks_exact(w * 8).zip(y.chunks_exact_mut(w * 2)).zip(u.chunks_exact_mut(w / 2)).zip(v.chunks_exact_mut(w / 2)) {
            let (top, bottom) = rows.split_at(w * 4);
            let (ytop, ybottom) = yrows.split_at_mut(w);
            for (((t, b), (yt, yb)), (cu, cv)) in top
                .chunks_exact(8)
                .zip(bottom.chunks_exact(8))
                .zip(ytop.chunks_exact_mut(2).zip(ybottom.chunks_exact_mut(2)))
                .zip(urow.iter_mut().zip(vrow.iter_mut()))
            {
                yt[0] = luma(&t[0..4]);
                yt[1] = luma(&t[4..8]);
                yb[0] = luma(&b[0..4]);
                yb[1] = luma(&b[4..8]);
                let r = t[0] as i32 + t[4] as i32 + b[0] as i32 + b[4] as i32;
                let g = t[1] as i32 + t[5] as i32 + b[1] as i32 + b[5] as i32;
                let bl = t[2] as i32 + t[6] as i32 + b[2] as i32 + b[6] as i32;
                // Sums of four pixels: divide by 4 inside the shift (>> 10).
                *cu = (((-38 * r - 74 * g + 112 * bl + 512) >> 10) + 128).clamp(0, 255) as u8;
                *cv = (((112 * r - 94 * g - 18 * bl + 512) >> 10) + 128).clamp(0, 255) as u8;
            }
        }
    }

    impl I420 {
        pub fn planes(&self) -> (&[u8], &[u8], &[u8]) {
            let n = self.width * self.height;
            (&self.data[..n], &self.data[n..n + n / 4], &self.data[n + n / 4..])
        }
    }

    impl openh264::formats::YUVSource for I420 {
        fn dimensions(&self) -> (usize, usize) {
            (self.width, self.height)
        }
        fn strides(&self) -> (usize, usize, usize) {
            (self.width, self.width / 2, self.width / 2)
        }
        fn y(&self) -> &[u8] {
            &self.data[..self.width * self.height]
        }
        fn u(&self) -> &[u8] {
            let n = self.width * self.height;
            &self.data[n..n + n / 4]
        }
        fn v(&self) -> &[u8] {
            let n = self.width * self.height;
            &self.data[n + n / 4..]
        }
    }

    /// Convert decoded planes to RGBA, bands of rows on several threads.
    pub fn to_rgba(src: &impl openh264::formats::YUVSource, out: &mut [u8], threads: usize) {
        let (w, h) = src.dimensions();
        let strides = src.strides();
        let planes = (src.y(), src.u(), src.v());
        let band = (h / 2).div_ceil(threads.max(1)).max(1) * 2;
        if threads <= 1 {
            band_to_rgba(planes, strides, w, 0, out);
            return;
        }
        std::thread::scope(|sc| {
            for (i, rows) in out.chunks_mut(band * w * 4).enumerate() {
                sc.spawn(move || band_to_rgba(planes, strides, w, i * band, rows));
            }
        });
    }

    fn band_to_rgba((yp, up, vp): (&[u8], &[u8], &[u8]), (sy, su, sv): (usize, usize, usize), w: usize, first_row: usize, out: &mut [u8]) {
        for (r, orow) in out.chunks_exact_mut(w * 4).enumerate() {
            let row = first_row + r;
            let yrow = &yp[row * sy..][..w];
            let urow = &up[row / 2 * su..][..w.div_ceil(2)];
            let vrow = &vp[row / 2 * sv..][..w.div_ceil(2)];
            for (col, o) in orow.chunks_exact_mut(4).enumerate() {
                let c = (yrow[col] as i32 - 16) * 298;
                let d = urow[col / 2] as i32 - 128;
                let e = vrow[col / 2] as i32 - 128;
                o[0] = ((c + 409 * e + 128) >> 8).clamp(0, 255) as u8;
                o[1] = ((c - 100 * d - 208 * e + 128) >> 8).clamp(0, 255) as u8;
                o[2] = ((c + 516 * d + 128) >> 8).clamp(0, 255) as u8;
                o[3] = 255;
            }
        }
    }
}

/// How many threads to split work on a `pixels`-sized frame across: about
/// one per megapixel, up to 4 (or the cores there are).
fn threads_for(pixels: usize) -> usize {
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    (pixels / 900_000 + 1).min(4).min(cores).max(1)
}

pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub keyframe: bool,
}

pub trait VideoEncoder: Send {
    /// Encode one frame. The image must match the size given at creation.
    fn encode(&mut self, img: &RgbaImage) -> Result<Option<EncodedFrame>>;
    fn request_keyframe(&mut self);
    fn set_bitrate(&mut self, bps: u32);
    fn size(&self) -> (u32, u32);
}

pub trait VideoDecoder: Send {
    /// Decode one frame (Annex-B NAL units). Returns `None` while the decoder
    /// needs more data, e.g. before the first keyframe.
    fn decode(&mut self, data: &[u8]) -> Result<Option<RgbaImage>>;
}

/// Quantizer range. Left unset, OpenH264's screen-content mode clamps it to
/// 26–35, so no amount of bitrate can make text sharper than QP 26; with
/// this range the bitrate decides.
const MIN_QP: i32 = 10;
const MAX_QP: i32 = 42;

/// OpenH264's encoder through its C interface (the safe wrapper hides the
/// quantizer range and re-initialises on every bitrate change).
struct RawEncoder {
    ptr: *mut sys::ISVCEncoder,
    api: sys::source::APILoader,
    info: Box<sys::SFrameBSInfo>,
}

// The encoder is only ever used from one thread at a time.
unsafe impl Send for RawEncoder {}

use openh264_sys2 as sys;

/// Call a method on the encoder's C++ vtable.
macro_rules! vcall {
    ($p:expr, $f:ident $(, $a:expr)*) => {
        ((**$p).$f.expect(stringify!($f)))($p $(, $a)*)
    };
}

impl RawEncoder {
    fn new(width: u32, height: u32, fps: f32, bitrate: u32) -> Result<Self> {
        let api = sys::source::APILoader::new();
        let mut ptr = std::ptr::null_mut();
        // SAFETY: plain FFI calls on an encoder we own; every pointer passed
        // lives for the duration of its call.
        unsafe {
            if api.WelsCreateSVCEncoder(&mut ptr) != 0 || ptr.is_null() {
                bail!("could not create the video encoder");
            }
            let enc = Self { ptr, api, info: Box::default() };
            // (C enum types vary by platform, hence the casts.)
            #[allow(clippy::unnecessary_cast)]
            let mut quiet = sys::WELS_LOG_QUIET as i32;
            vcall!(ptr, SetOption, sys::ENCODER_OPTION_TRACE_LEVEL, (&mut quiet as *mut i32).cast());
            let mut p = sys::SEncParamExt::default();
            vcall!(ptr, GetDefaultParams, &mut p);
            p.iUsageType = sys::SCREEN_CONTENT_REAL_TIME;
            p.iPicWidth = width as i32;
            p.iPicHeight = height as i32;
            p.iTargetBitrate = bitrate as i32;
            p.iMaxBitrate = sys::UNSPECIFIED_BIT_RATE as i32;
            p.iRCMode = sys::RC_BITRATE_MODE;
            p.fMaxFrameRate = fps;
            p.bEnableFrameSkip = true;
            p.bEnableDenoise = false;
            p.iMinQp = MIN_QP;
            p.iMaxQp = MAX_QP;
            p.uiIntraPeriod = 0;
            p.iSpatialLayerNum = 1;
            p.iTemporalLayerNum = 1;
            // Screen-content mode encodes on one thread whatever this says;
            // `StripedEncoder` gets its parallelism by running several.
            p.iMultipleThreadIdc = 1;
            let l = &mut p.sSpatialLayers[0];
            l.iVideoWidth = width as i32;
            l.iVideoHeight = height as i32;
            l.fFrameRate = fps;
            l.iSpatialBitrate = bitrate as i32;
            l.iMaxSpatialBitrate = sys::UNSPECIFIED_BIT_RATE as i32;
            let rc = vcall!(ptr, InitializeExt, &p);
            if rc != 0 {
                bail!("could not start the video encoder at {width}x{height} (OpenH264 error {rc})");
            }
            let mut fmt = sys::videoFormatI420;
            vcall!(ptr, SetOption, sys::ENCODER_OPTION_DATAFORMAT, (&mut fmt as *mut sys::EVideoFormatType).cast());
            Ok(enc)
        }
    }

    /// Encode a frame; `None` when the encoder skipped it.
    fn encode(&mut self, yuv: &color::I420, millis: i64) -> Result<Option<EncodedFrame>> {
        let (y, u, v) = yuv.planes();
        let w = yuv.width as i32;
        #[allow(clippy::unnecessary_cast)]
        let pic = sys::SSourcePicture {
            iColorFormat: sys::videoFormatI420 as i32,
            iStride: [w, w / 2, w / 2, 0],
            pData: [y.as_ptr() as *mut u8, u.as_ptr() as *mut u8, v.as_ptr() as *mut u8, std::ptr::null_mut()],
            iPicWidth: w,
            iPicHeight: yuv.height as i32,
            uiTimeStamp: millis,
        };
        // SAFETY: the planes outlive the call and the encoder only reads
        // them; the output buffers it points `info` at stay valid until the
        // next call, and we copy out of them right away.
        unsafe {
            let rc = vcall!(self.ptr, EncodeFrame, &pic, &mut *self.info);
            if rc != 0 {
                bail!("video encoder failed (OpenH264 error {rc})");
            }
            let info = &*self.info;
            if info.eFrameType == sys::videoFrameTypeSkip || info.eFrameType == sys::videoFrameTypeInvalid {
                return Ok(None);
            }
            let mut data = Vec::with_capacity(info.iFrameSizeInBytes.max(0) as usize);
            for layer in &info.sLayerInfo[..info.iLayerNum.max(0) as usize] {
                let lens = std::slice::from_raw_parts(layer.pNalLengthInByte, layer.iNalCount.max(0) as usize);
                let size: i32 = lens.iter().sum();
                data.extend_from_slice(std::slice::from_raw_parts(layer.pBsBuf, size.max(0) as usize));
            }
            if data.is_empty() {
                return Ok(None);
            }
            let keyframe = info.eFrameType == sys::videoFrameTypeIDR || info.eFrameType == sys::videoFrameTypeI;
            Ok(Some(EncodedFrame { data, keyframe }))
        }
    }

    fn force_keyframe(&mut self) {
        // SAFETY: FFI call on our encoder.
        unsafe {
            vcall!(self.ptr, ForceIntraFrame, true);
        }
    }

    /// Change the bitrate in place; false if the encoder refused.
    fn set_bitrate(&mut self, bps: u32) -> bool {
        let mut info = sys::SBitrateInfo { iLayer: sys::SPATIAL_LAYER_ALL, iBitrate: bps as i32 };
        // SAFETY: SetOption with ENCODER_OPTION_BITRATE reads an SBitrateInfo
        // that only needs to live for the call.
        unsafe { vcall!(self.ptr, SetOption, sys::ENCODER_OPTION_BITRATE, (&mut info as *mut sys::SBitrateInfo).cast()) == 0 }
    }
}

impl Drop for RawEncoder {
    fn drop(&mut self) {
        // SAFETY: the encoder was created by WelsCreateSVCEncoder and is not
        // used after this.
        unsafe {
            vcall!(self.ptr, Uninitialize);
            self.api.WelsDestroySVCEncoder(self.ptr);
        }
    }
}

pub struct H264Encoder {
    enc: RawEncoder,
    width: u32,
    height: u32,
    fps: f32,
    bitrate: u32,
    /// Threads for colour conversion.
    threads: usize,
    yuv: color::I420,
    started: std::time::Instant,
}

impl H264Encoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate_bps: u32) -> Result<Self> {
        Self::with_threads(width, height, fps, bitrate_bps, threads_for(width as usize * height as usize))
    }

    /// `threads` is how many threads convert each frame's colours.
    pub fn with_threads(width: u32, height: u32, fps: u32, bitrate_bps: u32, threads: usize) -> Result<Self> {
        if width % 2 != 0 || height % 2 != 0 || width == 0 || height == 0 {
            bail!("video size must be even and non-zero, got {width}x{height}");
        }
        if width.max(height) > MAX_SIZE.0 || width.min(height) > MAX_SIZE.1 {
            bail!("video size {width}x{height} is over H.264's limit of {}x{}", MAX_SIZE.0, MAX_SIZE.1);
        }
        let fps = fps as f32;
        Ok(Self {
            enc: RawEncoder::new(width, height, fps, bitrate_bps)?,
            width,
            height,
            fps,
            bitrate: bitrate_bps,
            threads,
            yuv: color::I420::new(width as usize, height as usize),
            started: std::time::Instant::now(),
        })
    }
}

impl H264Encoder {
    /// Encode tightly packed RGBA rows of this encoder's size.
    fn encode_rgba(&mut self, rgba: &[u8]) -> Result<Option<EncodedFrame>> {
        if rgba.len() != (self.width * self.height * 4) as usize {
            bail!("frame has {} bytes, encoder is {}x{}", rgba.len(), self.width, self.height);
        }
        self.yuv.read_rgba(rgba, self.threads);
        let millis = self.started.elapsed().as_millis() as i64;
        self.enc.encode(&self.yuv, millis)
    }
}

/// The biggest picture the encoder takes (H.264 level 5.2), either way round.
pub const MAX_SIZE: (u32, u32) = (3840, 2160);

impl VideoEncoder for H264Encoder {
    fn encode(&mut self, img: &RgbaImage) -> Result<Option<EncodedFrame>> {
        if (img.width, img.height) != (self.width, self.height) {
            bail!("frame is {}x{}, encoder is {}x{}", img.width, img.height, self.width, self.height);
        }
        self.encode_rgba(&img.data)
    }

    fn request_keyframe(&mut self) {
        self.enc.force_keyframe();
    }

    fn set_bitrate(&mut self, bps: u32) {
        let bps = bps.clamp(300_000, 120_000_000);
        if (bps as f64 - self.bitrate as f64).abs() / self.bitrate as f64 <= 0.05 {
            return;
        }
        self.bitrate = bps;
        if !self.enc.set_bitrate(bps) {
            // Start afresh at the new rate (with a keyframe) rather than
            // carry on at the old one.
            if let Ok(e) = RawEncoder::new(self.width, self.height, self.fps, bps) {
                self.enc = e;
            }
        }
    }

    fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }
}

pub struct H264Decoder {
    dec: Decoder,
}

impl H264Decoder {
    pub fn new() -> Result<Self> {
        Ok(Self { dec: Decoder::new()? })
    }

    /// Decode into `out` (RGBA, `threads` converting) when the picture is
    /// `expect` sized; returns the decoded size, or `None` while the decoder
    /// needs more data. A different size is an error.
    fn decode_into(&mut self, data: &[u8], expect: (u32, u32), out: &mut [u8], threads: usize) -> Result<Option<(u32, u32)>> {
        let Some(yuv) = self.dec.decode(data)? else { return Ok(None) };
        let (w, h) = yuv.dimensions();
        if (w as u32, h as u32) != expect {
            bail!("decoded {w}x{h}, expected {}x{}", expect.0, expect.1);
        }
        color::to_rgba(&yuv, out, threads);
        Ok(Some(expect))
    }
}

impl VideoDecoder for H264Decoder {
    fn decode(&mut self, data: &[u8]) -> Result<Option<RgbaImage>> {
        let Some(yuv) = self.dec.decode(data)? else { return Ok(None) };
        let (w, h) = yuv.dimensions();
        let mut img = RgbaImage::new(w as u32, h as u32);
        color::to_rgba(&yuv, &mut img.data, threads_for(w * h));
        Ok(Some(img))
    }
}

mod striped;
pub use striped::{StripedDecoder, StripedEncoder};
mod record;
pub use record::Recorder;

/// Suggested starting bitrate for a resolution at `fps`.
pub fn default_bitrate(width: u32, height: u32, fps: u32) -> u32 {
    // ~0.15 bits per pixel per frame looks good for desktop content.
    ((width as u64 * height as u64 * fps as u64) * 3 / 20).clamp(2_000_000, 25_000_000) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern(w: u32, h: u32, t: u32) -> RgbaImage {
        let mut img = RgbaImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                img.data[i] = ((x + t * 4) % 256) as u8;
                img.data[i + 1] = (y % 256) as u8;
                img.data[i + 2] = if (x / 32 + y / 32) % 2 == 0 { 220 } else { 30 };
                img.data[i + 3] = 255;
            }
        }
        img
    }

    #[test]
    fn encode_decode_roundtrip() {
        let (w, h) = (320, 240);
        let mut enc = H264Encoder::new(w, h, 30, 2_000_000).unwrap();
        let mut dec = H264Decoder::new().unwrap();
        let mut decoded = 0;
        for t in 0..10 {
            let src = pattern(w, h, t);
            let Some(f) = enc.encode(&src).unwrap() else { continue };
            if t == 0 {
                assert!(f.keyframe, "first frame must be a keyframe");
            }
            if let Some(img) = dec.decode(&f.data).unwrap() {
                assert_eq!((img.width, img.height), (w, h));
                // Lossy, but the average error should be small.
                let err: u64 = img.data.iter().zip(&src.data).map(|(a, b)| (*a as i32 - *b as i32).unsigned_abs() as u64).sum();
                let avg = err as f64 / img.data.len() as f64;
                assert!(avg < 20.0, "average error {avg} too high");
                decoded += 1;
            }
        }
        assert!(decoded >= 5);
    }

    #[test]
    fn forced_keyframe() {
        let mut enc = H264Encoder::new(64, 64, 30, 500_000).unwrap();
        enc.encode(&pattern(64, 64, 0)).unwrap();
        enc.encode(&pattern(64, 64, 1)).unwrap();
        enc.request_keyframe();
        let f = enc.encode(&pattern(64, 64, 2)).unwrap().unwrap();
        assert!(f.keyframe);
    }

    #[test]
    fn fit_and_resize() {
        assert_eq!(fit_size(3840, 2160, 1920, 1080), (1920, 1080));
        assert_eq!(fit_size(1920, 1080, 4000, 4000), (1920, 1080));
        assert_eq!(fit_size(1365, 767, 1365, 767), (1364, 766));
        let img = pattern(100, 50, 0);
        let r = resize(&img, 50, 26);
        assert_eq!(r.data.len(), 50 * 26 * 4);
    }

    /// Light text-like strokes (1–2 px) on a white background, as on a
    /// Retina screen.
    fn text_image(w: u32, h: u32) -> RgbaImage {
        let mut img = RgbaImage::new(w, h);
        img.data.fill(255);
        let mut seed = 1u32;
        for line in 0..h / 14 {
            let mut x = 4;
            while x + 8 < w {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let gw = 3 + (seed >> 16) % 6;
                for y in line * 14 + 2..line * 14 + 12 {
                    for dx in 0..gw {
                        let on = (dx + y + (seed >> 8)) % 3 == 0 || dx == 0 || y == line * 14 + 2;
                        if on && x + dx < w && y < h {
                            let i = ((y * w + x + dx) * 4) as usize;
                            img.data[i..i + 3].copy_from_slice(&[20, 20, 30]);
                        }
                    }
                }
                x += gw + 2;
            }
        }
        img
    }

    #[test]
    fn colours_survive_conversion() {
        // Flat colours in 2×2 blocks come back within rounding.
        let (w, h) = (16, 16);
        let colours = [[255u8, 255, 255], [0, 0, 0], [200, 30, 40], [20, 120, 220], [128, 128, 128]];
        let mut img = RgbaImage::new(w, h);
        for (i, px) in img.data.chunks_exact_mut(4).enumerate() {
            let c = colours[((i % 16) / 2 + (i / 16) / 2) % colours.len()];
            px.copy_from_slice(&[c[0], c[1], c[2], 255]);
        }
        let mut yuv = color::I420::new(16, 16);
        yuv.read_rgba(&img.data, 2);
        let mut back = vec![0u8; img.data.len()];
        color::to_rgba(&yuv, &mut back, 2);
        for (a, b) in img.data.iter().zip(&back) {
            assert!((*a as i32 - *b as i32).abs() <= 3, "{a} vs {b}");
        }
    }

    #[test]
    fn still_screen_sharpens_faster_with_more_bitrate() {
        // The host keeps re-encoding a still screen; each pass adds detail,
        // and a higher bitrate adds it faster.
        let (w, h) = (640, 360);
        let img = text_image(w, h);
        let mut curves = Vec::new();
        for mbps in [2, 25] {
            let mut enc = H264Encoder::new(w, h, 30, mbps * 1_000_000).unwrap();
            let mut dec = H264Decoder::new().unwrap();
            let mut curve = Vec::new();
            let mut last = 0.0;
            for _ in 0..30 {
                if let Some(f) = enc.encode(&img).unwrap() {
                    if let Some(d) = dec.decode(&f.data).unwrap() {
                        last = psnr(&img, &d);
                    }
                }
                curve.push(last);
            }
            eprintln!("{mbps} Mbit/s: first {:.1}, after 5 {:.1}, after 30 {:.1} dB", curve[0], curve[4], curve[29]);
            curves.push(curve);
        }
        let (slow, fast) = (&curves[0], &curves[1]);
        assert!(fast[29] > fast[0] + 5.0, "{fast:?}");
        assert!(fast[29] > 40.0, "{fast:?}");
        assert!(fast[4] > slow[4] + 2.0, "slow {slow:?} fast {fast:?}");
    }

    #[test]
    fn text_survives_encoding() {
        let (w, h) = (640, 360);
        let img = text_image(w, h);
        let mut enc = H264Encoder::new(w, h, 30, 4_000_000).unwrap();
        let mut dec = H264Decoder::new().unwrap();
        let (d, _) = encode_decode(&mut enc, &mut dec, &img).unwrap();
        let p = psnr(&img, &d);
        assert!(p > 30.0, "text keyframe at {p:.1} dB");
    }

    #[test]
    fn shrinking_averages_instead_of_dropping_pixels() {
        // A 1-px checkerboard halves to flat grey; dropping pixels gives pure
        // black or white.
        let mut img = RgbaImage::new(64, 64);
        for (i, px) in img.data.chunks_exact_mut(4).enumerate() {
            let (x, y) = (i % 64, i / 64);
            let v = if (x + y) % 2 == 0 { 255 } else { 0 };
            px.copy_from_slice(&[v, v, v, 255]);
        }
        let r = resize(&img, 32, 32);
        for px in r.data.chunks_exact(4) {
            assert!((110..=145).contains(&px[0]), "{}", px[0]);
        }
    }

    fn encode_decode(enc: &mut H264Encoder, dec: &mut H264Decoder, img: &RgbaImage) -> Option<(RgbaImage, usize)> {
        let f = enc.encode(img).unwrap()?;
        let n = f.data.len();
        dec.decode(&f.data).unwrap().map(|d| (d, n))
    }

    /// Scrolling text: hard to compress, so the bitrate actually binds.
    fn scrolled(img: &RgbaImage, by: u32) -> RgbaImage {
        let row = img.width as usize * 4;
        let shift = (by as usize % img.height as usize) * row;
        let mut out = img.clone();
        out.data.rotate_left(shift);
        out
    }

    #[test]
    fn bitrate_changes_without_a_keyframe() {
        let (w, h) = (640, 360);
        let base = text_image(w, h);
        let mut enc = H264Encoder::new(w, h, 30, 500_000).unwrap();
        for t in 0..5 {
            enc.encode(&scrolled(&base, t * 3)).unwrap();
        }
        let low: usize = (5..20).filter_map(|t| enc.encode(&scrolled(&base, t * 3)).unwrap()).map(|f| f.data.len()).sum();
        enc.set_bitrate(5_000_000);
        let frames: Vec<_> = (20..35).filter_map(|t| enc.encode(&scrolled(&base, t * 3)).unwrap()).collect();
        assert!(frames.iter().all(|f| !f.keyframe), "a bitrate change must not force a keyframe");
        let high: usize = frames.iter().map(|f| f.data.len()).sum();
        assert!(high > low * 2, "more bits after raising the bitrate: {low} -> {high}");
    }

    #[test]
    fn rejects_odd_sizes() {
        assert!(H264Encoder::new(101, 100, 30, 1_000_000).is_err());
    }
}


