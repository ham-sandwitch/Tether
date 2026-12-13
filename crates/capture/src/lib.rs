//! Screen capture for remote desktop.
//!
//! Windows and macOS use `xcap`'s video recorder (DXGI duplication /
//! Windows.Graphics.Capture on Windows, ScreenCaptureKit on macOS). Other
//! platforms get [`TestPattern`], which is also what the tests use.

use anyhow::Result;
use std::time::Duration;
pub use tether_codec::RgbaImage;
use tether_proto::DisplayInfo;

/// Where a display sits on the desktop, in the units the platform's input
/// API expects, so a normalized pointer position can be mapped onto it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayGeometry {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl DisplayGeometry {
    /// Map a normalized position (0..1) to absolute coordinates.
    pub fn to_absolute(&self, nx: f32, ny: f32) -> (i32, i32) {
        let nx = nx.clamp(0.0, 1.0);
        let ny = ny.clamp(0.0, 1.0);
        let x = self.x + (nx * (self.width.saturating_sub(1)) as f32).round() as i32;
        let y = self.y + (ny * (self.height.saturating_sub(1)) as f32).round() as i32;
        (x, y)
    }
}

/// A running capture of one display.
pub trait ScreenSource: Send {
    /// Wait up to `timeout` for the next frame. `Ok(None)` means nothing
    /// changed on screen in that time.
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<RgbaImage>>;
    fn geometry(&self) -> DisplayGeometry;
    fn info(&self) -> DisplayInfo;
}

/// Moving test image; used on platforms without a capture backend.
pub struct TestPattern {
    w: u32,
    h: u32,
    t: u32,
    interval: Duration,
}

impl TestPattern {
    pub fn new(w: u32, h: u32, fps: u32) -> Self {
        Self { w, h, t: 0, interval: Duration::from_secs(1) / fps.max(1) }
    }
}

impl ScreenSource for TestPattern {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<RgbaImage>> {
        std::thread::sleep(self.interval.min(timeout));
        self.t += 1;
        let mut img = RgbaImage::new(self.w, self.h);
        let bar = (self.t * 8) % self.w;
        for y in 0..self.h {
            for x in 0..self.w {
                let i = ((y * self.w + x) * 4) as usize;
                let on = x >= bar && x < bar + 40;
                img.data[i] = if on { 255 } else { (x * 255 / self.w) as u8 };
                img.data[i + 1] = (y * 255 / self.h) as u8;
                img.data[i + 2] = if on { 255 } else { 90 };
                img.data[i + 3] = 255;
            }
        }
        Ok(Some(img))
    }
    fn geometry(&self) -> DisplayGeometry {
        DisplayGeometry { x: 0, y: 0, width: self.w, height: self.h }
    }
    fn info(&self) -> DisplayInfo {
        DisplayInfo { id: 0, name: "Test pattern".into(), width: self.w, height: self.h, primary: true, frame: tether_proto::Frame { x: 0, y: 0, w: self.w, h: self.h } }
    }
}

/// Displays attached to this machine.
pub fn displays() -> Result<Vec<(DisplayInfo, DisplayGeometry)>> {
    imp::displays()
}

/// Start capturing `display` (the primary display when `None`).
pub fn open(display: Option<u32>, fps: u32) -> Result<Box<dyn ScreenSource>> {
    imp::open(display, fps)
}

/// Whether this process may capture the screen. On macOS this checks (and
/// on first call prompts for) the Screen Recording permission.
pub fn has_permission() -> bool {
    imp::has_permission()
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
mod imp {
    use super::*;
    use anyhow::{anyhow, Context};
    use xcap::{Monitor, VideoRecorderOptions};

    fn describe(m: &Monitor) -> Result<(DisplayInfo, DisplayGeometry)> {
        let geo = DisplayGeometry { x: m.x()?, y: m.y()?, width: m.width()?, height: m.height()? };
        // The size in real pixels: macOS reports points, which are half the
        // pixels on a Retina screen. (Windows already reports pixels.) A
        // viewer asks for video this size, so a Retina Mac gets full detail.
        #[cfg(target_os = "macos")]
        let scale = m.scale_factor().unwrap_or(1.0).max(1.0) as f64;
        #[cfg(not(target_os = "macos"))]
        let scale = 1.0f64;
        let info = DisplayInfo {
            id: m.id()?,
            name: m.friendly_name().or_else(|_| m.name()).unwrap_or_default(),
            width: (geo.width as f64 * scale).round() as u32,
            height: (geo.height as f64 * scale).round() as u32,
            primary: m.is_primary().unwrap_or(false),
            frame: tether_proto::Frame { x: geo.x, y: geo.y, w: geo.width, h: geo.height },
        };
        Ok((info, geo))
    }

    pub fn displays() -> Result<Vec<(DisplayInfo, DisplayGeometry)>> {
        Monitor::all()?.iter().map(describe).collect()
    }

    struct XcapSource {
        _recorder: xcap::VideoRecorder,
        frames: xcap::FrameReceiver,
        info: DisplayInfo,
        geo: DisplayGeometry,
    }

    // The recorder's platform handles are only touched from the capture thread.
    unsafe impl Send for XcapSource {}

    impl ScreenSource for XcapSource {
        fn next_frame(&mut self, timeout: Duration) -> Result<Option<RgbaImage>> {
            // Drain to the newest frame so latency never builds up.
            let mut latest = match self.frames.recv_timeout(timeout) {
                Ok(f) => f,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => return Ok(None),
                Err(e) => return Err(anyhow!("capture stopped: {e}")),
            };
            while let Ok(f) = self.frames.try_recv() {
                latest = f;
            }
            if latest.raw.is_empty() {
                return Ok(None); // HDR-only frame; we request SDR so this is rare
            }
            Ok(Some(RgbaImage { width: latest.width, height: latest.height, data: latest.raw }))
        }
        fn geometry(&self) -> DisplayGeometry {
            self.geo
        }
        fn info(&self) -> DisplayInfo {
            self.info.clone()
        }
    }

    pub fn open(display: Option<u32>, fps: u32) -> Result<Box<dyn ScreenSource>> {
        let monitors = Monitor::all()?;
        let m = match display {
            Some(id) => monitors.into_iter().find(|m| m.id().ok() == Some(id)).context("display not found")?,
            None => monitors
                .iter()
                .find(|m| m.is_primary().unwrap_or(false))
                .cloned()
                .or_else(|| Monitor::all().ok()?.into_iter().next())
                .context("no displays")?,
        };
        let (info, geo) = describe(&m)?;
        // No pointer in the picture: the viewer shows its own, which moves
        // instantly instead of a network round trip behind.
        // Tether's own window belongs in the picture: xcap leaves it out by
        // default on macOS, yet clicks on that spot would still land on it.
        let opts = VideoRecorderOptions::default().fps(fps).captures_cursor(false).excludes_own_windows(false).channel_capacity(2);
        let (recorder, frames) = m.video_recorder_with_options(opts)?;
        recorder.start()?;
        Ok(Box::new(XcapSource { _recorder: recorder, frames, info, geo }))
    }

    #[cfg(target_os = "macos")]
    pub fn has_permission() -> bool {
        #[link(name = "CoreGraphics", kind = "framework")]
        extern "C" {
            fn CGPreflightScreenCaptureAccess() -> bool;
            fn CGRequestScreenCaptureAccess() -> bool;
        }
        unsafe { CGPreflightScreenCaptureAccess() || CGRequestScreenCaptureAccess() }
    }

    #[cfg(target_os = "windows")]
    pub fn has_permission() -> bool {
        true
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod imp {
    use super::*;

    pub fn displays() -> Result<Vec<(DisplayInfo, DisplayGeometry)>> {
        let t = TestPattern::new(1280, 720, 30);
        Ok(vec![(t.info(), t.geometry())])
    }

    pub fn open(_display: Option<u32>, fps: u32) -> Result<Box<dyn ScreenSource>> {
        Ok(Box::new(TestPattern::new(1280, 720, fps)))
    }

    pub fn has_permission() -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry_maps_normalized_points() {
        let g = DisplayGeometry { x: -1920, y: 0, width: 1920, height: 1080 };
        assert_eq!(g.to_absolute(0.0, 0.0), (-1920, 0));
        assert_eq!(g.to_absolute(1.0, 1.0), (-1, 1079));
        assert_eq!(g.to_absolute(2.0, -1.0), (-1, 0));
    }

    #[test]
    fn test_pattern_produces_frames() {
        let mut t = TestPattern::new(64, 32, 120);
        let f = t.next_frame(Duration::from_millis(50)).unwrap().unwrap();
        assert_eq!(f.data.len(), 64 * 32 * 4);
    }
}
