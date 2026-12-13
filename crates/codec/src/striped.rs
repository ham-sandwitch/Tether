//! Video in horizontal stripes, each with its own encoder.
//!
//! OpenH264's screen-content mode encodes on a single thread, which at Retina
//! sizes takes longer than a frame lasts. Cutting the screen into stripes and
//! encoding them side by side uses every core, and a stripe whose pixels
//! didn't change isn't encoded (or sent) at all.
//!
//! A frame on the wire:
//!
//! ```text
//! u8 version (1) · u16 width · u16 height · u8 stripes
//! then for each stripe: u16 y · u32 length · `length` bytes of H.264
//! ```
//!
//! A stripe of length 0 is unchanged since the last frame.

use super::{EncodedFrame, H264Decoder, H264Encoder, RgbaImage, VideoDecoder, VideoEncoder};
use anyhow::{bail, Context, Result};

const VERSION: u8 = 1;
/// Tallest stripe the encoder takes.
const MAX_STRIPE: u32 = super::MAX_SIZE.1;

/// How many stripes for a `w × h` picture: about one per 0.7 megapixels, up
/// to the number of cores (at most 6), and enough that none is too tall.
pub fn stripe_count(w: u32, h: u32) -> u32 {
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as u32;
    let by_size = (w as u64 * h as u64 / 700_000) as u32 + 1;
    by_size.min(cores).min(6).max(h.div_ceil(MAX_STRIPE)).max(1)
}

/// `(y, height)` of each stripe: multiples of 16 rows (whole macroblocks)
/// except the last, which takes what's left.
pub fn stripes(h: u32, count: u32) -> Vec<(u32, u32)> {
    let step = (h.div_ceil(count.max(1))).div_ceil(16) * 16;
    let mut out = Vec::new();
    let mut y = 0;
    while y < h {
        let sh = step.min(h - y);
        out.push((y, sh));
        y += sh;
    }
    out
}

/// A stripe's encoder: the OS's hardware one when there is one, else OpenH264.
enum StripeEnc {
    Sw(H264Encoder),
    Hw(tether_hwcodec::HwEncoder),
}

impl StripeEnc {
    fn new(width: u32, height: u32, fps: u32, bitrate: u32, hardware: bool) -> Result<Self> {
        if hardware {
            match tether_hwcodec::HwEncoder::new(width, height, fps, bitrate) {
                Ok(e) => return Ok(Self::Hw(e)),
                Err(e) => tracing::debug!("hardware video unavailable: {e:#}"),
            }
        }
        Ok(Self::Sw(H264Encoder::with_threads(width, height, fps, bitrate, 1)?))
    }

    fn set_bitrate(&mut self, bps: u32) {
        match self {
            Self::Sw(e) => e.set_bitrate(bps),
            Self::Hw(e) => e.set_bitrate(bps),
        }
    }

    fn encode_rgba(&mut self, px: &[u8], keyframe: bool) -> Result<Option<EncodedFrame>> {
        match self {
            Self::Sw(e) => {
                if keyframe {
                    e.request_keyframe();
                }
                e.encode_rgba(px)
            }
            Self::Hw(e) => Ok(e.encode_rgba(px, keyframe)?.map(|f| EncodedFrame { data: f.data, keyframe: f.keyframe })),
        }
    }
}

struct Stripe {
    y: u32,
    h: u32,
    enc: StripeEnc,
    /// The pixels it last encoded.
    last: Vec<u8>,
    /// Passes left re-encoding a still image to add detail.
    refine_left: u32,
    /// Refinement passes in a row that added almost nothing.
    tiny: u32,
    keyframe: bool,
}

pub struct StripedEncoder {
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
    stripes: Vec<Stripe>,
    hardware: bool,
}

impl StripedEncoder {
    /// Uses the hardware encoder when the system has one.
    pub fn new(width: u32, height: u32, fps: u32, bitrate_bps: u32) -> Result<Self> {
        Self::with_hardware(width, height, fps, bitrate_bps, true)
    }

    /// `hardware: false` always uses OpenH264.
    pub fn with_hardware(width: u32, height: u32, fps: u32, bitrate_bps: u32, hardware: bool) -> Result<Self> {
        if width % 2 != 0 || height % 2 != 0 || width == 0 || height == 0 {
            bail!("video size must be even and non-zero, got {width}x{height}");
        }
        if width > super::MAX_SIZE.0 {
            bail!("video is {width} pixels wide; the most is {}", super::MAX_SIZE.0);
        }
        let layout = stripes(height, stripe_count(width, height));
        let share = bitrate_bps / layout.len() as u32;
        let stripes = layout
            .into_iter()
            .map(|(y, h)| {
                Ok(Stripe { y, h, enc: StripeEnc::new(width, h, fps, share.max(300_000), hardware)?, last: Vec::new(), refine_left: 0, tiny: 0, keyframe: true })
            })
            .collect::<Result<Vec<Stripe>>>()?;
        let hardware = stripes.iter().all(|s| matches!(s.enc, StripeEnc::Hw(_)));
        if hardware {
            tracing::info!("encoding {width}x{height} on the hardware video encoder");
        }
        Ok(Self { width, height, fps, bitrate: bitrate_bps, stripes, hardware })
    }

    /// Whether a still image is still being sharpened: keep calling
    /// [`VideoEncoder::encode`] with the same picture (about `fps` times a
    /// second) until this is false.
    pub fn refining(&self) -> bool {
        self.stripes.iter().any(|s| s.refine_left > 0 || s.keyframe)
    }

    pub fn stripe_count(&self) -> usize {
        self.stripes.len()
    }

    /// Whether every stripe is on the hardware encoder.
    pub fn is_hardware(&self) -> bool {
        self.hardware
    }
}

/// How long a still image keeps being refined, in frames.
fn refine_frames(fps: u32) -> u32 {
    fps * 2
}

impl VideoEncoder for StripedEncoder {
    fn encode(&mut self, img: &RgbaImage) -> Result<Option<EncodedFrame>> {
        if (img.width, img.height) != (self.width, self.height) {
            bail!("frame is {}x{}, encoder is {}x{}", img.width, img.height, self.width, self.height);
        }
        let row = self.width as usize * 4;
        // Which stripes to encode this time: changed, forced, or refining.
        let mut work = Vec::new();
        for (i, s) in self.stripes.iter_mut().enumerate() {
            let px = &img.data[s.y as usize * row..(s.y + s.h) as usize * row];
            let changed = s.last.as_slice() != px;
            if changed {
                s.last.clear();
                s.last.extend_from_slice(px);
                s.refine_left = refine_frames(self.fps);
                s.tiny = 0;
            }
            if changed || s.keyframe || s.refine_left > 0 {
                if !changed && !s.keyframe {
                    s.refine_left -= 1;
                }
                work.push(i);
            }
        }
        if work.is_empty() {
            return Ok(None);
        }
        // Share the bitrate among the stripes that are moving.
        let share = (self.bitrate / work.len() as u32).max(300_000);
        let tiny_limit = (600 / self.stripes.len()).max(150);
        let mut out: Vec<Option<Result<Option<EncodedFrame>>>> = (0..self.stripes.len()).map(|_| None).collect();
        std::thread::scope(|sc| {
            let mut handles = Vec::new();
            for (i, s) in self.stripes.iter_mut().enumerate() {
                if !work.contains(&i) {
                    continue;
                }
                let px = &img.data[s.y as usize * row..(s.y + s.h) as usize * row];
                handles.push((
                    i,
                    sc.spawn(move || {
                        s.enc.set_bitrate(share);
                        s.enc.encode_rgba(px, s.keyframe)
                    }),
                ));
            }
            for (i, h) in handles {
                out[i] = Some(h.join().unwrap_or_else(|_| Err(anyhow::anyhow!("video encoder thread panicked"))));
            }
        });

        let mut data = Vec::with_capacity(64 * 1024);
        data.push(VERSION);
        data.extend_from_slice(&(self.width as u16).to_be_bytes());
        data.extend_from_slice(&(self.height as u16).to_be_bytes());
        data.push(self.stripes.len() as u8);
        let mut all_key = true;
        let mut any = false;
        for (s, r) in self.stripes.iter_mut().zip(out) {
            data.extend_from_slice(&(s.y as u16).to_be_bytes());
            let frame = match r {
                Some(r) => r?,
                None => None,
            };
            match frame {
                Some(f) => {
                    let was_refining = !s.keyframe && s.refine_left < refine_frames(self.fps);
                    if f.keyframe {
                        s.keyframe = false;
                    } else {
                        all_key = false;
                    }
                    if was_refining && f.data.len() < tiny_limit {
                        s.tiny += 1;
                        if s.tiny >= 3 {
                            s.refine_left = 0;
                        }
                    }
                    data.extend_from_slice(&(f.data.len() as u32).to_be_bytes());
                    data.extend_from_slice(&f.data);
                    any = true;
                }
                None => {
                    all_key = false;
                    data.extend_from_slice(&0u32.to_be_bytes());
                }
            }
        }
        Ok(any.then_some(EncodedFrame { data, keyframe: all_key }))
    }

    fn request_keyframe(&mut self) {
        for s in &mut self.stripes {
            s.keyframe = true;
        }
    }

    fn set_bitrate(&mut self, bps: u32) {
        self.bitrate = bps;
    }

    fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }
}

/// A stripe's decoder: the OS's hardware one when there is one, else OpenH264.
enum StripeDec {
    Sw(H264Decoder),
    Hw(tether_hwcodec::HwDecoder),
}

impl StripeDec {
    fn new() -> Result<Self> {
        match tether_hwcodec::HwDecoder::new() {
            Ok(d) => Ok(Self::Hw(d)),
            Err(_) => Ok(Self::Sw(H264Decoder::new()?)),
        }
    }

    fn decode_into(&mut self, data: &[u8], (w, h): (u32, u32), out: &mut [u8], threads: usize) -> Result<Option<(u32, u32)>> {
        match self {
            Self::Sw(d) => d.decode_into(data, (w, h), out, threads),
            Self::Hw(d) => match d.decode_into(data, w, h, out) {
                Ok(wrote) => Ok(wrote.then_some((w, h))),
                Err(e) => {
                    // Fall back for good; the viewer asks for a keyframe.
                    tracing::info!("hardware decoding stopped: {e:#}");
                    *self = Self::Sw(H264Decoder::new()?);
                    Err(e)
                }
            },
        }
    }
}

/// Decodes [`StripedEncoder`] frames, each stripe on its own thread, into one
/// picture that keeps unchanged stripes from before.
#[derive(Default)]
pub struct StripedDecoder {
    decoders: Vec<StripeDec>,
    layout: Vec<(u32, u32)>,
    canvas: Option<RgbaImage>,
}

struct Part<'a> {
    y: u32,
    data: &'a [u8],
}

fn parse(data: &[u8]) -> Result<(u32, u32, Vec<Part<'_>>)> {
    let mut r = data;
    let mut take = |n: usize| -> Result<&[u8]> {
        if r.len() < n {
            bail!("video frame is cut short");
        }
        let (a, b) = r.split_at(n);
        r = b;
        Ok(a)
    };
    if take(1)?[0] != VERSION {
        bail!("unknown video frame format");
    }
    let w = u16::from_be_bytes(take(2)?.try_into()?) as u32;
    let h = u16::from_be_bytes(take(2)?.try_into()?) as u32;
    let n = take(1)?[0] as usize;
    let mut parts = Vec::with_capacity(n);
    for _ in 0..n {
        let y = u16::from_be_bytes(take(2)?.try_into()?) as u32;
        let len = u32::from_be_bytes(take(4)?.try_into()?) as usize;
        parts.push(Part { y, data: take(len)? });
    }
    Ok((w, h, parts))
}

impl StripedDecoder {
    pub fn new() -> Result<Self> {
        Ok(Self::default())
    }
}

impl VideoDecoder for StripedDecoder {
    fn decode(&mut self, data: &[u8]) -> Result<Option<RgbaImage>> {
        let (w, h, parts) = parse(data)?;
        if w == 0 || h == 0 || parts.is_empty() {
            bail!("empty video frame");
        }
        // The stripes' heights follow from where the next one starts.
        let layout: Vec<(u32, u32)> = parts.iter().enumerate().map(|(i, p)| (p.y, parts.get(i + 1).map_or(h, |n| n.y).saturating_sub(p.y))).collect();
        if layout.iter().any(|&(y, sh)| sh == 0 || y + sh > h) {
            bail!("bad video stripes");
        }
        if layout != self.layout || self.canvas.as_ref().map(|c| (c.width, c.height)) != Some((w, h)) {
            // New size: start over (the encoder starts with keyframes too).
            self.decoders = (0..layout.len()).map(|_| StripeDec::new()).collect::<Result<_>>()?;
            self.layout = layout.clone();
            self.canvas = Some(RgbaImage::new(w, h));
        }
        let canvas = self.canvas.as_mut().context("no canvas")?;
        let row = w as usize * 4;
        let threads = (super::threads_for(w as usize * h as usize) / layout.len()).max(1);
        // Hand each stripe its own rows of the picture.
        let mut rest: &mut [u8] = &mut canvas.data;
        let mut jobs = Vec::new();
        for ((dec, part), &(_, sh)) in self.decoders.iter_mut().zip(&parts).zip(&layout) {
            let (mine, after) = std::mem::take(&mut rest).split_at_mut(sh as usize * row);
            rest = after;
            if !part.data.is_empty() {
                jobs.push((dec, part.data, mine, sh));
            }
        }
        let results: Vec<Result<Option<(u32, u32)>>> = std::thread::scope(|sc| {
            let handles: Vec<_> = jobs.into_iter().map(|(dec, data, out, sh)| sc.spawn(move || dec.decode_into(data, (w, sh), out, threads))).collect();
            handles.into_iter().map(|h| h.join().unwrap_or_else(|_| Err(anyhow::anyhow!("video decoder thread panicked")))).collect()
        });
        let mut updated = false;
        for r in results {
            updated |= r?.is_some();
        }
        Ok(updated.then(|| canvas.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(w: u32, h: u32, t: u32) -> RgbaImage {
        let mut img = RgbaImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                // A box moving along the top; the rest stays still.
                let moving = y < 40 && x >= t * 8 && x < t * 8 + 30;
                let v = if moving { 20 } else if (x / 7 + y / 11) % 3 == 0 { 60 } else { 230 };
                img.data[i..i + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        img
    }

    #[test]
    fn stripes_are_whole_macroblocks() {
        assert_eq!(stripes(1080, 1), vec![(0, 1080)]);
        assert_eq!(stripes(1080, 4), vec![(0, 272), (272, 272), (544, 272), (816, 264)]);
        assert_eq!(stripes(100, 3), vec![(0, 48), (48, 48), (96, 4)]);
        // Very tall screens get enough stripes for the encoder.
        assert!(stripe_count(1080, 4000) >= 2);
    }

    #[test]
    fn striped_roundtrip_and_unchanged_stripes_are_skipped() {
        let (w, h) = (320, 400);
        let mut enc = StripedEncoder::new(w, h, 30, 4_000_000).unwrap();
        enc.stripes = stripes(h, 3)
            .into_iter()
            .map(|(y, sh)| Stripe { y, h: sh, enc: StripeEnc::Sw(H264Encoder::with_threads(w, sh, 30, 1_000_000, 1).unwrap()), last: Vec::new(), refine_left: 0, tiny: 0, keyframe: true })
            .collect();
        let mut dec = StripedDecoder::new().unwrap();
        let first = enc.encode(&screen(w, h, 0)).unwrap().unwrap();
        assert!(first.keyframe);
        let img = dec.decode(&first.data).unwrap().unwrap();
        assert!(crate::psnr(&img, &screen(w, h, 0)) > 30.0);
        // Let the still picture finish refining.
        for _ in 0..200 {
            if !enc.refining() {
                break;
            }
            if let Some(f) = enc.encode(&screen(w, h, 0)).unwrap() {
                dec.decode(&f.data).unwrap();
            }
        }
        assert!(!enc.refining(), "a still picture stops being re-encoded");
        assert!(enc.encode(&screen(w, h, 0)).unwrap().is_none(), "nothing changed, nothing sent");
        // Only the top stripe moves: the others are sent empty.
        let f = enc.encode(&screen(w, h, 3)).unwrap().unwrap();
        let (_, _, parts) = parse(&f.data).unwrap();
        assert!(!parts[0].data.is_empty());
        assert!(parts[1..].iter().all(|p| p.data.is_empty()));
        let img = dec.decode(&f.data).unwrap().unwrap();
        assert!(crate::psnr(&img, &screen(w, h, 3)) > 30.0);
        // A keyframe request redoes every stripe.
        enc.request_keyframe();
        let f = enc.encode(&screen(w, h, 3)).unwrap().unwrap();
        assert!(f.keyframe);
        let (_, _, parts) = parse(&f.data).unwrap();
        assert!(parts.iter().all(|p| !p.data.is_empty()));
    }

    #[test]
    fn rejects_garbage() {
        let mut dec = StripedDecoder::new().unwrap();
        assert!(dec.decode(&[9, 9, 9]).is_err());
        assert!(dec.decode(&[1, 0, 8, 0, 8, 1, 0, 0, 0, 0, 0, 99]).is_err());
    }
}
