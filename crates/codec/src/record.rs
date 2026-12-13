//! Save a viewed screen to an MP4 file.
//!
//! Frames arrive in Tether's striped format; a recorder thread decodes the
//! newest one, re-encodes the whole picture as one H.264 stream (hardware
//! when there is one) and writes it to the file. When the encoder can't
//! keep up, frames in between are skipped, so recording never slows the
//! viewer.

use super::{RgbaImage, StripedDecoder, VideoDecoder};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

/// Records until dropped, then finishes the file.
pub struct Recorder {
    shared: Arc<(Mutex<Slot>, Condvar)>,
    thread: Option<std::thread::JoinHandle<Result<PathBuf>>>,
}

#[derive(Default)]
struct Slot {
    /// Newest striped frame not yet taken, with its arrival time.
    frame: Option<(Vec<u8>, Instant)>,
    done: bool,
}

impl Recorder {
    /// Start recording to `path` (an `.mp4`).
    pub fn start(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
        let shared = Arc::new((Mutex::new(Slot::default()), Condvar::new()));
        let s2 = shared.clone();
        let path = path.to_path_buf();
        let thread = std::thread::Builder::new().name("tether-record".into()).spawn(move || run(file, path, s2))?;
        Ok(Self { shared, thread: Some(thread) })
    }

    /// Offer a striped frame (as sent over the network). Every frame must be
    /// offered, since each builds on the last; only the decode is shared.
    pub fn push(&self, data: &[u8]) {
        let (m, cv) = &*self.shared;
        let mut s = m.lock().unwrap();
        // Frames waiting are kept length-prefixed in one buffer: all are
        // decoded, in order, but only the newest picture is encoded.
        match &mut s.frame {
            Some((buf, _)) => {
                buf.extend_from_slice(&(data.len() as u32).to_be_bytes());
                buf.extend_from_slice(data);
            }
            None => {
                let mut buf = (data.len() as u32).to_be_bytes().to_vec();
                buf.extend_from_slice(data);
                s.frame = Some((buf, Instant::now()));
            }
        }
        cv.notify_one();
    }

    /// Stop and finish the file; returns where it is.
    pub fn finish(mut self) -> Result<PathBuf> {
        self.stop()
    }

    fn stop(&mut self) -> Result<PathBuf> {
        {
            let (m, cv) = &*self.shared;
            m.lock().unwrap().done = true;
            cv.notify_one();
        }
        match self.thread.take() {
            Some(t) => t.join().map_err(|_| anyhow::anyhow!("recorder crashed"))?,
            None => bail!("already finished"),
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if self.thread.is_some() {
            let _ = self.stop();
        }
    }
}

/// One encoder for the whole picture: hardware if possible, else OpenH264.
enum Enc {
    Hw(tether_hwcodec::HwEncoder),
    Sw(super::H264Encoder),
}

impl Enc {
    fn new(w: u32, h: u32) -> Result<Self> {
        let bps = super::default_bitrate(w, h, 30);
        match tether_hwcodec::HwEncoder::new(w, h, 30, bps) {
            Ok(e) => Ok(Self::Hw(e)),
            Err(_) => Ok(Self::Sw(super::H264Encoder::new(w, h, 30, bps)?)),
        }
    }

    fn encode(&mut self, img: &RgbaImage, key: bool) -> Result<Option<(Vec<u8>, bool)>> {
        use super::VideoEncoder;
        Ok(match self {
            Self::Hw(e) => e.encode_rgba(&img.data, key)?.map(|f| (f.data, f.keyframe)),
            Self::Sw(e) => {
                if key {
                    e.request_keyframe();
                }
                e.encode(img)?.map(|f| (f.data, f.keyframe))
            }
        })
    }
}

/// Split Annex-B into NAL units (without start codes).
pub fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut i = 0;
    let mut start = None;
    while i + 3 <= data.len() {
        let sc3 = data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1;
        if sc3 {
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

fn run(file: std::fs::File, path: PathBuf, shared: Arc<(Mutex<Slot>, Condvar)>) -> Result<PathBuf> {
    let mut dec = StripedDecoder::new()?;
    let mut enc: Option<(Enc, u32, u32)> = None;
    let mut mp4: Option<mp4::Mp4Writer<std::io::BufWriter<std::fs::File>>> = None;
    let mut file = Some(file);
    let started = Instant::now();
    let mut last_ms: Option<u64> = None;
    let mut pending: Option<(Vec<u8>, bool, u64)> = None;
    let mut last_key = Instant::now();
    loop {
        let (batch, at, done) = {
            let (m, cv) = &*shared;
            let mut s = m.lock().unwrap();
            while s.frame.is_none() && !s.done {
                s = cv.wait(s).unwrap();
            }
            match s.frame.take() {
                Some((b, at)) => (Some(b), at, s.done),
                None => (None, Instant::now(), true),
            }
        };
        if let Some(batch) = batch {
            // Decode every frame in order; keep the last picture.
            let mut pic = None;
            let mut r = &batch[..];
            while r.len() >= 4 {
                let n = u32::from_be_bytes(r[..4].try_into().unwrap()) as usize;
                if r.len() < 4 + n {
                    break;
                }
                if let Ok(Some(p)) = dec.decode(&r[4..4 + n]) {
                    pic = Some(p);
                }
                r = &r[4 + n..];
            }
            if let Some(img) = pic {
                // The file keeps the first size; later sizes are scaled to it.
                if enc.is_none() {
                    enc = Some((Enc::new(img.width, img.height)?, img.width, img.height));
                }
                let (e, w, h) = enc.as_mut().unwrap();
                let img = if (img.width, img.height) != (*w, *h) { super::resize(&img, *w, *h) } else { img };
                let key = mp4.is_none() || last_key.elapsed().as_secs() >= 4;
                if let Some((data, is_key)) = e.encode(&img, key)? {
                    if is_key {
                        last_key = Instant::now();
                    }
                    let ms = at.duration_since(started).as_millis() as u64;
                    if mp4.is_none() {
                        // The first keyframe carries the SPS and PPS.
                        let units = nal_units(&data);
                        let sps = units.iter().find(|u| !u.is_empty() && u[0] & 0x1f == 7).map(|u| u.to_vec());
                        let pps = units.iter().find(|u| !u.is_empty() && u[0] & 0x1f == 8).map(|u| u.to_vec());
                        if let (Some(sps), Some(pps), Some(f)) = (sps, pps, file.take()) {
                            let cfg = mp4::Mp4Config {
                                major_brand: str::parse("isom").unwrap(),
                                minor_version: 512,
                                compatible_brands: vec![str::parse("isom").unwrap(), str::parse("iso2").unwrap(), str::parse("avc1").unwrap(), str::parse("mp41").unwrap()],
                                timescale: 1000,
                            };
                            let mut wr = mp4::Mp4Writer::write_start(std::io::BufWriter::new(f), &cfg)?;
                            wr.add_track(&mp4::TrackConfig {
                                track_type: mp4::TrackType::Video,
                                timescale: 1000,
                                language: "und".into(),
                                media_conf: mp4::MediaConfig::AvcConfig(mp4::AvcConfig { width: *w as u16, height: *h as u16, seq_param_set: sps, pic_param_set: pps }),
                            })?;
                            mp4 = Some(wr);
                        }
                    }
                    if let Some(wr) = mp4.as_mut() {
                        // Each sample lasts until the next one starts.
                        if let Some((bytes, sync, start)) = pending.take() {
                            write(wr, bytes, sync, start, ms)?;
                        }
                        pending = Some((avcc(&data), is_key, ms));
                        last_ms = Some(ms);
                    }
                }
            }
        }
        if done {
            break;
        }
    }
    let Some(mut wr) = mp4 else { bail!("nothing was recorded") };
    if let Some((bytes, sync, start)) = pending.take() {
        let end = last_ms.unwrap_or(start).max(start) + 33;
        write(&mut wr, bytes, sync, start, end)?;
    }
    wr.write_end()?;
    Ok(path)
}

fn write(wr: &mut mp4::Mp4Writer<std::io::BufWriter<std::fs::File>>, bytes: Vec<u8>, is_sync: bool, start: u64, end: u64) -> Result<()> {
    let duration = (end.saturating_sub(start)).clamp(1, 10_000) as u32;
    wr.write_sample(1, &mp4::Mp4Sample { start_time: start, duration, rendering_offset: 0, is_sync, bytes: bytes.into() })?;
    Ok(())
}

/// Annex-B frame to MP4 sample bytes: 4-byte lengths, no SPS/PPS.
fn avcc(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    for u in nal_units(data) {
        if u.is_empty() || matches!(u[0] & 0x1f, 7 | 8) {
            continue;
        }
        out.extend_from_slice(&(u.len() as u32).to_be_bytes());
        out.extend_from_slice(u);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{StripedEncoder, VideoEncoder};

    #[test]
    fn splits_annexb() {
        let d = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 4, 5];
        assert_eq!(nal_units(&d), vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 4, 5][..]]);
    }

    #[test]
    fn records_a_playable_mp4() {
        let dir = std::env::temp_dir().join(format!("tether-rec-{}", std::process::id()));
        let path = dir.join("test.mp4");
        let (w, h) = (320, 240);
        let mut enc = StripedEncoder::with_hardware(w, h, 30, 2_000_000, false).unwrap();
        let rec = Recorder::start(&path).unwrap();
        for t in 0..10u8 {
            let mut img = RgbaImage::new(w, h);
            for (i, p) in img.data.chunks_exact_mut(4).enumerate() {
                p.copy_from_slice(&[(i as u8).wrapping_add(t * 20), 90, 200, 255]);
            }
            if let Some(f) = enc.encode(&img).unwrap() {
                rec.push(&f.data);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let out = rec.finish().unwrap();
        let bytes = std::fs::read(&out).unwrap();
        let r = mp4::Mp4Reader::read_header(std::io::Cursor::new(&bytes), bytes.len() as u64).unwrap();
        let track = r.tracks().values().next().unwrap();
        assert_eq!((track.width(), track.height()), (w as u16, h as u16));
        assert!(track.sample_count() >= 1);
        let _ = std::fs::remove_dir_all(dir);
    }
}
