//! H.264 video for remote desktop.
//!
//! v1 uses OpenH264 (software, built from source) on both ends, so the same
//! code runs on Windows, macOS and Linux. Hardware encoders (Media
//! Foundation, VideoToolbox) can implement [`VideoEncoder`] later.

use anyhow::{bail, Result};
use openh264::decoder::Decoder;
use openh264::encoder::{Encoder, EncoderConfig, FrameType, RateControlMode, UsageType};
use openh264::formats::YUVSource;
use openh264::OpenH264API;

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

        /// Fill from RGBA. Colour is averaged over each 2×2 block.
        pub fn read_rgba(&mut self, rgba: &[u8]) {
            let (w, h) = (self.width, self.height);
            let (y_buf, uv) = self.data.split_at_mut(w * h);
            let (u_buf, v_buf) = uv.split_at_mut(w * h / 4);
            for (i, px) in rgba.chunks_exact(4).enumerate() {
                let (r, g, b) = (px[0] as i32, px[1] as i32, px[2] as i32);
                y_buf[i] = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16) as u8;
            }
            for cy in 0..h / 2 {
                for cx in 0..w / 2 {
                    let (mut r, mut g, mut b) = (0i32, 0i32, 0i32);
                    for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                        let o = ((cy * 2 + dy) * w + cx * 2 + dx) * 4;
                        r += rgba[o] as i32;
                        g += rgba[o + 1] as i32;
                        b += rgba[o + 2] as i32;
                    }
                    // Sums of four pixels: divide by 4 inside the shift (>> 10).
                    let ci = cy * (w / 2) + cx;
                    u_buf[ci] = (((-38 * r - 74 * g + 112 * b + 512) >> 10) + 128).clamp(0, 255) as u8;
                    v_buf[ci] = (((112 * r - 94 * g - 18 * b + 512) >> 10) + 128).clamp(0, 255) as u8;
                }
            }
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

    /// Convert decoded planes to RGBA.
    pub fn to_rgba(src: &impl openh264::formats::YUVSource, out: &mut [u8]) {
        let (w, h) = src.dimensions();
        let (sy, su, sv) = src.strides();
        let (yp, up, vp) = (src.y(), src.u(), src.v());
        for row in 0..h {
            for col in 0..w {
                let c = (yp[row * sy + col] as i32 - 16) * 298;
                let d = up[row / 2 * su + col / 2] as i32 - 128;
                let e = vp[row / 2 * sv + col / 2] as i32 - 128;
                let o = (row * w + col) * 4;
                out[o] = ((c + 409 * e + 128) >> 8).clamp(0, 255) as u8;
                out[o + 1] = ((c - 100 * d - 208 * e + 128) >> 8).clamp(0, 255) as u8;
                out[o + 2] = ((c + 516 * d + 128) >> 8).clamp(0, 255) as u8;
                out[o + 3] = 255;
            }
        }
    }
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

pub struct H264Encoder {
    enc: Encoder,
    width: u32,
    height: u32,
    fps: f32,
    bitrate: u32,
    yuv: color::I420,
    rebuild: bool,
    /// The encoder sets itself up on its first frame; options apply after that.
    started: bool,
}

fn config(bitrate: u32, fps: f32) -> EncoderConfig {
    EncoderConfig::new()
        .usage_type(UsageType::ScreenContentRealTime)
        .rate_control_mode(RateControlMode::Bitrate)
        .set_bitrate_bps(bitrate)
        .max_frame_rate(fps)
        .enable_skip_frame(true)
}

/// Quantizer range. Left unset, OpenH264's screen-content mode clamps it to
/// 26–35, so no amount of bitrate can make text sharper than QP 26; with
/// this range the bitrate decides.
const MIN_QP: i32 = 10;
const MAX_QP: i32 = 42;

/// A ready encoder with our QP range.
fn build_encoder(width: u32, height: u32, bitrate: u32, fps: f32) -> Result<Encoder> {
    let mut enc = Encoder::with_api_config(OpenH264API::from_source(), config(bitrate, fps))?;
    // The crate sets OpenH264 up on the first frame, so encode a blank one
    // (and throw it away) before adjusting parameters it doesn't expose.
    enc.encode(&color::I420::new(width as usize, height as usize))?;
    // SAFETY: Get/SetOption with SVC_ENCODE_PARAM_EXT read and write an
    // SEncParamExt that only needs to live for the call.
    unsafe {
        let api = enc.raw_api();
        let mut p = openh264_sys2::SEncParamExt::default();
        if api.get_option(openh264_sys2::ENCODER_OPTION_SVC_ENCODE_PARAM_EXT, (&mut p as *mut openh264_sys2::SEncParamExt).cast()) == 0 {
            p.iMinQp = MIN_QP;
            p.iMaxQp = MAX_QP;
            let rc = api.set_option(openh264_sys2::ENCODER_OPTION_SVC_ENCODE_PARAM_EXT, (&mut p as *mut openh264_sys2::SEncParamExt).cast());
            if rc != 0 {
                tracing::warn!("could not set the video quality range (OpenH264 error {rc})");
            }
        }
    }
    // The first real frame must be a keyframe.
    enc.force_intra_frame();
    Ok(enc)
}

impl H264Encoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate_bps: u32) -> Result<Self> {
        if width % 2 != 0 || height % 2 != 0 || width == 0 || height == 0 {
            bail!("video size must be even and non-zero, got {width}x{height}");
        }
        let fps = fps as f32;
        Ok(Self {
            enc: build_encoder(width, height, bitrate_bps, fps)?,
            width,
            height,
            fps,
            bitrate: bitrate_bps,
            yuv: color::I420::new(width as usize, height as usize),
            rebuild: false,
            started: false,
        })
    }
}

impl VideoEncoder for H264Encoder {
    fn encode(&mut self, img: &RgbaImage) -> Result<Option<EncodedFrame>> {
        if (img.width, img.height) != (self.width, self.height) {
            bail!("frame is {}x{}, encoder is {}x{}", img.width, img.height, self.width, self.height);
        }
        if self.rebuild {
            // OpenH264's safe API has no runtime bitrate setter; a new
            // encoder starts with a keyframe, which is what we want anyway.
            self.enc = build_encoder(self.width, self.height, self.bitrate, self.fps)?;
            self.rebuild = false;
            self.started = false;
        }
        self.yuv.read_rgba(&img.data);
        let bs = self.enc.encode(&self.yuv)?;
        self.started = true;
        let kind = bs.frame_type();
        if matches!(kind, FrameType::Skip | FrameType::Invalid) {
            return Ok(None);
        }
        let data = bs.to_vec();
        if data.is_empty() {
            return Ok(None);
        }
        Ok(Some(EncodedFrame { data, keyframe: matches!(kind, FrameType::IDR | FrameType::I) }))
    }

    fn request_keyframe(&mut self) {
        self.enc.force_intra_frame();
    }

    fn set_bitrate(&mut self, bps: u32) {
        let bps = bps.clamp(300_000, 80_000_000);
        if (bps as f64 - self.bitrate as f64).abs() / self.bitrate as f64 <= 0.05 {
            return;
        }
        self.bitrate = bps;
        if !self.started {
            self.rebuild = true;
            return;
        }
        // Change it in place: rebuilding would cost a keyframe each time.
        let mut info = openh264_sys2::SBitrateInfo { iLayer: openh264_sys2::SPATIAL_LAYER_ALL, iBitrate: bps as i32 };
        // SAFETY: SetOption with ENCODER_OPTION_BITRATE takes a pointer to an
        // SBitrateInfo that only needs to live for the call.
        let rc = unsafe { self.enc.raw_api().set_option(openh264_sys2::ENCODER_OPTION_BITRATE, (&mut info as *mut openh264_sys2::SBitrateInfo).cast()) };
        if rc != 0 {
            self.rebuild = true;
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
}

impl VideoDecoder for H264Decoder {
    fn decode(&mut self, data: &[u8]) -> Result<Option<RgbaImage>> {
        let Some(yuv) = self.dec.decode(data)? else { return Ok(None) };
        let (w, h) = yuv.dimensions();
        let mut img = RgbaImage::new(w as u32, h as u32);
        color::to_rgba(&yuv, &mut img.data);
        Ok(Some(img))
    }
}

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
        yuv.read_rgba(&img.data);
        let mut back = vec![0u8; img.data.len()];
        color::to_rgba(&yuv, &mut back);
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


