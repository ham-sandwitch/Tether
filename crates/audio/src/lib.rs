//! System audio for remote desktop: capture what this computer is playing
//! (loopback) and play what the other computer is playing.
//!
//! * Capture: WASAPI loopback on Windows; a Core Audio process tap on macOS
//!   14.6 and later (asks for System Audio Recording the first time).
//! * Playback: the default output device, through a small jitter buffer.
//!
//! Audio goes over the LAN as 16-bit PCM, about 1.5 Mbit/s for stereo at
//! 48 kHz, so there is no codec to add delay.

use anyhow::Result;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// A block of interleaved samples.
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    pub rate: u32,
    pub channels: u16,
    pub samples: Vec<i16>,
}

/// Keeps capture running until dropped.
pub struct Capture {
    _stop: std::sync::mpsc::Sender<()>,
}

/// Capture what this computer plays, in blocks of about 10 ms.
pub fn start_capture(on_block: impl FnMut(Block) + Send + 'static) -> Result<Capture> {
    imp::start_capture(Box::new(on_block))
}

/// Plays blocks from the other computer.
pub struct Player {
    shared: Arc<Mutex<Jitter>>,
    _stop: std::sync::mpsc::Sender<()>,
}

impl Player {
    pub fn new() -> Result<Self> {
        let shared = Arc::new(Mutex::new(Jitter { priming: true, ..Jitter::default() }));
        let stop = imp::start_playback(shared.clone())?;
        Ok(Self { shared, _stop: stop })
    }

    pub fn push(&self, b: &Block) {
        self.shared.lock().unwrap().push(b);
    }
}

/// Resamples incoming blocks to the output device's rate and channel
/// count, holding about [`Jitter::TARGET_MS`] of sound.
#[derive(Default)]
pub struct Jitter {
    /// Output format, set by the playback side.
    pub out_rate: u32,
    pub out_channels: u16,
    queue: VecDeque<f32>,
    /// Waiting to fill up before starting (after a gap).
    priming: bool,
    /// Fractional read position between input frames, for resampling.
    phase: f64,
    last: Vec<f32>,
}

impl Jitter {
    /// Buffered sound before playing starts.
    pub const TARGET_MS: u32 = 40;
    /// More than this and the oldest is dropped (catch up after a stall).
    pub const MAX_MS: u32 = 150;

    fn frames(&self, ms: u32) -> usize {
        (self.out_rate as usize * ms as usize / 1000) * self.out_channels.max(1) as usize
    }

    pub fn push(&mut self, b: &Block) {
        if self.out_rate == 0 || b.rate == 0 || b.channels == 0 {
            return;
        }
        let (ic, oc) = (b.channels as usize, self.out_channels.max(1) as usize);
        let frames = b.samples.len() / ic;
        let frame = |i: usize, c: usize| -> f32 {
            // Map output channel to input: same index, or fold to mono.
            let ch = if c < ic { c } else { c % ic };
            b.samples[i * ic + ch] as f32 / 32768.0
        };
        // Linear resampling from b.rate to out_rate.
        let step = b.rate as f64 / self.out_rate as f64;
        if self.last.len() != oc {
            self.last = vec![0.0; oc];
        }
        let mut pos = self.phase;
        while pos < frames as f64 {
            let i = pos.floor() as usize;
            let t = (pos - i as f64) as f32;
            for c in 0..oc {
                let a = if i == 0 { self.last[c] } else { frame(i - 1, c) };
                let b2 = frame(i, c);
                self.queue.push_back(a + (b2 - a) * t);
            }
            pos += step;
        }
        self.phase = pos - frames as f64;
        if frames > 0 {
            for c in 0..oc {
                self.last[c] = frame(frames - 1, c);
            }
        }
        let max = self.frames(Self::MAX_MS);
        while self.queue.len() > max {
            self.queue.pop_front();
        }
    }

    /// Fill `out` (interleaved, output format); silence when empty.
    pub fn pull(&mut self, out: &mut [f32]) {
        if self.priming && self.queue.len() < self.frames(Self::TARGET_MS) {
            out.fill(0.0);
            return;
        }
        self.priming = false;
        for s in out.iter_mut() {
            match self.queue.pop_front() {
                Some(v) => *s = v,
                None => {
                    *s = 0.0;
                    self.priming = true;
                }
            }
        }
    }

    pub fn buffered(&self) -> usize {
        self.queue.len()
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
mod imp {
    use super::*;
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::SampleFormat;

    type OnBlock = Box<dyn FnMut(Block) + Send>;

    pub fn start_capture(mut on_block: OnBlock) -> Result<Capture> {
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        // Streams are kept on their own thread until the guard drops.
        std::thread::Builder::new().name("tether-audio-in".into()).spawn(move || {
            let r = (|| -> Result<cpal::Stream> {
                let host = cpal::default_host();
                let dev = host.default_output_device().ok_or_else(|| anyhow::anyhow!("no audio output device"))?;
                let sc = dev.default_output_config()?;
                let cfg = sc.config();
                let (rate, channels) = (cfg.sample_rate, cfg.channels);
                // About 10 ms per block.
                let block = (rate as usize / 100).max(1) * channels as usize;
                let mut acc: Vec<i16> = Vec::with_capacity(block * 2);
                let mut emit = move |acc: &mut Vec<i16>| {
                    while acc.len() >= block {
                        let rest = acc.split_off(block);
                        on_block(Block { rate, channels, samples: std::mem::replace(acc, rest) });
                    }
                };
                let err = |e| tracing::warn!("audio capture: {e}");
                let stream = match sc.sample_format() {
                    SampleFormat::F32 => dev.build_input_stream(
                        cfg,
                        move |d: &[f32], _: &_| {
                            acc.extend(d.iter().map(|v| (v.clamp(-1.0, 1.0) * 32767.0) as i16));
                            emit(&mut acc);
                        },
                        err,
                        None,
                    )?,
                    SampleFormat::I16 => dev.build_input_stream(
                        cfg,
                        move |d: &[i16], _: &_| {
                            acc.extend_from_slice(d);
                            emit(&mut acc);
                        },
                        err,
                        None,
                    )?,
                    SampleFormat::I32 => dev.build_input_stream(
                        cfg,
                        move |d: &[i32], _: &_| {
                            acc.extend(d.iter().map(|v| (v >> 16) as i16));
                            emit(&mut acc);
                        },
                        err,
                        None,
                    )?,
                    f => anyhow::bail!("unsupported audio format {f:?}"),
                };
                stream.play()?;
                Ok(stream)
            })();
            match r {
                Ok(stream) => {
                    let _ = ready_tx.send(Ok(()));
                    let _ = stop_rx.recv();
                    drop(stream);
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(format!("{e:#}")));
                }
            }
        })?;
        // Never hold up the caller for long (a permission prompt can block).
        ready_rx.recv_timeout(std::time::Duration::from_secs(3)).map_err(|_| anyhow::anyhow!("system audio capture didn't start"))?.map_err(|e| anyhow::anyhow!("system audio capture: {e}"))?;
        Ok(Capture { _stop: stop_tx })
    }

    pub fn start_playback(shared: Arc<Mutex<Jitter>>) -> Result<std::sync::mpsc::Sender<()>> {
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        std::thread::Builder::new().name("tether-audio-out".into()).spawn(move || {
            let r = (|| -> Result<cpal::Stream> {
                let host = cpal::default_host();
                let dev = host.default_output_device().ok_or_else(|| anyhow::anyhow!("no audio output device"))?;
                let sc = dev.default_output_config()?;
                let cfg = sc.config();
                {
                    let mut j = shared.lock().unwrap();
                    j.out_rate = cfg.sample_rate;
                    j.out_channels = cfg.channels;
                }
                let err = |e| tracing::warn!("audio playback: {e}");
                let mut tmp: Vec<f32> = Vec::new();
                let stream = match sc.sample_format() {
                    SampleFormat::F32 => {
                        let j = shared.clone();
                        dev.build_output_stream(cfg, move |d: &mut [f32], _: &_| j.lock().unwrap().pull(d), err, None)?
                    }
                    SampleFormat::I16 => {
                        let j = shared.clone();
                        dev.build_output_stream(
                            cfg,
                            move |d: &mut [i16], _: &_| {
                                tmp.resize(d.len(), 0.0);
                                j.lock().unwrap().pull(&mut tmp);
                                for (o, v) in d.iter_mut().zip(&tmp) {
                                    *o = (v.clamp(-1.0, 1.0) * 32767.0) as i16;
                                }
                            },
                            err,
                            None,
                        )?
                    }
                    f => anyhow::bail!("unsupported audio format {f:?}"),
                };
                stream.play()?;
                Ok(stream)
            })();
            match r {
                Ok(stream) => {
                    let _ = ready_tx.send(Ok(()));
                    let _ = stop_rx.recv();
                    drop(stream);
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(format!("{e:#}")));
                }
            }
        })?;
        ready_rx.recv_timeout(std::time::Duration::from_secs(3)).map_err(|_| anyhow::anyhow!("audio playback didn't start"))?.map_err(|e| anyhow::anyhow!("audio playback: {e}"))?;
        Ok(stop_tx)
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod imp {
    use super::*;

    pub fn start_capture(_on_block: Box<dyn FnMut(Block) + Send>) -> Result<Capture> {
        anyhow::bail!("system audio is only available on Windows and macOS")
    }

    pub fn start_playback(_shared: Arc<Mutex<Jitter>>) -> Result<std::sync::mpsc::Sender<()>> {
        anyhow::bail!("audio playback is only available on Windows and macOS")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jitter(rate: u32, ch: u16) -> Jitter {
        Jitter { out_rate: rate, out_channels: ch, priming: true, ..Default::default() }
    }

    #[test]
    fn waits_to_fill_then_plays_in_order() {
        let mut j = jitter(1000, 1);
        let mut out = [1.0f32; 10];
        j.push(&Block { rate: 1000, channels: 1, samples: vec![16384; 20] });
        j.pull(&mut out);
        assert!(out.iter().all(|v| *v == 0.0), "not enough buffered yet");
        j.push(&Block { rate: 1000, channels: 1, samples: vec![16384; 30] });
        j.pull(&mut out);
        assert!(out[1..].iter().all(|v| (*v - 0.5).abs() < 1e-3));
    }

    #[test]
    fn resamples_and_maps_channels() {
        let mut j = jitter(48_000, 2);
        j.push(&Block { rate: 24_000, channels: 1, samples: vec![1000; 240] });
        // 10 ms at 24 kHz mono becomes about 10 ms at 48 kHz stereo.
        let n = j.buffered();
        assert!((950..=970).contains(&n), "{n}");
    }

    #[test]
    fn drops_the_oldest_after_a_stall() {
        let mut j = jitter(1000, 1);
        for _ in 0..50 {
            j.push(&Block { rate: 1000, channels: 1, samples: vec![0; 10] });
        }
        assert!(j.buffered() <= 150);
    }
}
