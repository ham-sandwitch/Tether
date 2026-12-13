//! Hardware H.264 encoding through the operating system.
//!
//! * macOS: VideoToolbox in low-latency mode (one frame in, one frame out,
//!   no reordering, always on the media engine).
//! * Windows: Media Foundation's hardware H.264 encoder (NVENC, Quick Sync
//!   or AMF), in low-latency CBR mode.
//! * Elsewhere: none; [`HwEncoder::new`] returns an error and
//!   the caller keeps using OpenH264.
//!
//! The encoder takes tightly packed RGBA rows and returns Annex-B H.264
//! (start codes, SPS and PPS in front of every keyframe), Constrained
//! Baseline, so any H.264 decoder, OpenH264 included, can play it.
//!
//! This crate has no C build step, so it can be checked for macOS and
//! Windows from any machine: `cargo check -p tether-hwcodec --target aarch64-apple-darwin`.

use anyhow::Result;

/// One encoded picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HwFrame {
    /// Annex-B NAL units.
    pub data: Vec<u8>,
    pub keyframe: bool,
}

#[cfg(target_os = "macos")]
mod vt;
#[cfg(target_os = "macos")]
mod vtdec;
#[cfg(target_os = "windows")]
mod mf;

/// A hardware H.264 encoder for one fixed picture size.
pub struct HwEncoder {
    #[cfg(target_os = "macos")]
    inner: vt::VtEncoder,
    #[cfg(target_os = "windows")]
    inner: mf::MfEncoder,
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    _never: std::convert::Infallible,
}

impl HwEncoder {
    /// Start a hardware encoder, or say why there isn't one.
    pub fn new(width: u32, height: u32, fps: u32, bitrate_bps: u32) -> Result<Self> {
        if disabled() {
            anyhow::bail!("hardware video is turned off (TETHER_SOFTWARE_VIDEO)");
        }
        #[cfg(target_os = "macos")]
        {
            Ok(Self { inner: vt::VtEncoder::new(width, height, fps, bitrate_bps)? })
        }
        #[cfg(target_os = "windows")]
        {
            Ok(Self { inner: mf::MfEncoder::new(width, height, fps, bitrate_bps)? })
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = (width, height, fps, bitrate_bps);
            anyhow::bail!("no hardware video encoder on this system yet")
        }
    }

    /// Encode `rgba` (`width × height × 4` bytes). `None` when the encoder
    /// dropped the frame to stay within its bitrate.
    pub fn encode_rgba(&mut self, rgba: &[u8], keyframe: bool) -> Result<Option<HwFrame>> {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            self.inner.encode_rgba(rgba, keyframe)
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = (rgba, keyframe);
            match self._never {}
        }
    }

    pub fn set_bitrate(&mut self, bps: u32) {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        self.inner.set_bitrate(bps);
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = bps;
            match self._never {}
        }
    }
}

/// A hardware H.264 decoder that writes RGBA (macOS: VideoToolbox).
pub struct HwDecoder {
    #[cfg(target_os = "macos")]
    inner: vtdec::VtDecoder,
    #[cfg(not(target_os = "macos"))]
    _never: std::convert::Infallible,
}

impl HwDecoder {
    pub fn new() -> Result<Self> {
        if disabled() {
            anyhow::bail!("hardware video is turned off (TETHER_SOFTWARE_VIDEO)");
        }
        #[cfg(target_os = "macos")]
        {
            Ok(Self { inner: vtdec::VtDecoder::new() })
        }
        #[cfg(not(target_os = "macos"))]
        {
            anyhow::bail!("no hardware video decoder on this system yet")
        }
    }

    /// Decode Annex-B `data` into `out` (`width × height` RGBA). Returns
    /// whether a picture was written (false before the first keyframe).
    pub fn decode_into(&mut self, data: &[u8], width: u32, height: u32, out: &mut [u8]) -> Result<bool> {
        #[cfg(target_os = "macos")]
        {
            self.inner.decode_into(data, width, height, out)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (data, width, height, out);
            match self._never {}
        }
    }
}

/// Split Annex-B into NAL units (without start codes).
pub fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut i = 0;
    let mut start = None;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            if let Some(s) = start {
                let mut end = i;
                // A 4-byte start code's leading zero belongs to it.
                if end > s && data[end - 1] == 0 {
                    end -= 1;
                }
                out.push(&data[s..end]);
            }
            i += 3;
            start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(s) = start {
        if s < data.len() {
            out.push(&data[s..]);
        }
    }
    out
}

/// `TETHER_SOFTWARE_VIDEO=1` forces OpenH264, for comparing or working
/// around a misbehaving hardware encoder.
pub fn disabled() -> bool {
    std::env::var_os("TETHER_SOFTWARE_VIDEO").is_some_and(|v| !v.is_empty() && v != "0")
}

/// Turn length-prefixed NAL units (AVCC, as VideoToolbox and Media
/// Foundation's MP4 output give them) into Annex-B with 4-byte start codes.
pub fn avcc_to_annexb(avcc: &[u8], len_size: usize, out: &mut Vec<u8>) -> Result<()> {
    let mut r = avcc;
    while !r.is_empty() {
        if r.len() < len_size {
            anyhow::bail!("NAL length cut short");
        }
        let n = r[..len_size].iter().fold(0usize, |a, &b| (a << 8) | b as usize);
        r = &r[len_size..];
        if n > r.len() {
            anyhow::bail!("NAL unit cut short");
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&r[..n]);
        r = &r[n..];
    }
    Ok(())
}

/// Copy RGBA rows into a BGRA buffer whose rows are `dst_stride` bytes.
pub fn rgba_to_bgra(src: &[u8], width: usize, height: usize, dst: &mut [u8], dst_stride: usize) {
    let row = width * 4;
    for y in 0..height {
        let s = &src[y * row..(y + 1) * row];
        let d = &mut dst[y * dst_stride..y * dst_stride + row];
        for (d, s) in d.chunks_exact_mut(4).zip(s.chunks_exact(4)) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = 255;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avcc_becomes_annexb() {
        let avcc = [0, 0, 0, 2, 0x65, 0xAA, 0, 0, 0, 1, 0x41];
        let mut out = Vec::new();
        avcc_to_annexb(&avcc, 4, &mut out).unwrap();
        assert_eq!(out, [0, 0, 0, 1, 0x65, 0xAA, 0, 0, 0, 1, 0x41]);
        assert!(avcc_to_annexb(&[0, 0, 0, 9, 1], 4, &mut Vec::new()).is_err());
    }

    #[test]
    fn splits_annexb() {
        let d = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 4, 5];
        assert_eq!(split_annexb(&d), vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 4, 5][..]]);
    }

    /// Hardware encode then hardware decode, where both exist. A flat
    /// colour must come back nearly exact (catches a colour-matrix or range
    /// mismatch); a detailed picture within the usual H.264 loss.
    #[test]
    fn decodes_when_available() {
        let (w, h) = (640, 368);
        let (Ok(mut enc), Ok(mut dec)) = (HwEncoder::new(w, h, 30, 6_000_000), HwDecoder::new()) else {
            eprintln!("skipping: no hardware codec");
            return;
        };
        let mean_error = |img: &[u8], out: &[u8]| {
            let (mut sum, mut n) = (0u64, 0u64);
            for (a, b) in out.chunks_exact(4).zip(img.chunks_exact(4)) {
                for c in 0..3 {
                    sum += (a[c] as i64 - b[c] as i64).unsigned_abs();
                    n += 1;
                }
            }
            sum as f64 / n as f64
        };
        let flat: Vec<u8> = (0..w * h).flat_map(|_| [200u8, 120, 60, 255]).collect();
        // Desktop-like: dark text strokes on a light page, and a window.
        let detail: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let (x, y) = (i % w, i / w);
                let text = (y % 22) < 14 && ((x * 7 + y * 3) % 9) < 2 && ((x / 9 + y / 22) % 5 != 0);
                let win = (200..500).contains(&x) && (100..300).contains(&y);
                let v = if text { 40 } else if win { 200 } else { 245 };
                [v, v, if win { 255 } else { v }, 255]
            })
            .collect();
        let mut out = vec![0u8; (w * h * 4) as usize];
        let f = enc.encode_rgba(&flat, true).unwrap().expect("first frame");
        assert!(dec.decode_into(&f.data, w, h, &mut out).unwrap());
        let e = mean_error(&flat, &out);
        assert!(e <= 4.0, "flat colour came back off by {e:.1} on average: {:?}", &out[..4]);
        // A detailed picture starts rough and sharpens as it is re-encoded
        // while still, as Tether does for a still screen.
        let mut first = None;
        for i in 0..30 {
            if let Some(f) = enc.encode_rgba(&detail, i == 0).unwrap() {
                assert!(dec.decode_into(&f.data, w, h, &mut out).unwrap());
                first.get_or_insert(mean_error(&detail, &out));
            }
        }
        let (first, last) = (first.expect("frames"), mean_error(&detail, &out));
        // OpenH264 gets this picture to about 3.6 at the same bitrate.
        eprintln!("detailed picture off by {first:.1}, then {last:.1} after refining");
        assert!(last <= first + 0.5 && last <= 8.0, "detailed picture off by {first:.1}, then {last:.1} after refining");
    }

    #[test]
    fn swaps_red_and_blue_with_padding() {
        let src = [1, 2, 3, 4, 5, 6, 7, 8];
        let mut dst = [0u8; 12];
        rgba_to_bgra(&src, 2, 1, &mut dst, 12);
        assert_eq!(dst, [3, 2, 1, 255, 7, 6, 5, 255, 0, 0, 0, 0]);
    }

    /// On a Mac with a media engine, the encoder makes a decodable keyframe.
    #[test]
    fn encodes_when_available() {
        let (w, h) = (640, 368);
        let mut enc = match HwEncoder::new(w, h, 30, 4_000_000) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("skipping: {e:#}");
                return;
            }
        };
        let img: Vec<u8> = (0..w * h).flat_map(|i| [(i % 251) as u8, (i % 13) as u8 * 9, 128, 255]).collect();
        let f = enc.encode_rgba(&img, true).unwrap().expect("first frame");
        assert!(f.keyframe);
        assert_eq!(&f.data[..4], &[0, 0, 0, 1]);
        // SPS comes first, after an optional access unit delimiter
        // (NVIDIA's encoder starts each frame with one).
        let units = split_annexb(&f.data);
        let first = units.iter().find(|u| !u.is_empty() && u[0] & 0x1f != 9).expect("a NAL unit");
        assert_eq!(first[0] & 0x1f, 7);
        let p = enc.encode_rgba(&img, false).unwrap();
        if let Some(p) = p {
            assert!(!p.keyframe);
        }
    }
}
