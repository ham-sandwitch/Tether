//! Using this Mac with its lid closed (Settings: "Keep running with the
//! lid closed").
//!
//! Two parts: while another computer is connected, lid-close sleep is
//! switched off ([`start`]); and while one is viewing with the lid shut, a
//! virtual screen the size of the viewer's window stands in for the
//! built-in one, which macOS turns off ([`LidScreen`]).

use crate::Inner;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tether_system::VirtualDisplay;

/// Whether the setting is on (and this is a Mac).
pub fn enabled(inner: &Inner) -> bool {
    cfg!(target_os = "macos") && inner.settings.lock().unwrap().lid_closed_mode
}

fn marker(inner: &Inner) -> std::path::PathBuf {
    inner.settings_path.with_file_name("lid-sleep-held")
}

/// Hold lid-close sleep off while the setting is on and any paired
/// computer is connected; let go otherwise. A marker file records that it's
/// held, so a crash is undone at the next start.
pub fn start(inner: &Arc<Inner>) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let inner = inner.clone();
    tokio::spawn(async move {
        let marker = marker(&inner);
        if marker.exists() {
            tracing::info!("lid-close sleep was left off by the last run: turning it back on");
            let _ = tokio::task::spawn_blocking(|| tether_system::set_sleep_disabled(false)).await;
            let _ = std::fs::remove_file(&marker);
        }
        let mut held = false;
        // A failed attempt isn't retried until what's wanted changes.
        let mut tried: Option<bool> = None;
        loop {
            if inner.shut_down.load(Ordering::SeqCst) {
                return;
            }
            let want = enabled(&inner) && !inner.sessions.lock().unwrap().is_empty();
            if want != held && tried != Some(want) {
                tried = Some(want);
                match tokio::task::spawn_blocking(move || tether_system::set_sleep_disabled(want)).await {
                    Ok(Ok(())) => {
                        held = want;
                        if want {
                            let _ = std::fs::write(&marker, b"1");
                        } else {
                            let _ = std::fs::remove_file(&marker);
                        }
                    }
                    Ok(Err(e)) => {
                        tracing::warn!("lid-close sleep switch: {e:#}");
                        if want {
                            inner.emit(crate::AgentEvent::Error { message: format!("Can't keep this Mac awake with the lid closed: {e}") });
                        }
                    }
                    Err(_) => {}
                }
            }
            if want == held {
                tried = None;
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    });
}

/// Called on shutdown: allow sleep again if this run turned it off.
pub async fn release(inner: &Arc<Inner>) {
    let marker = marker(inner);
    if cfg!(target_os = "macos") && marker.exists() {
        let _ = tokio::task::spawn_blocking(|| tether_system::set_sleep_disabled(false)).await;
        let _ = std::fs::remove_file(&marker);
    }
}

/// What the hosting loop should do about the screen it's showing.
pub enum Change {
    /// Show this screen (newly made, or resized and needing a fresh capture).
    Show(u32),
    /// The lid opened: the virtual screen is gone, go back to a real one.
    Home,
}

/// The virtual screen used while hosting with the lid closed.
pub struct LidScreen {
    on: bool,
    display: Option<VirtualDisplay>,
    checked: Instant,
    /// A size the viewer asked for, applied once it stops changing.
    pending: Option<((u32, u32), Instant)>,
    going_home: bool,
    warned: bool,
}

/// What a viewer that asked for no limit (actual size) gets.
const DEFAULT_SIZE: (u32, u32) = (1920, 1080);

impl LidScreen {
    pub fn new(inner: &Inner) -> Self {
        Self { on: enabled(inner), display: None, checked: Instant::now(), pending: None, going_home: false, warned: false }
    }

    /// Before hosting starts: if the lid is already shut, make the screen
    /// now and return its id to capture.
    pub fn at_start(&mut self, inner: &Inner, size: (u32, u32)) -> Option<u32> {
        if !self.on || !tether_system::lid_closed() {
            return None;
        }
        self.make(inner, size)
    }

    fn make(&mut self, inner: &Inner, (w, h): (u32, u32)) -> Option<u32> {
        let (w, h) = if w == 0 || h == 0 { DEFAULT_SIZE } else { tether_system::clamp_virtual_size(w, h) };
        match VirtualDisplay::create(w, h) {
            Ok(d) => {
                let id = d.id();
                self.display = Some(d);
                // Give macOS a moment to list the new screen.
                for _ in 0..20 {
                    if (inner.backends.displays)().iter().any(|(d, _)| d.id == id) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                Some(id)
            }
            Err(e) => {
                tracing::warn!("lid closed but no virtual screen: {e:#}");
                if !self.warned {
                    self.warned = true;
                    inner.emit(crate::AgentEvent::Error { message: format!("The lid is closed but Tether couldn't make a screen to show: {e}") });
                }
                None
            }
        }
    }

    /// The viewer's window changed size.
    pub fn viewer_resized(&mut self, size: (u32, u32)) {
        if self.display.is_some() {
            self.pending = Some((size, Instant::now()));
        }
    }

    /// Check the lid every couple of seconds; `limit` is the size the viewer
    /// wants now.
    pub fn poll(&mut self, inner: &Inner, limit: (u32, u32)) -> Option<Change> {
        if !self.on {
            return None;
        }
        if self.going_home {
            return Some(Change::Home);
        }
        // Resize once the window has stopped changing for a moment.
        if let (Some(d), Some((size, at))) = (self.display.as_mut(), self.pending) {
            if at.elapsed() >= Duration::from_millis(800) {
                self.pending = None;
                let size = tether_system::clamp_virtual_size(size.0, size.1);
                if size != d.size() {
                    match d.resize(size.0, size.1) {
                        Ok(()) => {
                            tracing::info!("virtual screen now {}x{}", size.0, size.1);
                            return Some(Change::Show(d.id()));
                        }
                        Err(e) => tracing::warn!("{e:#}"),
                    }
                }
            }
        }
        if self.checked.elapsed() < Duration::from_secs(2) {
            return None;
        }
        self.checked = Instant::now();
        let closed = tether_system::lid_closed();
        match (closed, self.display.is_some()) {
            (true, false) => {
                tracing::info!("lid closed while hosting: switching to a virtual screen");
                self.make(inner, limit).map(Change::Show)
            }
            (false, true) => {
                tracing::info!("lid opened: back to the built-in screen");
                // Removing the virtual screen ends the mirroring first, so
                // the built-in one can be captured again.
                self.display = None;
                self.pending = None;
                self.going_home = true;
                Some(Change::Home)
            }
            _ => None,
        }
    }

    /// The real screen to go back to.
    pub fn home(&self, inner: &Inner) -> Option<u32> {
        let mine = self.display.as_ref().map(|d| d.id());
        let list = (inner.backends.displays)();
        let real: Vec<_> = list.iter().map(|(d, _)| d).filter(|d| Some(d.id) != mine).collect();
        real.iter().find(|d| d.primary).or(real.first()).map(|d| d.id)
    }

    /// The hosting loop now shows screen `id`.
    pub fn shown(&mut self, id: u32) {
        if self.virtual_id() != Some(id) {
            self.going_home = false;
        }
    }

    pub fn enabled(&self) -> bool {
        self.on
    }

    pub fn virtual_id(&self) -> Option<u32> {
        self.display.as_ref().map(|d| d.id())
    }
}
