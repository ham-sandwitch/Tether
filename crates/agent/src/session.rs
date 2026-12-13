//! Connections to peers: setup, pairing, and routing of every stream.

use crate::backends::InjectMsg;
use crate::{remote, AgentEvent, Inner};
use anyhow::{anyhow, bail, Context, Result};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tether_net::identity::device_id_from_fingerprint;
use tether_net::transport::{open_bi, open_uni, read_kind};
use tether_net::{tls, Connector, LanConnector, PairedPeer, Permissions};
use tether_proto::{
    read_frame, write_frame, ClipboardItem, Control, DeviceInfo, DisplayInfo, InputEvent, StreamKind, VideoChunk, PROTOCOL_VERSION,
};
use tokio::sync::{mpsc, watch};

pub struct PeerSession {
    pub peer_id: String,
    pub name: Mutex<String>,
    pub conn: quinn::Connection,
    control_tx: mpsc::UnboundedSender<Control>,
    input_tx: mpsc::UnboundedSender<InputEvent>,
    /// This connection was dialed by the device with the lower id. When both
    /// devices dial each other at once, both keep the canonical connection.
    canonical: bool,
    pub host: Mutex<Option<remote::HostHandle>>,
    pub view: Mutex<Option<remote::ViewHandle>>,
    /// The peer's shared keyboard/mouse is currently driving this machine.
    pub kvm_in: AtomicBool,
    /// Answering a speed test from the peer.
    pub speed_busy: AtomicBool,
    /// Sub-pixel pointer motion left over after applying pointer speed.
    pointer_residual: Mutex<(f32, f32)>,
    /// The peer's screens, as it described them when connecting.
    displays: Mutex<Vec<DisplayInfo>>,
    /// The last ping the peer answered.
    pong: watch::Sender<u64>,
}

impl PeerSession {
    pub fn send(&self, m: Control) -> Result<()> {
        self.control_tx.send(m).map_err(|_| anyhow!("connection closed"))
    }

    pub fn displays(&self) -> Vec<DisplayInfo> {
        self.displays.lock().unwrap().clone()
    }

    pub fn send_input(&self, ev: InputEvent) {
        let _ = self.input_tx.send(ev);
    }

    pub async fn send_clipboard(&self, item: &ClipboardItem) -> Result<()> {
        let mut s = open_uni(&self.conn, StreamKind::Clipboard).await?;
        write_frame(&mut s, item).await?;
        s.finish()?;
        Ok(())
    }

    /// Whether the peer still answers on this connection. A connection whose
    /// other end crashed looks open until it times out, 15 seconds later.
    async fn responds(&self, within: Duration) -> bool {
        let n = rand::random::<u64>() | 1;
        let mut pong = self.pong.subscribe();
        if self.send(Control::Ping(n)).is_err() {
            return false;
        }
        let answered = tokio::select! {
            r = tokio::time::timeout(within, pong.wait_for(|v| *v == n)) => matches!(r, Ok(Ok(_))),
            _ = self.conn.closed() => false,
        };
        answered
    }

    pub fn is_viewing(&self) -> bool {
        self.view.lock().unwrap().is_some()
    }

    /// Asked to view the peer's screen; no answer yet.
    pub fn is_view_pending(&self) -> bool {
        self.view.lock().unwrap().as_ref().is_some_and(|v| v.is_pending())
    }

    pub fn is_hosting(&self) -> bool {
        self.host.lock().unwrap().is_some()
    }

    pub fn name(&self) -> String {
        self.name.lock().unwrap().clone()
    }
}

/// Snapshot of the live sessions.
pub fn all(inner: &Inner) -> Vec<Arc<PeerSession>> {
    inner.sessions.lock().unwrap().values().cloned().collect()
}

fn alive(c: &quinn::Connection) -> bool {
    c.close_reason().is_none()
}

/// Connect to a paired peer and set up the session.
pub async fn dial(inner: &Arc<Inner>, addrs: Vec<SocketAddr>) -> Result<()> {
    let conn = LanConnector.connect(&inner.node, addrs).await?;
    let fp = tls::peer_fingerprint(&conn).context("peer sent no certificate")?;
    let Some(peer) = inner.store.lock().unwrap().by_fingerprint(&fp).cloned() else {
        conn.close(2u32.into(), b"not paired");
        bail!("that device is not paired (or was reinstalled); pair it again");
    };
    // Even if a session exists, finish the handshake: `register` decides
    // which connection both sides keep, the same way on both.
    let (mut send, mut recv) = open_bi(&conn, StreamKind::Control).await?;
    write_frame(&mut send, &Control::Hello { version: PROTOCOL_VERSION, device: inner.device_info() }).await?;
    let hello = tokio::time::timeout(Duration::from_secs(5), read_frame::<_, Control>(&mut recv)).await??;
    let Some(Control::Hello { version, device }) = hello else { bail!("peer did not say hello") };
    check_version(version)?;
    register(inner, conn, peer, device, send, recv, true);
    Ok(())
}

/// How long the old connection gets to answer when its peer connects again.
/// Under the 1 s after which a restarted peer tries again by itself.
const PROBE_TIMEOUT: Duration = Duration::from_millis(800);

fn check_version(v: u16) -> Result<()> {
    if v != PROTOCOL_VERSION {
        bail!("the other device runs an incompatible version of Tether (protocol {v}, this is {PROTOCOL_VERSION}); update both");
    }
    Ok(())
}

pub async fn accept_loop(inner: Arc<Inner>) {
    while let Some(incoming) = inner.node.accept().await {
        let inner = inner.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_incoming(&inner, incoming).await {
                tracing::debug!("incoming connection: {e:#}");
            }
        });
    }
}

async fn handle_incoming(inner: &Arc<Inner>, incoming: quinn::Incoming) -> Result<()> {
    let conn = incoming.await?;
    let fp = tls::peer_fingerprint(&conn).context("peer sent no certificate")?;
    let (mut send, mut recv) = tokio::time::timeout(Duration::from_secs(10), conn.accept_bi()).await??;
    let kind = read_kind(&mut recv).await?;
    let paired = inner.store.lock().unwrap().by_fingerprint(&fp).cloned();
    match (kind, paired) {
        (StreamKind::Control, Some(peer)) => {
            let Some(Control::Hello { version, device }) = read_frame::<_, Control>(&mut recv).await? else {
                bail!("expected hello");
            };
            if let Err(e) = check_version(version) {
                let _ = write_frame(&mut send, &Control::Error(e.to_string())).await;
                return Err(e);
            }
            // A peer that connects again has usually lost its end of the old
            // connection (it crashed, was killed or changed networks). Don't
            // turn it away in favour of a connection nobody is on.
            let old = inner.session(&peer.id);
            if let Some(old) = old.filter(|s| alive(&s.conn)) {
                if !old.responds(PROBE_TIMEOUT).await {
                    tracing::info!(peer = %old.name(), "the old connection is dead; using the new one");
                    old.conn.close(0u32.into(), b"replaced");
                }
            }
            write_frame(&mut send, &Control::Hello { version: PROTOCOL_VERSION, device: inner.device_info() }).await?;
            register(inner, conn, peer, device, send, recv, false);
            Ok(())
        }
        (StreamKind::Pair, _) => {
            let r = respond_pairing(inner, &conn, fp, &mut send, &mut recv).await;
            let _ = send.finish();
            // Give the last frame time to arrive before closing.
            tokio::time::sleep(Duration::from_millis(300)).await;
            conn.close(0u32.into(), b"paired");
            r
        }
        _ => {
            conn.close(2u32.into(), b"not paired");
            bail!("refused connection from an unpaired device")
        }
    }
}

async fn respond_pairing(
    inner: &Arc<Inner>,
    conn: &quinn::Connection,
    fp: [u8; 32],
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
) -> Result<()> {
    let code = inner
        .pairing
        .lock()
        .unwrap()
        .as_ref()
        .filter(|w| w.expires > Instant::now())
        .map(|w| w.code.clone());
    let Some(code) = code else {
        let msg = "this device is not accepting pairing right now; open pairing on it first";
        let _ = write_frame(send, &tether_proto::Pair::Rejected(msg.into())).await;
        bail!("pairing attempt while pairing is closed");
    };
    let my_fp = inner.node.identity.fingerprint;
    let info = inner.device_info();
    match tether_net::pairing::respond(recv, send, &code, &my_fp, &fp, &info).await {
        Ok(peer_info) => {
            let peer = store_paired(inner, fp, peer_info, Some(conn.remote_address()))?;
            *inner.pairing.lock().unwrap() = None;
            inner.emit(AgentEvent::PairingClosed);
            inner.emit(AgentEvent::Paired { peer_id: peer.id.clone(), name: peer.name.clone() });
            inner.emit(AgentEvent::PeersChanged);
            Ok(())
        }
        Err(e) => {
            let mut p = inner.pairing.lock().unwrap();
            if let Some(w) = p.as_mut() {
                w.failures += 1;
                if w.failures >= 5 {
                    *p = None;
                    drop(p);
                    inner.emit(AgentEvent::PairingClosed);
                }
            }
            inner.emit(AgentEvent::PairingFailed { reason: e.to_string() });
            Err(e)
        }
    }
}

fn store_paired(inner: &Inner, fp: [u8; 32], info: DeviceInfo, addr: Option<SocketAddr>) -> Result<PairedPeer> {
    let id = device_id_from_fingerprint(&fp);
    if info.id != id {
        bail!("device id does not match its certificate");
    }
    let mut store = inner.store.lock().unwrap();
    let permissions = store.get(&id).map(|p| p.permissions.clone()).unwrap_or_default();
    let peer = PairedPeer { id, name: info.name, os: info.os, fingerprint: fp, macs: info.macs, last_addr: addr, permissions, link: None };
    store.upsert(peer.clone())?;
    Ok(peer)
}

/// Pair with the device at `addrs` using the code it shows.
pub async fn pair_with(inner: &Arc<Inner>, addrs: Vec<SocketAddr>, code: &str) -> Result<PairedPeer> {
    let conn = LanConnector.connect(&inner.node, addrs.clone()).await?;
    let fp = tls::peer_fingerprint(&conn).context("peer sent no certificate")?;
    let (mut send, mut recv) = open_bi(&conn, StreamKind::Pair).await?;
    let my_fp = inner.node.identity.fingerprint;
    let info = inner.device_info();
    let result = tokio::time::timeout(
        Duration::from_secs(20),
        tether_net::pairing::initiate(&mut recv, &mut send, code, &my_fp, &fp, &info),
    )
    .await
    .map_err(|_| anyhow!("pairing timed out"))?;
    let _ = send.finish();
    let peer_info = result?;
    let peer = store_paired(inner, fp, peer_info, Some(conn.remote_address()))?;
    conn.close(0u32.into(), b"paired");
    inner.emit(AgentEvent::PeersChanged);
    // Now connect for real.
    let i = inner.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        if let Err(e) = dial(&i, addrs).await {
            tracing::warn!("connecting after pairing failed: {e:#}");
        }
    });
    Ok(peer)
}

fn register(
    inner: &Arc<Inner>,
    conn: quinn::Connection,
    peer: PairedPeer,
    device: DeviceInfo,
    send: quinn::SendStream,
    recv: quinn::RecvStream,
    dialed: bool,
) {
    let me = inner.my_id();
    let canonical = if dialed { me < peer.id } else { peer.id < me };
    let (control_tx, control_rx) = mpsc::unbounded_channel();
    let (input_tx, input_rx) = mpsc::unbounded_channel();
    let session = Arc::new(PeerSession {
        peer_id: peer.id.clone(),
        name: Mutex::new(device.name.clone()),
        conn: conn.clone(),
        control_tx,
        input_tx,
        canonical,
        host: Mutex::new(None),
        view: Mutex::new(None),
        kvm_in: AtomicBool::new(false),
        speed_busy: AtomicBool::new(false),
        pointer_residual: Mutex::new((0.0, 0.0)),
        displays: Mutex::new(device.displays.clone()),
        pong: watch::Sender::new(0),
    });
    {
        let mut sessions = inner.sessions.lock().unwrap();
        if let Some(old) = sessions.get(&peer.id) {
            if alive(&old.conn) && !(canonical && !old.canonical) {
                conn.close(0u32.into(), b"duplicate");
                return;
            }
            old.conn.close(0u32.into(), b"replaced");
        }
        sessions.insert(peer.id.clone(), session.clone());
    }
    let _ = inner.store.lock().unwrap().update(&peer.id, |p| {
        p.name = device.name.clone();
        p.os = device.os;
        if !device.macs.is_empty() {
            p.macs = device.macs.clone();
        }
        p.last_addr = Some(conn.remote_address());
    });
    inner.last_error.lock().unwrap().remove(&peer.id);
    tracing::info!(peer = %device.name, addr = %conn.remote_address(), "connected");
    inner.emit(AgentEvent::PeersChanged);
    crate::kvm::refresh(inner);

    tokio::spawn(control_writer(send, control_rx));
    tokio::spawn(input_writer(conn.clone(), input_rx));
    tokio::spawn(control_reader(inner.clone(), session.clone(), recv));
    tokio::spawn(accept_uni(inner.clone(), session.clone()));
    tokio::spawn(accept_bi(inner.clone(), session.clone()));
    tokio::spawn(read_datagrams(session.clone()));
    tokio::spawn(watch_close(inner.clone(), session));
}

async fn control_writer(mut send: quinn::SendStream, mut rx: mpsc::UnboundedReceiver<Control>) {
    while let Some(m) = rx.recv().await {
        if write_frame(&mut send, &m).await.is_err() {
            break;
        }
    }
}

/// Input events share one long-lived stream, opened on first use.
async fn input_writer(conn: quinn::Connection, mut rx: mpsc::UnboundedReceiver<InputEvent>) {
    let mut stream: Option<quinn::SendStream> = None;
    while let Some(ev) = rx.recv().await {
        if stream.is_none() {
            match open_uni(&conn, StreamKind::Input).await {
                Ok(s) => stream = Some(s),
                Err(_) => return,
            }
        }
        if write_frame(stream.as_mut().unwrap(), &ev).await.is_err() {
            stream = None;
        }
    }
}

async fn watch_close(inner: Arc<Inner>, s: Arc<PeerSession>) {
    let reason = s.conn.closed().await;
    tracing::info!(peer = %s.name(), "disconnected: {reason}");
    remote::stop_viewing_local(&inner, &s, Some("connection lost".into()));
    remote::stop_hosting_session(&inner, &s, "connection lost");
    remote::withdraw_requests(&inner, &s.peer_id);
    crate::kvm::peer_gone(&inner, &s.peer_id);
    {
        let mut sessions = inner.sessions.lock().unwrap();
        if sessions.get(&s.peer_id).map(|x| x.conn.stable_id() == s.conn.stable_id()).unwrap_or(false) {
            sessions.remove(&s.peer_id);
        }
    }
    inner.emit(AgentEvent::PeersChanged);
}

async fn control_reader(inner: Arc<Inner>, s: Arc<PeerSession>, mut recv: quinn::RecvStream) {
    while let Ok(Some(m)) = read_frame::<_, Control>(&mut recv).await {
        handle_control(&inner, &s, m);
    }
    s.conn.close(0u32.into(), b"control stream ended");
}

fn handle_control(inner: &Arc<Inner>, s: &Arc<PeerSession>, m: Control) {
    let perms: Permissions = inner.permissions(&s.peer_id);
    match m {
        Control::Hello { .. } => {}
        Control::Ping(n) => {
            let _ = s.send(Control::Pong(n));
        }
        Control::Pong(n) => {
            s.pong.send_replace(n);
        }
        Control::System(action) => {
            if !perms.system_actions {
                let _ = s.send(Control::SystemResult {
                    action,
                    ok: false,
                    error: Some(format!("{} doesn't allow power actions from this device", inner.device_info().name)),
                });
                return;
            }
            let f = inner.backends.system_action.clone();
            let s = s.clone();
            tokio::task::spawn_blocking(move || {
                // Answer first: restart/shutdown may not leave time afterwards.
                let _ = s.send(Control::SystemResult { action, ok: true, error: None });
                std::thread::sleep(Duration::from_millis(300));
                if let Err(e) = f(action) {
                    tracing::warn!("system action {action:?} failed: {e}");
                    let _ = s.send(Control::Error(format!("{action:?} failed: {e}")));
                }
            });
        }
        Control::SystemResult { action, ok, error } => {
            inner.emit(AgentEvent::SystemActionResult { peer_id: s.peer_id.clone(), action, ok, error });
        }
        Control::Notify(n) => {
            if perms.notifications && !inner.settings.lock().unwrap().is_muted(&n.app) {
                (inner.backends.show_notification)(&s.name(), &n);
            }
        }
        Control::NotifyDismissed { .. } => {}
        Control::RemoteRequest { display, max_width, max_height, max_bitrate_kbps } => {
            remote::on_request(inner.clone(), s.clone(), display, max_width, max_height, max_bitrate_kbps);
        }
        Control::RemoteAccepted { session, width, height } => remote::on_accepted(inner.clone(), s.clone(), session, width, height),
        Control::RemoteDenied { reason } => remote::stop_viewing_local(inner, s, Some(reason)),
        Control::RemoteEnd { session } => remote::on_remote_end(inner, s, session),
        Control::KeyframeRequest { .. } => remote::on_keyframe_request(s),
        Control::RemoteStats { lost_frames, .. } => remote::on_stats(s, lost_frames),
        Control::RemoteResize { session, max_width, max_height } => remote::on_resize(s, session, max_width, max_height),
        Control::RemoteStatus { session, note } => remote::on_status(inner, s, session, note),
        Control::RemoteDisplays { session, displays, current } => remote::on_displays(s, session, displays, current),
        Control::RemoteSwitch { session, display } => remote::on_switch(s, session, display),
        Control::KvmEnter { x, y, home } => {
            if perms.kvm {
                crate::kvm::on_enter(inner, s, x, y, home);
            }
        }
        Control::KvmLeave { x, y } => crate::kvm::on_peer_leave(inner, &s.peer_id, x, y),
        Control::DragFiles { hash, entries } => crate::clipfiles::on_drag(inner, s, hash, entries),
        Control::Layout { dx, dy } => {
            // Keep both computers' arrangement the same, mirrored.
            let layout = tether_net::Layout { dx: -dx, dy: -dy };
            let changed = inner.store.lock().unwrap().update(&s.peer_id, |p| p.permissions.layout = Some(layout)).unwrap_or(false);
            if changed {
                crate::kvm::refresh(inner);
                inner.emit(AgentEvent::PeersChanged);
            }
        }
        Control::Error(msg) => inner.emit(AgentEvent::Error { message: format!("{}: {msg}", s.name()) }),
    }
}

async fn accept_uni(inner: Arc<Inner>, s: Arc<PeerSession>) {
    while let Ok(mut r) = s.conn.accept_uni().await {
        let inner = inner.clone();
        let s = s.clone();
        tokio::spawn(async move {
            match read_kind(&mut r).await {
                Ok(StreamKind::Clipboard) => {
                    if let Ok(Some(item)) = read_frame::<_, ClipboardItem>(&mut r).await {
                        if let tether_proto::ClipboardContent::Files(entries) = item.content {
                            crate::clipfiles::on_offer(&inner, &s, item.hash, entries);
                        } else if inner.permissions(&s.peer_id).clipboard {
                            inner.features.apply_clipboard(item);
                        }
                    }
                }
                Ok(StreamKind::Input) => {
                    while let Ok(Some(ev)) = read_frame::<_, InputEvent>(&mut r).await {
                        route_input(&inner, &s, ev);
                    }
                }
                Ok(StreamKind::Audio) => crate::remote::play_audio(&inner, &s, r).await,
                Ok(StreamKind::Share) => {
                    if let Ok(Some(item)) = read_frame::<_, tether_proto::ShareItem>(&mut r).await {
                        crate::share::receive(&inner, &s, item);
                    }
                }
                _ => {}
            }
        });
    }
}

fn route_input(inner: &Arc<Inner>, s: &Arc<PeerSession>, ev: InputEvent) {
    let ev = adjust_input(&inner.permissions(&s.peer_id), &mut s.pointer_residual.lock().unwrap(), ev);
    let host_target = s.host.lock().unwrap().as_ref().map(|h| h.geometry);
    if let Some(geo) = host_target {
        inner.features.inject(InjectMsg { ev, target: Some(geo), after: None });
    } else if s.kvm_in.load(Ordering::SeqCst) {
        crate::kvm::on_input(inner, s, ev);
    }
}

/// Apply this computer's scroll direction and pointer speed for the peer
/// that is controlling it. `residual` carries fractions of a pixel between
/// moves so slow motion isn't lost.
fn adjust_input(p: &Permissions, residual: &mut (f32, f32), ev: InputEvent) -> InputEvent {
    match ev {
        InputEvent::Scroll { dx, dy } if p.invert_scroll => InputEvent::Scroll { dx: -dx, dy: -dy },
        InputEvent::MouseDelta { dx, dy } if p.pointer_speed != 100 => {
            let k = p.pointer_speed.clamp(25, 400) as f32 / 100.0;
            let x = dx as f32 * k + residual.0;
            let y = dy as f32 * k + residual.1;
            let (rx, ry) = (x.trunc(), y.trunc());
            *residual = (x - rx, y - ry);
            InputEvent::MouseDelta { dx: rx as i32, dy: ry as i32 }
        }
        ev => ev,
    }
}

async fn accept_bi(inner: Arc<Inner>, s: Arc<PeerSession>) {
    while let Ok((mut send, mut recv)) = s.conn.accept_bi().await {
        let inner = inner.clone();
        let s = s.clone();
        tokio::spawn(async move {
            match read_kind(&mut recv).await {
                Ok(StreamKind::File) => receive_file(&inner, &s, send, recv).await,
                Ok(StreamKind::ClipboardFetch) => crate::clipfiles::serve(&inner, &s, send, recv).await,
                Ok(StreamKind::SpeedTest) => {
                    if let Err(e) = crate::speed::respond(&s, send, recv).await {
                        tracing::debug!("speed test: {e:#}");
                    }
                }
                _ => {
                    let _ = send.reset(1u32.into());
                }
            }
        });
    }
}

async fn read_datagrams(s: Arc<PeerSession>) {
    while let Ok(d) = s.conn.read_datagram().await {
        if let Ok(chunk) = tether_proto::decode::<VideoChunk>(&d) {
            remote::on_video_chunk(&s, chunk);
        }
    }
}

/// Throttles progress events to a few per second.
struct Progress {
    last: Instant,
}

impl Progress {
    fn due(&mut self, done: u64, total: u64) -> bool {
        if done == total || self.last.elapsed() > Duration::from_millis(250) {
            self.last = Instant::now();
            return true;
        }
        false
    }
}

async fn receive_file(inner: &Arc<Inner>, s: &Arc<PeerSession>, mut send: quinn::SendStream, mut recv: quinn::RecvStream) {
    let allowed = inner.permissions(&s.peer_id).files;
    let dir = inner.settings.lock().unwrap().download_dir.clone();
    let mut meta: Option<(u64, String)> = None;
    let mut prog = Progress { last: Instant::now() };
    let result = tether_files::receive_file(
        &mut recv,
        &mut send,
        &dir,
        |offer| {
            meta = Some((offer.transfer_id, offer.name.clone()));
            if allowed {
                Ok(())
            } else {
                Err("file transfers from this device are turned off".into())
            }
        },
        |offer, done| {
            if prog.due(done, offer.size) {
                inner.emit(AgentEvent::FileProgress {
                    transfer_id: offer.transfer_id,
                    peer_id: s.peer_id.clone(),
                    name: offer.name.clone(),
                    incoming: true,
                    done,
                    total: offer.size,
                });
            }
        },
    )
    .await;
    let _ = send.finish();
    if let Some((transfer_id, name)) = meta {
        let (path, error) = match result {
            Ok(p) => (Some(p.display().to_string()), None),
            Err(e) => (None, Some(e.to_string())),
        };
        inner.emit(AgentEvent::FileFinished { transfer_id, peer_id: s.peer_id.clone(), name, incoming: true, path, error });
    }
}

pub fn spawn_send_file(inner: &Arc<Inner>, s: &Arc<PeerSession>, path: PathBuf) -> u64 {
    let transfer_id = crate::js_id();
    let inner = inner.clone();
    let s = s.clone();
    tokio::spawn(async move {
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let r = async {
            let (mut send, mut recv) = open_bi(&s.conn, StreamKind::File).await?;
            let mut prog = Progress { last: Instant::now() };
            tether_files::send_file(&mut recv, &mut send, &path, transfer_id, |done, total| {
                if prog.due(done, total) {
                    inner.emit(AgentEvent::FileProgress {
                        transfer_id,
                        peer_id: s.peer_id.clone(),
                        name: name.clone(),
                        incoming: false,
                        done,
                        total,
                    });
                }
            })
            .await?;
            let _ = send.finish();
            anyhow::Ok(())
        }
        .await;
        inner.emit(AgentEvent::FileFinished {
            transfer_id,
            peer_id: s.peer_id.clone(),
            name,
            incoming: false,
            path: Some(path.display().to_string()),
            error: r.err().map(|e| e.to_string()),
        });
    });
    transfer_id
}

/// Keep trying to reach paired peers that are offline.
pub async fn reconnect_loop(inner: Arc<Inner>) {
    // Try soon after starting (where the peers were last seen), then every 10 s.
    let mut wait = Duration::from_secs(1);
    loop {
        tokio::time::sleep(wait).await;
        wait = Duration::from_secs(10);
        if inner.shut_down.load(Ordering::SeqCst) {
            return;
        }
        // A session whose connection has died but hasn't been cleaned up
        // yet must not block reconnecting.
        inner.sessions.lock().unwrap().retain(|_, s| alive(&s.conn));
        let offline: Vec<PairedPeer> = {
            let sessions = inner.sessions.lock().unwrap();
            inner.store.lock().unwrap().all().iter().filter(|p| !sessions.contains_key(&p.id)).cloned().collect()
        };
        for p in offline {
            let addrs = peer_addrs(&inner, &p);
            if addrs.is_empty() {
                continue;
            }
            let i = inner.clone();
            tokio::spawn(async move {
                let _ = dial_peer(&i, &p.id, addrs).await;
            });
        }
    }
}

/// Dial a paired peer, remembering why it failed (shown on its card).
pub async fn dial_peer(inner: &Arc<Inner>, peer_id: &str, addrs: Vec<SocketAddr>) -> Result<()> {
    let r = dial(inner, addrs.clone()).await;
    let changed = {
        let mut errors = inner.last_error.lock().unwrap();
        match &r {
            Ok(()) => errors.remove(peer_id).is_some(),
            Err(e) => {
                let msg = format!("{e:#}");
                let changed = errors.get(peer_id) != Some(&msg);
                if changed {
                    tracing::info!(peer = peer_id, ?addrs, "could not connect: {msg}");
                }
                errors.insert(peer_id.to_string(), msg);
                changed
            }
        }
    };
    if changed {
        inner.emit(AgentEvent::PeersChanged);
    }
    r
}

/// Addresses to try for a paired peer: where discovery last saw it, then
/// where it was last connected.
pub fn peer_addrs(inner: &Inner, p: &PairedPeer) -> Vec<SocketAddr> {
    let mut addrs: Vec<SocketAddr> = inner.discovered.lock().unwrap().get(&p.id).map(|d| d.addrs.clone()).unwrap_or_default();
    if let Some(a) = p.last_addr {
        if !addrs.contains(&a) {
            addrs.push(a);
        }
    }
    addrs
}

#[cfg(test)]
mod adjust_tests {
    use super::*;

    #[test]
    fn scroll_can_be_reversed() {
        let mut p = Permissions::default();
        let mut r = (0.0, 0.0);
        let ev = InputEvent::Scroll { dx: 1.0, dy: -2.0 };
        assert_eq!(adjust_input(&p, &mut r, ev), ev);
        p.invert_scroll = true;
        assert_eq!(adjust_input(&p, &mut r, ev), InputEvent::Scroll { dx: -1.0, dy: 2.0 });
    }

    #[test]
    fn pointer_speed_scales_and_keeps_slow_motion() {
        let mut p = Permissions { pointer_speed: 150, ..Default::default() };
        let mut r = (0.0, 0.0);
        assert_eq!(adjust_input(&p, &mut r, InputEvent::MouseDelta { dx: 10, dy: -4 }), InputEvent::MouseDelta { dx: 15, dy: -6 });
        // Half speed: four one-pixel moves still add up to two pixels.
        p.pointer_speed = 50;
        let total: i32 = (0..4)
            .map(|_| match adjust_input(&p, &mut r, InputEvent::MouseDelta { dx: 1, dy: 0 }) {
                InputEvent::MouseDelta { dx, .. } => dx,
                _ => unreachable!(),
            })
            .sum();
        assert_eq!(total, 2);
        // Absolute moves (the remote screen window) are left alone.
        let abs = InputEvent::MouseMove { x: 0.5, y: 0.5 };
        assert_eq!(adjust_input(&p, &mut r, abs), abs);
    }
}
