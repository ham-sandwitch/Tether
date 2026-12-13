//! Remote desktop, both directions.
//!
//! Viewer side: send `RemoteRequest`; when accepted, start the viewer window
//! process, reassemble video datagrams into frames for it, and forward its
//! input events. Host side: ask the user (unless the peer is always
//! allowed), then capture → encode → send datagrams on a dedicated thread.

use crate::backends::InjectMsg;
use crate::session::PeerSession;
use crate::{AgentEvent, Inner};
use anyhow::{bail, Context, Result};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tether_capture::DisplayGeometry;
use tether_codec::{default_bitrate, fit_size, RgbaImage, Scaler, StripedEncoder, VideoEncoder, MAX_SIZE};
use tether_net::RemotePolicy;
use tether_proto::{chunk_frame, read_frame, write_frame, Control, FrameAssembler, InputEvent, VideoChunk};
use tether_viewer::{FromViewer, ToViewer};
use tokio::sync::{mpsc, Notify};

pub struct HostHandle {
    pub session_id: u32,
    pub geometry: DisplayGeometry,
    stop: Arc<AtomicBool>,
    keyframe: Arc<AtomicBool>,
    bitrate: Arc<AtomicU32>,
    max_bitrate: u32,
    min_bitrate: u32,
    fps: u32,
    /// The viewer's window changed: the most to stream at.
    resize: Arc<Mutex<Option<(u32, u32)>>>,
    /// The viewer asked for another screen.
    switch: Arc<Mutex<Option<u32>>>,
    /// Privacy mode's cover over this computer's screens, while asked for.
    pub privacy: Arc<Mutex<Option<tether_system::PrivacyCover>>>,
}

/// What the viewer asks for: the user's quality choice for this device, or
/// in Auto 60% of the measured speed from it (capped at 100 Mbit/s). 0 lets
/// the host choose.
pub fn target_kbps(quality_kbps: u32, link: Option<tether_net::LinkStats>) -> u32 {
    if quality_kbps > 0 {
        return quality_kbps;
    }
    match link {
        Some(l) if l.down_mbps > 0.0 => ((l.down_mbps * 0.6 * 1000.0) as u32).clamp(2_000, 100_000),
        _ => 0,
    }
}

pub struct ViewHandle {
    session_id: Option<u32>,
    chunks: Option<mpsc::UnboundedSender<VideoChunk>>,
    /// Messages for the viewer window from the host (status notes, screens).
    notes: Option<mpsc::UnboundedSender<ToViewer>>,
    stop: Arc<Notify>,
    reason: Arc<Mutex<Option<String>>>,
    /// Tell the host when we stop (false when the host ended it).
    notify_peer: Arc<AtomicBool>,
}

impl ViewHandle {
    pub fn is_pending(&self) -> bool {
        self.session_id.is_none()
    }
}

// ---------------------------------------------------------------- viewer side

pub async fn request(inner: &Arc<Inner>, peer_id: &str, display: Option<u32>) -> Result<()> {
    let s = inner.session(peer_id).context("device is offline")?;
    if inner.viewer_command.is_none() {
        bail!("the viewer window is not available in this build");
    }
    {
        let mut v = s.view.lock().unwrap();
        if v.is_some() {
            bail!("already viewing {}", s.name());
        }
        *v = Some(ViewHandle {
            session_id: None,
            chunks: None,
            notes: None,
            stop: Arc::new(Notify::new()),
            reason: Arc::new(Mutex::new(None)),
            notify_peer: Arc::new(AtomicBool::new(false)),
        });
    }
    let actual = inner.peer(peer_id).map(|p| p.permissions.view_size == tether_net::ViewSize::Actual).unwrap_or(false);
    // Actual size: the host's own resolution (0 = no limit). Fit: this
    // computer's biggest screen to start with; the window then asks for
    // exactly its own size.
    let (max_width, max_height) = if actual {
        (0, 0)
    } else {
        (inner.backends.displays)().iter().map(|(d, _)| (d.width, d.height)).max_by_key(|(w, h)| w * h).unwrap_or((1920, 1080))
    };
    inner.emit(AgentEvent::PeersChanged);
    // In Auto, measure the connection the first time (about 2 s).
    let peer = inner.peer(peer_id);
    let quality = peer.as_ref().map(|p| p.permissions.view_quality_kbps).unwrap_or(0);
    let mut link = peer.and_then(|p| p.link);
    if quality == 0 && link.is_none() {
        match crate::speed_test(inner, peer_id, 800).await {
            Ok(l) => link = Some(l),
            Err(e) => tracing::info!("quick speed test failed, letting the host choose: {e:#}"),
        }
        if !s.is_viewing() {
            // The connection may have been replaced while measuring (both
            // computers connected at once, or the network blipped). Ask
            // again over the new one rather than give up.
            if s.conn.close_reason().is_some() {
                if let Some(now) = inner.session(peer_id).filter(|n| !Arc::ptr_eq(n, &s)) {
                    if now.conn.close_reason().is_none() {
                        return Box::pin(request(inner, peer_id, display)).await;
                    }
                }
            }
            return Ok(()); // cancelled meanwhile
        }
    }
    let max_bitrate_kbps = target_kbps(quality, link);
    tracing::info!(peer = %s.name(), max_bitrate_kbps, "asking to view");
    if let Err(e) = s.send(Control::RemoteRequest { display, max_width, max_height, max_bitrate_kbps }) {
        stop_viewing_local(inner, &s, None);
        return Err(e);
    }
    // Give up if the host never answers (e.g. nobody is at the other machine).
    let (inner2, s2) = (inner.clone(), s.clone());
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(75)).await;
        let pending = s2.view.lock().unwrap().as_ref().map(|v| v.session_id.is_none()).unwrap_or(false);
        if pending {
            stop_viewing_local(&inner2, &s2, Some("no answer from the other device".into()));
        }
    });
    Ok(())
}

pub fn on_accepted(inner: Arc<Inner>, s: Arc<PeerSession>, session_id: u32, width: u32, height: u32) {
    if inner.permissions(&s.peer_id).view_privacy {
        let (i, p) = (inner.clone(), s.peer_id.clone());
        inner.rt.spawn(async move {
            let _ = crate::share::send(&i, &p, tether_proto::ShareItem::Privacy(true)).await;
        });
    }
    let (tx, rx) = mpsc::unbounded_channel();
    let (notes_tx, notes_rx) = mpsc::unbounded_channel();
    let (stop, reason, notify_peer) = {
        let mut v = s.view.lock().unwrap();
        let Some(h) = v.as_mut().filter(|h| h.session_id.is_none()) else {
            // We didn't ask (or gave up): tell the host to stop.
            let _ = s.send(Control::RemoteEnd { session: session_id });
            return;
        };
        h.session_id = Some(session_id);
        h.chunks = Some(tx);
        h.notes = Some(notes_tx);
        (h.stop.clone(), h.reason.clone(), h.notify_peer.clone())
    };
    tokio::spawn(async move {
        let r = run_viewer(&inner, &s, session_id, width, height, rx, notes_rx, stop, reason.clone()).await;
        if let Err(e) = &r {
            tracing::warn!("viewer: {e:#}");
            reason.lock().unwrap().get_or_insert_with(|| e.to_string());
            notify_peer.store(true, Ordering::SeqCst);
        }
        if notify_peer.load(Ordering::SeqCst) {
            let _ = s.send(Control::RemoteEnd { session: session_id });
        }
        *s.view.lock().unwrap() = None;
        let reason = reason.lock().unwrap().clone();
        inner.emit(AgentEvent::Viewing { peer_id: s.peer_id.clone(), active: false, reason });
        inner.emit(AgentEvent::PeersChanged);
    });
}

#[allow(clippy::too_many_arguments)]
async fn run_viewer(
    inner: &Arc<Inner>,
    s: &Arc<PeerSession>,
    session_id: u32,
    width: u32,
    height: u32,
    mut chunks: mpsc::UnboundedReceiver<VideoChunk>,
    mut notes: mpsc::UnboundedReceiver<ToViewer>,
    stop: Arc<Notify>,
    reason: Arc<Mutex<Option<String>>>,
) -> Result<()> {
    let (prog, args) = inner.viewer_command.clone().context("no viewer")?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let token = hex::encode(rand::random::<[u8; 16]>());
    let mut child = tokio::process::Command::new(&prog)
        .args(&args)
        .arg(addr.to_string())
        .arg(&token)
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("starting viewer {}", prog.display()))?;

    let (stream, _) = tokio::time::timeout(Duration::from_secs(20), listener.accept()).await.context("viewer did not start")??;
    stream.set_nodelay(true)?;
    let (mut rd, mut wr) = stream.into_split();
    match read_frame::<_, FromViewer>(&mut rd).await? {
        Some(FromViewer::Hello { token: t }) if t == token => {}
        _ => bail!("viewer failed to authenticate"),
    }
    let shortcuts = inner.shortcut_map(&s.peer_id);
    let actual_size = inner.permissions(&s.peer_id).view_size == tether_net::ViewSize::Actual;
    write_frame(&mut wr, &ToViewer::Start { title: format!("{} — Tether", s.name()), width, height, shortcuts, actual_size }).await?;
    inner.emit(AgentEvent::Viewing { peer_id: s.peer_id.clone(), active: true, reason: None });
    inner.emit(AgentEvent::PeersChanged);

    let (from_tx, mut from_rx) = mpsc::unbounded_channel::<FromViewer>();
    tokio::spawn(async move {
        while let Ok(Some(m)) = read_frame::<_, FromViewer>(&mut rd).await {
            if from_tx.send(m).is_err() {
                break;
            }
        }
    });

    // Save the session to a file, if asked to on this device's card.
    let recorder = if inner.permissions(&s.peer_id).view_record {
        let name: String = s.name().chars().map(|c| if c.is_alphanumeric() || c == ' ' || c == '-' { c } else { '_' }).collect();
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let path = inner.settings.lock().unwrap().download_dir.join("Recordings").join(format!("{name} {stamp}.mp4"));
        match tether_codec::Recorder::start(&path) {
            Ok(r) => Some(r),
            Err(e) => {
                inner.emit(AgentEvent::Error { message: format!("could not start recording: {e:#}") });
                None
            }
        }
    } else {
        None
    };

    let mut asm = FrameAssembler::default();
    let mut lost_reported = 0u32;
    let mut last_kf_req = Instant::now() - Duration::from_secs(10);
    let mut stats = tokio::time::interval(Duration::from_secs(2));
    let mut lost_at_stats = 0u32;
    let local_close = loop {
        tokio::select! {
            c = chunks.recv() => {
                let Some(c) = c else { break false };
                if let Some((_, key, data)) = asm.push(c) {
                    if let Some(r) = &recorder {
                        r.push(&data);
                    }
                    // A failed write means the viewer window went away.
                    if write_frame(&mut wr, &ToViewer::Frame { data, keyframe: key }).await.is_err() {
                        break true;
                    }
                }
                if asm.lost > lost_reported && last_kf_req.elapsed() > Duration::from_millis(500) {
                    lost_reported = asm.lost;
                    last_kf_req = Instant::now();
                    let _ = s.send(Control::KeyframeRequest { session: session_id });
                }
            }
            m = from_rx.recv() => match m {
                Some(FromViewer::Input(ev)) => s.send_input(ev),
                Some(FromViewer::RequestKeyframe) => { let _ = s.send(Control::KeyframeRequest { session: session_id }); }
                Some(FromViewer::Resize { width, height }) => {
                    let _ = s.send(Control::RemoteResize { session: session_id, max_width: width, max_height: height });
                }
                Some(FromViewer::SwitchDisplay { id }) => {
                    let _ = s.send(Control::RemoteSwitch { session: session_id, display: id });
                }
                Some(FromViewer::Hello { .. }) => {}
                Some(FromViewer::Closed) | None => break true,
            },
            Some(note) = notes.recv() => {
                if write_frame(&mut wr, &note).await.is_err() {
                    break true;
                }
            }
            _ = stop.notified() => break false,
            _ = stats.tick() => {
                let lost = asm.lost - lost_at_stats;
                lost_at_stats = asm.lost;
                let _ = s.send(Control::RemoteStats { session: session_id, lost_frames: lost, rtt_ms: s.conn.rtt().as_millis() as u32 });
            }
        }
    };
    if local_close {
        reason.lock().unwrap().get_or_insert_with(|| "viewer window closed".into());
        s.send_input(InputEvent::ReleaseAll);
        let _ = s.send(Control::RemoteEnd { session: session_id });
    } else {
        let why = reason.lock().unwrap().clone().unwrap_or_else(|| "session ended".into());
        let _ = write_frame(&mut wr, &ToViewer::End { reason: why }).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let _ = child.start_kill();
    if let Some(r) = recorder {
        match tokio::task::spawn_blocking(move || r.finish()).await {
            Ok(Ok(path)) => inner.emit(AgentEvent::Reveal { path: path.display().to_string() }),
            Ok(Err(e)) => inner.emit(AgentEvent::Error { message: format!("recording not saved: {e:#}") }),
            Err(_) => {}
        }
    }
    Ok(())
}

/// The host says whether our input can work (macOS Accessibility).
pub fn on_status(inner: &Inner, s: &PeerSession, session: u32, note: Option<String>) {
    let v = s.view.lock().unwrap();
    if let Some(h) = v.as_ref().filter(|h| h.session_id == Some(session)) {
        if let Some(tx) = &h.notes {
            let _ = tx.send(ToViewer::Status(note.clone()));
        }
        if let Some(n) = note {
            inner.emit(AgentEvent::Error { message: format!("{}: {n}", s.name()) });
        }
    }
}

/// The host's screens, and which one we're shown.
pub fn on_displays(s: &PeerSession, session: u32, displays: Vec<tether_proto::DisplayInfo>, current: u32) {
    let v = s.view.lock().unwrap();
    if let Some(tx) = v.as_ref().filter(|h| h.session_id == Some(session)).and_then(|h| h.notes.as_ref()) {
        let list = displays.into_iter().map(|d| (d.id, d.name)).collect();
        let _ = tx.send(ToViewer::Displays { list, current });
    }
}

/// The viewer wants another of our screens.
pub fn on_switch(s: &PeerSession, session: u32, display: u32) {
    if let Some(h) = s.host.lock().unwrap().as_ref().filter(|h| h.session_id == session) {
        *h.switch.lock().unwrap() = Some(display);
    }
}

/// The viewer's window changed size.
pub fn on_resize(s: &PeerSession, session: u32, max_w: u32, max_h: u32) {
    if let Some(h) = s.host.lock().unwrap().as_ref().filter(|h| h.session_id == session) {
        *h.resize.lock().unwrap() = Some((max_w.clamp(64, MAX_SIZE.0), max_h.clamp(64, 4320)));
    }
}

pub fn on_video_chunk(s: &PeerSession, c: VideoChunk) {
    let v = s.view.lock().unwrap();
    if let Some(h) = v.as_ref() {
        if h.session_id == Some(c.session) {
            if let Some(tx) = &h.chunks {
                let _ = tx.send(c);
            }
        }
    }
}

/// Stop viewing because of something that happened remotely (or the
/// connection dropped): no need to tell the host.
pub fn stop_viewing_local(inner: &Arc<Inner>, s: &Arc<PeerSession>, why: Option<String>) {
    let mut v = s.view.lock().unwrap();
    let Some(h) = v.as_ref() else { return };
    if h.session_id.is_none() {
        // Still waiting for an answer: nothing is running yet.
        *v = None;
        drop(v);
        inner.emit(AgentEvent::Viewing { peer_id: s.peer_id.clone(), active: false, reason: why });
        inner.emit(AgentEvent::PeersChanged);
        return;
    }
    if let Some(w) = why {
        h.reason.lock().unwrap().get_or_insert(w);
    }
    h.stop.notify_one();
}

/// The user stopped viewing from the app.
pub fn stop_viewing(inner: &Arc<Inner>, peer_id: &str) {
    let Some(s) = inner.session(peer_id) else { return };
    let pending = {
        let v = s.view.lock().unwrap();
        match v.as_ref() {
            Some(h) => {
                h.notify_peer.store(true, Ordering::SeqCst);
                h.session_id.is_none()
            }
            None => return,
        }
    };
    if pending {
        let _ = s.send(Control::RemoteEnd { session: 0 });
    }
    stop_viewing_local(inner, &s, Some("stopped".into()));
}

// ------------------------------------------------------------------ host side

pub fn on_request(inner: Arc<Inner>, s: Arc<PeerSession>, display: Option<u32>, max_w: u32, max_h: u32, max_kbps: u32) {
    tokio::spawn(async move {
        if s.is_hosting() {
            let _ = s.send(Control::RemoteDenied { reason: "already being viewed".into() });
            return;
        }
        let accepted = match inner.permissions(&s.peer_id).remote_control {
            RemotePolicy::Deny => false,
            RemotePolicy::AlwaysAllow => true,
            RemotePolicy::Ask => {
                let id = crate::js_id();
                let (tx, rx) = tokio::sync::oneshot::channel();
                inner.remote_requests.lock().unwrap().insert(id, (s.peer_id.clone(), tx));
                inner.emit(AgentEvent::RemoteRequest { request_id: id, peer_id: s.peer_id.clone(), name: s.name() });
                let r = tokio::time::timeout(Duration::from_secs(60), rx).await;
                inner.remote_requests.lock().unwrap().remove(&id);
                inner.emit(AgentEvent::RemoteRequestClosed { request_id: id });
                match r {
                    Ok(Ok(yes)) => yes,
                    // Withdrawn by the viewer (or it went away): nothing to answer.
                    Ok(Err(_)) => return,
                    Err(_) => false,
                }
            }
        };
        if !accepted {
            let _ = s.send(Control::RemoteDenied { reason: format!("{} declined the request", inner.device_info().name) });
            return;
        }
        // 0: the viewer wants this screen's own resolution (actual size).
        // (H.264 tops out at 3840 wide here; taller is fine, in stripes.)
        let max_w = if max_w == 0 { MAX_SIZE.0 } else { max_w.min(MAX_SIZE.0) };
        let max_h = if max_h == 0 { 4320 } else { max_h.min(4320) };
        start_hosting(inner, s, display, max_w, max_h, max_kbps);
    });
}

fn start_hosting(inner: Arc<Inner>, s: Arc<PeerSession>, display: Option<u32>, max_w: u32, max_h: u32, max_kbps: u32) {
    let fps = inner.settings.lock().unwrap().remote_fps.clamp(5, 60);
    std::thread::Builder::new()
        .name("tether-host".into())
        .spawn(move || {
            let session_id: u32 = rand::random::<u32>() | 1;
            if let Err(e) = host_loop(&inner, &s, session_id, display, fps, (max_w, max_h), max_kbps) {
                tracing::warn!("hosting failed: {e:#}");
                let _ = s.send(Control::RemoteDenied { reason: format!("could not share the screen: {e}") });
            }
            let was = {
                let mut h = s.host.lock().unwrap();
                if h.as_ref().map(|h| h.session_id) == Some(session_id) {
                    *h = None;
                    true
                } else {
                    false
                }
            };
            if was {
                inner.features.inject(InjectMsg { ev: InputEvent::ReleaseAll, target: None, after: None });
                let _ = s.send(Control::RemoteEnd { session: session_id });
                inner.emit(AgentEvent::Hosting { peer_id: s.peer_id.clone(), name: s.name(), active: false });
                inner.emit(AgentEvent::PeersChanged);
            }
        })
        .expect("spawn host thread");
}

fn host_loop(
    inner: &Arc<Inner>,
    s: &Arc<PeerSession>,
    session_id: u32,
    display: Option<u32>,
    fps: u32,
    (max_w, max_h): (u32, u32),
    max_kbps: u32,
) -> Result<()> {
    // Lid closed (with the setting on): show a virtual screen the size the
    // viewer wants, since macOS has turned the built-in one off.
    let mut lid = crate::lid::LidScreen::new(inner);
    let display = lid.at_start(inner, requested_size(max_w, max_h)).or(display);
    let (mut source, frame) = open_screen(inner, display, fps)?;
    // The screen stays on while someone is looking at it.
    let _awake = inner.settings.lock().unwrap().keep_awake.then(|| tether_system::keep_awake("Tether: screen is being shared")).flatten();
    let (w, h) = fit_size(frame.width, frame.height, max_w, max_h);
    // The viewer's limit (from its quality setting or speed test), else a
    // generous default for the resolution. Start at half and climb.
    let target = if max_kbps > 0 { max_kbps.saturating_mul(1000) } else { default_bitrate(w, h, fps) * 2 };
    // A quality the user picked starts there; Auto starts at half and climbs.
    let start = if max_kbps > 0 { target } else { (target / 2).max(1_000_000).min(target) };
    tracing::info!("sharing {w}x{h} at {fps} fps, up to {} kbit/s", target / 1000);
    let mut enc = StripedEncoder::new(w, h, fps, start)?;
    let mut scaler = Scaler::default();
    let stop = Arc::new(AtomicBool::new(false));
    let keyframe = Arc::new(AtomicBool::new(false));
    let bitrate = Arc::new(AtomicU32::new(start));
    let resize = Arc::new(Mutex::new(None));
    let switch = Arc::new(Mutex::new(None));
    // Dropped with this loop, so the cover never outlives the session.
    let privacy: Arc<Mutex<Option<tether_system::PrivacyCover>>> = Arc::new(Mutex::new(None));
    let _privacy_owner = ClearOnDrop(privacy.clone());
    *s.host.lock().unwrap() = Some(HostHandle {
        session_id,
        geometry: source.geometry(),
        stop: stop.clone(),
        keyframe: keyframe.clone(),
        bitrate: bitrate.clone(),
        max_bitrate: target,
        min_bitrate: (target / 4).max(500_000).min(target),
        fps,
        resize: resize.clone(),
        switch: switch.clone(),
        privacy: privacy.clone(),
    });
    s.send(Control::RemoteAccepted { session: session_id, width: w, height: h })?;
    // Sound goes with the picture, for as long as this loop runs.
    let _audio = (inner.backends.audio && inner.settings.lock().unwrap().share_audio).then(|| share_audio(inner, s)).flatten();
    inner.emit(AgentEvent::Hosting { peer_id: s.peer_id.clone(), name: s.name(), active: true });
    inner.emit(AgentEvent::PeersChanged);
    let mut current = source.info().id;
    send_displays(inner, s, session_id, current);
    // The most the viewer wants, kept for when the screen changes.
    let mut limit = (max_w, max_h);

    let mut n: u32 = 0;
    let mut fresh = true;
    let mut warned = false;
    let (mut w, mut h) = (w, h);
    // The captured frame, kept only when it differs from what we encode
    // (so a resize can rescale from the full detail).
    let (mut img, mut raw) = scaled_frame(&mut scaler, frame, w, h);
    // Tell the viewer when its input can't work here (and when it can again).
    let mut input_ok: Option<bool> = None;
    let mut input_checked = Instant::now() - Duration::from_secs(60);
    // When capture of the current screen started failing.
    let mut lost: Option<Instant> = None;
    while !stop.load(Ordering::SeqCst) {
        if input_checked.elapsed() >= Duration::from_secs(5) {
            input_checked = Instant::now();
            let ok = (inner.backends.can_inject)();
            if input_ok != Some(ok) {
                if !ok {
                    inner.emit(AgentEvent::Error { message: accessibility_help(&s.name()) });
                }
                if !ok || input_ok.is_some() {
                    let note = (!ok).then(|| format!("can't control {} yet: on it, open Tether Settings and click Fix next to Accessibility", inner.device_info().name));
                    let _ = s.send(Control::RemoteStatus { session: session_id, note });
                }
                input_ok = Some(ok);
            }
        }
        let mut wanted = switch.lock().unwrap().take();
        // A changed virtual screen is opened again even when it's the
        // current one, to pick up its new size.
        let mut reopen = false;
        match lid.poll(inner, limit) {
            Some(crate::lid::Change::Show(id)) => {
                wanted = Some(id);
                reopen = true;
            }
            Some(crate::lid::Change::Home) => wanted = lid.home(inner).or(wanted),
            None => {}
        }
        if let Some(id) = wanted.filter(|id| *id != current || reopen) {
            match open_screen(inner, Some(id), fps) {
                Ok((src, f)) => {
                    tracing::info!("now sharing display {id}");
                    if let Some(h) = s.host.lock().unwrap().as_mut().filter(|h| h.session_id == session_id) {
                        h.geometry = src.geometry();
                    }
                    source = src;
                    current = id;
                    (w, h) = fit_size(f.width, f.height, limit.0, limit.1);
                    enc = StripedEncoder::new(w, h, fps, bitrate.load(Ordering::SeqCst))?;
                    (img, raw) = scaled_frame(&mut scaler, f, w, h);
                    fresh = true;
                    if lid.virtual_id().is_some_and(|v| v != id) {
                        lid.home_shown();
                    }
                }
                Err(e) => tracing::warn!("could not switch to display {id}: {e:#}"),
            }
        }
        if wanted.is_some() {
            // Confirm which screen is showing (the old one if that failed).
            send_displays(inner, s, session_id, current);
        }
        if let Some((mw, mh)) = resize.lock().unwrap().take() {
            limit = (mw, mh);
            lid.viewer_resized(limit);
            let src = raw.take().unwrap_or_else(|| img.clone());
            let (nw, nh) = fit_size(src.width, src.height, mw, mh);
            if (nw, nh) != (w, h) {
                tracing::info!("viewer window changed: now streaming {nw}x{nh}");
                (w, h) = (nw, nh);
                enc = StripedEncoder::new(w, h, fps, bitrate.load(Ordering::SeqCst))?;
                fresh = true;
            }
            (img, raw) = scaled_frame(&mut scaler, src, w, h);
        }
        let forced = keyframe.swap(false, Ordering::SeqCst);
        if forced {
            enc.request_keyframe();
        }
        // A changed screen is encoded at once; a still one keeps being
        // re-encoded for a moment, each pass adding detail, until there's
        // nothing left to add (the encoder decides, stripe by stripe).
        if fresh || forced || enc.refining() {
            enc.set_bitrate(bitrate.load(Ordering::SeqCst));
            let out = enc.encode(&img)?;
            if let Some(out) = out {
                n = n.wrapping_add(1);
                let chunks = chunk_frame(session_id, n, out.keyframe, &out.data);
                let parity = tether_proto::parity_chunks(&chunks);
                for c in chunks.into_iter().chain(parity) {
                    let bytes = bytes::Bytes::from(tether_proto::encode(&c)?);
                    match s.conn.send_datagram(bytes) {
                        Ok(()) => {}
                        Err(quinn::SendDatagramError::TooLarge) if !warned => {
                            warned = true;
                            tracing::warn!("network path MTU too small for video datagrams");
                        }
                        Err(quinn::SendDatagramError::ConnectionLost(e)) => bail!("connection lost: {e}"),
                        Err(_) => {}
                    }
                }
            }
        }
        let wait = if enc.refining() { 1000 / fps.max(1) } else { 100 };
        match source.next_frame(Duration::from_millis(wait as u64)) {
            Ok(Some(f)) => {
                (img, raw) = scaled_frame(&mut scaler, f, w, h);
                fresh = true;
            }
            Ok(None) => fresh = false,
            // The built-in screen goes away when the lid closes: the lid
            // check moves to the virtual screen within a couple of seconds.
            Err(e) if lid.enabled() => {
                if lost.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(10) {
                    return Err(e);
                }
                fresh = false;
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            Err(e) => return Err(e),
        }
        lost = None;
    }
    Ok(())
}

/// Clears the privacy cover when the hosting loop ends, however it ends.
struct ClearOnDrop(Arc<Mutex<Option<tether_system::PrivacyCover>>>);

impl Drop for ClearOnDrop {
    fn drop(&mut self) {
        *self.0.lock().unwrap() = None;
    }
}

/// The viewer turned privacy mode on or off.
pub fn on_privacy(s: &Arc<PeerSession>, on: bool) {
    let Some(cell) = s.host.lock().unwrap().as_ref().map(|h| h.privacy.clone()) else { return };
    if !on {
        *cell.lock().unwrap() = None;
        return;
    }
    if cell.lock().unwrap().is_some() {
        return;
    }
    let msg = format!("This computer is being used from {}. Tether will uncover the screen when they finish.", s.name());
    match tether_system::cover_screens(&msg) {
        Ok(c) => *cell.lock().unwrap() = Some(c),
        Err(e) => {
            tracing::info!("privacy mode: {e:#}");
            let _ = s.send(Control::RemoteStatus { session: s.host.lock().unwrap().as_ref().map_or(0, |h| h.session_id), note: Some(format!("privacy mode is off: {e}")) });
        }
    }
}

/// Sends this computer's sound to the viewer until dropped.
struct AudioShare {
    capture: Arc<Mutex<Option<tether_audio::Capture>>>,
    stopped: Arc<AtomicBool>,
}

impl Drop for AudioShare {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        *self.capture.lock().unwrap() = None;
    }
}

/// Start sending this computer's sound to the viewer. Capture starts on its
/// own thread, so a slow start (or a permission prompt) never holds up the
/// picture.
fn share_audio(inner: &Arc<Inner>, s: &Arc<PeerSession>) -> Option<AudioShare> {
    let share = AudioShare { capture: Arc::new(Mutex::new(None)), stopped: Arc::new(AtomicBool::new(false)) };
    let (cell, stopped) = (share.capture.clone(), share.stopped.clone());
    let (rt, conn) = (inner.rt.clone(), s.conn.clone());
    let mut silence = SilenceWatch::new(inner.clone());
    std::thread::Builder::new()
        .name("tether-audio-share".into())
        .spawn(move || {
            let (tx, mut rx) = tokio::sync::mpsc::channel::<tether_audio::Block>(32);
            let capture = match tether_audio::start_capture(move |b| {
                silence.push(&b);
                // Drop sound rather than build up delay if the network falls behind.
                let _ = tx.try_send(b);
            }) {
                Ok(c) => c,
                Err(e) => {
                    tracing::info!("not sharing sound: {e:#}");
                    return;
                }
            };
            if stopped.load(Ordering::SeqCst) {
                return;
            }
            *cell.lock().unwrap() = Some(capture);
            rt.spawn(async move {
                let Ok(mut w) = tether_net::transport::open_uni(&conn, tether_proto::StreamKind::Audio).await else { return };
                while let Some(b) = rx.recv().await {
                    let p = tether_proto::AudioPacket { rate: b.rate, channels: b.channels, samples: b.samples };
                    if write_frame(&mut w, &p).await.is_err() {
                        return;
                    }
                }
                let _ = w.finish();
            });
        })
        .ok()?;
    Some(share)
}

/// macOS hands an app without the System Audio Recording permission pure
/// digital silence instead of an error. Real output is almost never exactly
/// zero for long, so after [`SilenceWatch::LIMIT_SECS`] of nothing but zeros
/// warn once per run (the UI offers the settings pane).
struct SilenceWatch {
    inner: Option<Arc<Inner>>,
    seconds: f64,
}

static SILENCE_WARNED: AtomicBool = AtomicBool::new(false);

impl SilenceWatch {
    const LIMIT_SECS: f64 = 15.0;

    fn new(inner: Arc<Inner>) -> Self {
        let watch = cfg!(target_os = "macos") && !SILENCE_WARNED.load(Ordering::SeqCst);
        Self { inner: watch.then_some(inner), seconds: 0.0 }
    }

    fn push(&mut self, b: &tether_audio::Block) {
        let Some(inner) = &self.inner else { return };
        if b.samples.iter().any(|&v| v != 0) {
            self.inner = None;
            return;
        }
        self.seconds += b.samples.len() as f64 / (b.rate.max(1) as f64 * b.channels.max(1) as f64);
        if self.seconds >= Self::LIMIT_SECS {
            if !SILENCE_WARNED.swap(true, Ordering::SeqCst) {
                tracing::warn!("sound capture has been silent for {} s; System Audio Recording may be off", Self::LIMIT_SECS);
                inner.emit(AgentEvent::AudioSilent);
            }
            self.inner = None;
        }
    }
}

/// Play sound the host sends while we view it.
pub async fn play_audio(inner: &Arc<Inner>, s: &Arc<PeerSession>, mut r: quinn::RecvStream) {
    let viewing = s.view.lock().unwrap().is_some();
    if !viewing || !inner.backends.audio || !inner.settings.lock().unwrap().play_remote_audio {
        return;
    }
    let player = match tokio::task::spawn_blocking(tether_audio::Player::new).await {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => {
            tracing::info!("can't play the other computer's sound: {e:#}");
            return;
        }
        Err(_) => return,
    };
    while let Ok(Some(p)) = read_frame::<_, tether_proto::AudioPacket>(&mut r).await {
        player.push(&tether_audio::Block { rate: p.rate, channels: p.channels, samples: p.samples });
    }
}

/// The frame at `w × h`, and the original when that took scaling.
/// Start capturing a screen and wait for its first picture.
fn open_screen(inner: &Inner, display: Option<u32>, fps: u32) -> Result<(Box<dyn tether_capture::ScreenSource>, RgbaImage)> {
    let mut source = (inner.backends.screen)(display, fps)?;
    for _ in 0..20 {
        if let Some(f) = source.next_frame(Duration::from_millis(250))? {
            return Ok((source, f));
        }
    }
    bail!("the screen produced no frames (is screen recording allowed?)")
}

/// The size the viewer asked for, or 0×0 when it set no limit (actual
/// size), which [`on_request`] has turned into the largest allowed.
fn requested_size(max_w: u32, max_h: u32) -> (u32, u32) {
    if max_w >= MAX_SIZE.0 && max_h >= 4320 {
        (0, 0)
    } else {
        (max_w, max_h)
    }
}

/// Tell the viewer our screens and which one it's seeing.
fn send_displays(inner: &Inner, s: &PeerSession, session: u32, current: u32) {
    let displays = (inner.backends.displays)().into_iter().map(|(d, _)| d).collect();
    let _ = s.send(Control::RemoteDisplays { session, displays, current });
}

fn scaled_frame(scaler: &mut Scaler, frame: RgbaImage, w: u32, h: u32) -> (RgbaImage, Option<RgbaImage>) {
    if (frame.width, frame.height) == (w, h) {
        (frame, None)
    } else {
        (scaler.resize(&frame, w, h), Some(frame))
    }
}

pub fn on_keyframe_request(s: &PeerSession) {
    if let Some(h) = s.host.lock().unwrap().as_ref() {
        h.keyframe.store(true, Ordering::SeqCst);
    }
}

/// Adaptive bitrate, from the viewer's report every 2 s: back off 20% when
/// more than ~2% of frames were lost, otherwise climb 25%, staying between a
/// quarter of the target and the target.
pub fn on_stats(s: &PeerSession, lost: u32) {
    if let Some(h) = s.host.lock().unwrap().as_ref() {
        let cur = h.bitrate.load(Ordering::SeqCst);
        let next = next_bitrate(cur, lost, h.fps, h.min_bitrate, h.max_bitrate);
        if next != cur {
            tracing::debug!(lost, "bitrate {} -> {} kbit/s", cur / 1000, next / 1000);
        }
        h.bitrate.store(next, Ordering::SeqCst);
    }
}

fn next_bitrate(cur: u32, lost: u32, fps: u32, min: u32, max: u32) -> u32 {
    // About 2% of the frames sent in a 2 s window, and at least 2.
    let tolerated = (fps * 2 / 50).max(1);
    let next = if lost > tolerated { cur / 5 * 4 } else { cur.saturating_add(cur / 4) };
    next.clamp(min, max)
}

/// The peer ended a session. Ignore ends for sessions that are already over
/// (e.g. the host echoing our own end while we wait on a new request).
pub fn on_remote_end(inner: &Arc<Inner>, s: &Arc<PeerSession>, session: u32) {
    if session == 0 {
        // The viewer gave up before we answered.
        withdraw_requests(inner, &s.peer_id);
        return;
    }
    let viewing = s.view.lock().unwrap().as_ref().is_some_and(|h| h.session_id == Some(session));
    if viewing {
        stop_viewing_local(inner, s, Some("ended by the other device".into()));
    }
    let hosting = s.host.lock().unwrap().as_ref().is_some_and(|h| h.session_id == session);
    if hosting {
        stop_hosting_session(inner, s, "ended by the viewer");
    }
}

/// Drop a peer's unanswered requests; their prompts close.
pub fn withdraw_requests(inner: &Arc<Inner>, peer_id: &str) {
    // Dropping the senders wakes on_request, which emits RemoteRequestClosed.
    inner.remote_requests.lock().unwrap().retain(|_, (p, _)| p != peer_id);
}

pub fn stop_hosting_session(_inner: &Arc<Inner>, s: &PeerSession, why: &str) {
    if let Some(h) = s.host.lock().unwrap().as_ref() {
        tracing::info!("stopping screen sharing: {why}");
        h.stop.store(true, Ordering::SeqCst);
    }
}

pub fn stop_hosting(inner: &Arc<Inner>, peer_id: &str, why: &str) {
    if let Some(s) = inner.session(peer_id) {
        stop_hosting_session(inner, &s, why);
    }
}

/// What to tell the person at a Mac that can't be controlled.
pub fn accessibility_help(viewer: &str) -> String {
    format!("{viewer} can see this screen but can't control it: macOS needs Accessibility for Tether. Open Settings here and click Fix next to Accessibility.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitrate_adapts_within_bounds() {
        let (min, max) = (2_000_000, 8_000_000);
        assert_eq!(next_bitrate(4_000_000, 0, 30, min, max), 5_000_000);
        assert_eq!(next_bitrate(7_000_000, 0, 30, min, max), max);
        // A lost frame or so is normal on Wi-Fi.
        assert_eq!(next_bitrate(4_000_000, 1, 30, min, max), 5_000_000);
        assert_eq!(next_bitrate(4_000_000, 5, 30, min, max), 3_200_000);
        assert_eq!(next_bitrate(2_100_000, 9, 30, min, max), min);
    }

    #[test]
    fn target_follows_quality_and_speed() {
        let link = |down| Some(tether_net::LinkStats { down_mbps: down, up_mbps: 0.0, rtt_ms: 1, tested_at: 0 });
        assert_eq!(target_kbps(10_000, link(900.0)), 10_000);
        assert_eq!(target_kbps(0, link(900.0)), 100_000);
        assert_eq!(target_kbps(0, link(100.0)), 60_000);
        assert_eq!(target_kbps(0, link(20.0)), 12_000);
        assert_eq!(target_kbps(0, link(1.0)), 2_000);
        assert_eq!(target_kbps(0, None), 0);
    }
}
