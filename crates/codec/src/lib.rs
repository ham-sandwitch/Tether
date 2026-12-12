//! H.264 video for remote desktop.
//!
//! v1 uses OpenH264 (software, built from source) on both ends, so the same
//! code runs on Windows, macOS and Linux. Hardware encoders (Media
//! Foundation, VideoToolbox) can implement [`VideoEncoder`] later.

use anyhow::{bail, Result};
use openh264::decoder::Decoder;
use openh264::encoder::{Encoder, EncoderConfig, FrameType, RateControlMode, UsageType};
use openh264::formats::{RgbaSliceU8, YUVBuffer, YUVSource};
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

/// Resize with nearest-neighbour sampling (cheap; screen text is sharpest
/// at 1:1, so the viewer only downsizes when bandwidth or its window demands).
pub fn resize(src: &RgbaImage, w: u32, h: u32) -> RgbaImage {
    if src.width == w && src.height == h {
        return src.clone();
    }
    let mut out = RgbaImage::new(w, h);
    let xs: Vec<usize> = (0..w).map(|x| ((x as u64 * src.width as u64 / w as u64) as usize) * 4).collect();
    for y in 0..h as usize {
        let sy = y * src.height as usize / h as usize;
        let srow = &src.data[sy * src.width as usize * 4..][..src.width as usize * 4];
        let drow = &mut out.data[y * w as usize * 4..][..w as usize * 4];
        for (x, sx) in xs.iter().enumerate() {
            drow[x * 4..x * 4 + 4].copy_from_slice(&srow[*sx..*sx + 4]);
        }
    }
    out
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
    yuv: YUVBuffer,
    rebuild: bool,
}

fn config(bitrate: u32, fps: f32) -> EncoderConfig {
    EncoderConfig::new()
        .usage_type(UsageType::ScreenContentRealTime)
        .rate_control_mode(RateControlMode::Bitrate)
        .set_bitrate_bps(bitrate)
        .max_frame_rate(fps)
        .enable_skip_frame(true)
}

impl H264Encoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate_bps: u32) -> Result<Self> {
        if width % 2 != 0 || height % 2 != 0 || width == 0 || height == 0 {
            bail!("video size must be even and non-zero, got {width}x{height}");
        }
        let fps = fps as f32;
        Ok(Self {
            enc: Encoder::with_api_config(OpenH264API::from_source(), config(bitrate_bps, fps))?,
            width,
            height,
            fps,
            bitrate: bitrate_bps,
            yuv: YUVBuffer::new(width as usize, height as usize),
            rebuild: false,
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
            self.enc = Encoder::with_api_config(OpenH264API::from_source(), config(self.bitrate, self.fps))?;
            self.rebuild = false;
        }
        self.yuv.read_rgb(RgbaSliceU8::new(&img.data, (img.width as usize, img.height as usize)));
        let bs = self.enc.encode(&self.yuv)?;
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
        let bps = bps.clamp(300_000, 50_000_000);
        // Only rebuild on meaningful changes; each rebuild costs a keyframe.
        if (bps as f64 - self.bitrate as f64).abs() / self.bitrate as f64 > 0.2 {
            self.bitrate = bps;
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
        yuv.write_rgba8(&mut img.data);
        Ok(Some(img))
    }
}

/// Suggested starting bitrate for a resolution at `fps`.
pub fn default_bitrate(width: u32, height: u32, fps: u32) -> u32 {
    // ~0.1 bits per pixel per frame works well for desktop content.
    ((width as u64 * height as u64 * fps as u64) / 10).clamp(1_000_000, 20_000_000) as u32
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
        assert_eq!(&r.data[..4], &img.data[..4]);
    }

    #[test]
    fn rejects_odd_sizes() {
        assert!(H264Encoder::new(101, 100, 30, 1_000_000).is_err());
    }
}
