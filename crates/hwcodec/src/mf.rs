//! Media Foundation hardware H.264 encoder (NVENC, Quick Sync, AMF behind
//! the same interface), fed NV12 from system memory.
//!
//! Hardware encoder MFTs are asynchronous: they say when they want input
//! (`METransformNeedInput`) and when output is ready (`METransformHaveOutput`).
//! [`MfEncoder::encode_rgba`] feeds one frame and waits briefly for its
//! output; with low-latency mode on, that is one frame in, one frame out.

use super::HwFrame;
use anyhow::{anyhow, bail, Context, Result};
use std::time::{Duration, Instant};
use windows::core::{Interface, GUID};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::Variant::VARIANT;

/// How long to wait for the encoder to hand back a frame.
const OUTPUT_WAIT: Duration = Duration::from_millis(60);

pub struct MfEncoder {
    mft: IMFTransform,
    events: IMFMediaEventGenerator,
    codec: Option<ICodecAPI>,
    width: u32,
    height: u32,
    fps: u32,
    n: i64,
    /// Inputs the encoder has asked for and not been given yet.
    credits: u32,
    provides_samples: bool,
    nv12: Vec<u8>,
}

// The transform is only used from one thread at a time, in the MTA.
unsafe impl Send for MfEncoder {}

fn pack(a: u32, b: u32) -> u64 {
    ((a as u64) << 32) | b as u64
}

fn startup() -> Result<()> {
    static STARTED: std::sync::OnceLock<std::result::Result<(), String>> = std::sync::OnceLock::new();
    STARTED
        .get_or_init(|| {
            // SAFETY: process-wide initialisation, done once.
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.map_err(|e| format!("Media Foundation unavailable: {e}"))
        })
        .clone()
        .map_err(|e| anyhow!(e))
}

impl MfEncoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate: u32) -> Result<Self> {
        if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
            bail!("video size must be even and non-zero, got {width}x{height}");
        }
        // SAFETY: COM and Media Foundation calls on objects we own.
        unsafe {
            // This thread may already be in an apartment; either is fine.
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            startup()?;
            let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
            let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
            let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input),
                Some(&output),
                &mut list,
                &mut count,
            )
            .context("listing video encoders")?;
            let activates: Vec<Option<IMFActivate>> = if list.is_null() { Vec::new() } else { std::slice::from_raw_parts_mut(list, count as usize).iter_mut().map(|a| a.take()).collect() };
            if !list.is_null() {
                windows::Win32::System::Com::CoTaskMemFree(Some(list as *const _));
            }
            let mut last = anyhow!("no hardware H.264 encoder found");
            for a in activates.into_iter().flatten() {
                match Self::start(&a, width, height, fps, bitrate) {
                    Ok(e) => return Ok(e),
                    Err(e) => {
                        let _ = a.ShutdownObject();
                        last = e;
                    }
                }
            }
            Err(last)
        }
    }

    unsafe fn start(a: &IMFActivate, width: u32, height: u32, fps: u32, bitrate: u32) -> Result<Self> {
        let mft: IMFTransform = a.ActivateObject().context("starting the encoder")?;
        let attrs = mft.GetAttributes().context("encoder attributes")?;
        if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
            attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
        }
        let events: IMFMediaEventGenerator = mft.cast().context("encoder is not asynchronous")?;
        let codec: Option<ICodecAPI> = mft.cast().ok();
        let fps = fps.max(1);
        if let Some(c) = &codec {
            let set = |k: &GUID, v: VARIANT| {
                let _ = c.SetValue(k, &v);
            };
            set(&CODECAPI_AVLowLatencyMode, VARIANT::from(true));
            set(&CODECAPI_AVEncCommonRateControlMode, VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32));
            set(&CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(bitrate));
            // No B-frames, and keyframes only when asked for.
            set(&CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32));
            set(&CODECAPI_AVEncMPVGOPSize, VARIANT::from(0u32));
        }

        let out = MFCreateMediaType()?;
        out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
        out.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height))?;
        out.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
        out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
        out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base.0 as u32)?;
        mft.SetOutputType(0, &out, 0).context("encoder refused H.264 at this size")?;

        let inp = MFCreateMediaType()?;
        inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        inp.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        inp.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height))?;
        inp.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
        inp.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
        inp.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        mft.SetInputType(0, &inp, 0).context("encoder refused NV12 input")?;

        let info = mft.GetOutputStreamInfo(0)?;
        let provides_samples = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32) != 0;
        mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        tracing::info!("hardware video encoder: Media Foundation, {width}x{height}");
        Ok(Self {
            mft,
            events,
            codec,
            width,
            height,
            fps,
            n: 0,
            credits: 0,
            provides_samples,
            nv12: vec![0; (width * height * 3 / 2) as usize],
        })
    }

    pub fn set_bitrate(&mut self, bps: u32) {
        if let Some(c) = &self.codec {
            // SAFETY: COM call on our encoder.
            let _ = unsafe { c.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bps)) };
        }
    }

    pub fn encode_rgba(&mut self, rgba: &[u8], keyframe: bool) -> Result<Option<HwFrame>> {
        let (w, h) = (self.width as usize, self.height as usize);
        if rgba.len() != w * h * 4 {
            bail!("frame is {} bytes, expected {}", rgba.len(), w * h * 4);
        }
        rgba_to_nv12(rgba, w, h, &mut self.nv12);
        // SAFETY: COM calls on our encoder; buffers are locked while written.
        unsafe {
            let buf = MFCreateMemoryBuffer(self.nv12.len() as u32)?;
            let mut p = std::ptr::null_mut();
            buf.Lock(&mut p, None, None)?;
            std::ptr::copy_nonoverlapping(self.nv12.as_ptr(), p, self.nv12.len());
            buf.Unlock()?;
            buf.SetCurrentLength(self.nv12.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buf)?;
            let dur = 10_000_000 / self.fps as i64;
            sample.SetSampleTime(self.n * dur)?;
            sample.SetSampleDuration(dur)?;
            self.n += 1;
            if keyframe {
                if let Some(c) = &self.codec {
                    let _ = c.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32));
                }
            }

            // Wait for the encoder to want input, then for its output.
            let mut out: Option<HwFrame> = None;
            let mut fed = false;
            let start = Instant::now();
            loop {
                if self.credits > 0 && !fed {
                    self.mft.ProcessInput(0, &sample, 0).context("encoder input")?;
                    self.credits -= 1;
                    fed = true;
                }
                let ev = match self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    Ok(ev) => ev,
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                        if (fed && out.is_some()) || start.elapsed() > OUTPUT_WAIT {
                            break;
                        }
                        std::thread::sleep(Duration::from_micros(500));
                        continue;
                    }
                    Err(e) => return Err(e).context("encoder events"),
                };
                let kind = ev.GetType()?;
                if kind == METransformNeedInput.0 as u32 {
                    self.credits += 1;
                    if fed && out.is_none() {
                        // It buffered this frame; output comes later.
                        continue;
                    }
                } else if kind == METransformHaveOutput.0 as u32 {
                    if let Some(f) = self.pull()? {
                        match &mut out {
                            Some(o) => {
                                o.data.extend_from_slice(&f.data);
                                o.keyframe &= f.keyframe;
                            }
                            None => out = Some(f),
                        }
                    }
                    if fed {
                        break;
                    }
                }
            }
            Ok(out)
        }
    }

    unsafe fn pull(&mut self) -> Result<Option<HwFrame>> {
        let sample = if self.provides_samples {
            None
        } else {
            let info = self.mft.GetOutputStreamInfo(0)?;
            let s = MFCreateSample()?;
            s.AddBuffer(&MFCreateMemoryBuffer(info.cbSize.max(1 << 20))?)?;
            Some(s)
        };
        let mut buffers = [MFT_OUTPUT_DATA_BUFFER { dwStreamID: 0, pSample: std::mem::ManuallyDrop::new(sample), dwStatus: 0, pEvents: std::mem::ManuallyDrop::new(None) }];
        let mut status = 0u32;
        let r = self.mft.ProcessOutput(0, &mut buffers, &mut status);
        let sample = std::mem::ManuallyDrop::take(&mut buffers[0].pSample);
        drop(std::mem::ManuallyDrop::take(&mut buffers[0].pEvents));
        if let Err(e) = r {
            if e.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                let t = self.mft.GetOutputAvailableType(0, 0)?;
                self.mft.SetOutputType(0, &t, 0)?;
                return Ok(None);
            }
            if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT {
                return Ok(None);
            }
            return Err(e).context("encoder output");
        }
        let Some(sample) = sample else { return Ok(None) };
        let keyframe = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
        let buf = sample.ConvertToContiguousBuffer()?;
        let mut p = std::ptr::null_mut();
        let mut len = 0u32;
        buf.Lock(&mut p, None, Some(&mut len))?;
        let data = std::slice::from_raw_parts(p, len as usize).to_vec();
        buf.Unlock()?;
        if data.is_empty() {
            return Ok(None);
        }
        Ok(Some(HwFrame { data, keyframe }))
    }
}

impl Drop for MfEncoder {
    fn drop(&mut self) {
        // SAFETY: tell the encoder the stream is over before releasing it.
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(s) = self.mft.cast::<IMFShutdown>() {
                let _ = s.Shutdown();
            }
        }
    }
}

/// RGBA to NV12 (BT.601 limited range, as Tether's decoder expects).
pub fn rgba_to_nv12(src: &[u8], w: usize, h: usize, out: &mut [u8]) {
    let (y_plane, uv) = out.split_at_mut(w * h);
    let luma = |p: &[u8]| (((66 * p[0] as i32 + 129 * p[1] as i32 + 25 * p[2] as i32 + 128) >> 8) + 16) as u8;
    for row in 0..h / 2 {
        let top = &src[row * 2 * w * 4..(row * 2 + 1) * w * 4];
        let bot = &src[(row * 2 + 1) * w * 4..(row * 2 + 2) * w * 4];
        let (yt, yb) = y_plane[row * 2 * w..(row * 2 + 2) * w].split_at_mut(w);
        let uvrow = &mut uv[row * w..(row + 1) * w];
        for x in 0..w / 2 {
            let (t0, t1, b0, b1) = (&top[x * 8..x * 8 + 4], &top[x * 8 + 4..x * 8 + 8], &bot[x * 8..x * 8 + 4], &bot[x * 8 + 4..x * 8 + 8]);
            yt[x * 2] = luma(t0);
            yt[x * 2 + 1] = luma(t1);
            yb[x * 2] = luma(b0);
            yb[x * 2 + 1] = luma(b1);
            let r = t0[0] as i32 + t1[0] as i32 + b0[0] as i32 + b1[0] as i32;
            let g = t0[1] as i32 + t1[1] as i32 + b0[1] as i32 + b1[1] as i32;
            let b = t0[2] as i32 + t1[2] as i32 + b0[2] as i32 + b1[2] as i32;
            uvrow[x * 2] = (((-38 * r - 74 * g + 112 * b + 512) >> 10) + 128).clamp(0, 255) as u8;
            uvrow[x * 2 + 1] = (((112 * r - 94 * g - 18 * b + 512) >> 10) + 128).clamp(0, 255) as u8;
        }
    }
}
