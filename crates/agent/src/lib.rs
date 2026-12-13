//! The Tether agent: one background service per machine that serves this
//! machine to its paired peers and drives every feature in both directions.
//!
//! The Tauri app (or `tetherd`, the headless binary) creates one [`Agent`],
//! calls its methods from the UI, and shows the [`AgentEvent`]s it emits.

mod backends;
mod clipfiles;
mod kvm;
mod lid;
mod share;
mod remote;
mod session;
mod settings;
mod speed;

pub use backends::Backends;
pub use settings::Settings;

use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tether_net::{DiscoveredPeer, DiscoveryEvent, Identity, LinkStats, Node, PairedPeer, PeerStore, Permissions};
use tether_proto::{Control, DeviceInfo, Os, SystemAction};
use tokio::sync::{broadcast, oneshot};

/// Default UDP port. If it's taken, any free port is used (peers find it via mDNS).
pub const DEFAULT_PORT: u16 = 47800;

pub struct AgentConfig {
    /// Where identity, peers and settings are stored.
    pub config_dir: PathBuf,
    /// Address to listen on; port 0 means [`DEFAULT_PORT`] or any free port.
    pub listen: SocketAddr,
    /// Advertise and browse with mDNS.
    pub discovery: Option<tether_net::DiscoveryConfig>,
    /// Program and leading arguments that start the viewer window; the agent
    /// appends the loopback address and a one-time token.
    pub viewer_command: Option<(PathBuf, Vec<String>)>,
    pub backends: Backends,
}

impl AgentConfig {
    /// Defaults for the desktop app: per-user config dir, all interfaces, mDNS on.
    pub fn desktop(viewer_command: Option<(PathBuf, Vec<String>)>) -> Result<Self> {
        let dirs = directories::ProjectDirs::from("app", "Tether", "Tether").context("no home directory")?;
        Ok(Self {
            config_dir: dirs.config_dir().to_path_buf(),
            listen: "0.0.0.0:0".parse().unwrap(),
            discovery: Some(tether_net::DiscoveryConfig::default()),
            viewer_command,
            backends: Backends::system(),
        })
    }
}

/// What the UI needs to know about a device.
#[derive(Debug, Clone, Serialize)]
pub struct PeerView {
    pub id: String,
    pub name: String,
    pub os: Os,
    pub paired: bool,
    pub online: bool,
    pub permissions: Option<Permissions>,
    pub can_wake: bool,
    pub viewing: bool,
    /// Viewing was requested and the other device hasn't answered yet.
    pub view_pending: bool,
    pub hosting: bool,
    pub kvm_active: bool,
    /// Last connection speed test.
    pub link: Option<LinkStats>,
    /// Why the last attempt to connect failed, while offline.
    pub last_error: Option<String>,
    /// Where it was last connected, e.g. "192.168.1.20:47800".
    pub last_addr: Option<String>,
    /// Its screens, while connected.
    pub displays: Vec<tether_proto::DisplayInfo>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    PeersChanged,
    PairingCode { code: String, expires_in_secs: u64 },
    PairingClosed,
    Paired { peer_id: String, name: String },
    PairingFailed { reason: String },
    /// A peer wants to view and control this machine; answer with
    /// [`Agent::answer_remote_request`].
    RemoteRequest { request_id: u64, peer_id: String, name: String },
    /// A request from `RemoteRequest` was answered, timed out or withdrawn:
    /// close its prompt.
    RemoteRequestClosed { request_id: u64 },
    /// A connection speed test finished.
    SpeedTest { peer_id: String, result: Option<LinkStats>, error: Option<String> },
    /// This machine is (or stopped) being viewed by a peer.
    Hosting { peer_id: String, name: String, active: bool },
    /// This machine is (or stopped) viewing a peer.
    Viewing { peer_id: String, active: bool, reason: Option<String> },
    FileProgress { transfer_id: u64, peer_id: String, name: String, incoming: bool, done: u64, total: u64 },
    FileFinished { transfer_id: u64, peer_id: String, name: String, incoming: bool, path: Option<String>, error: Option<String> },
    NotificationsStatus { status: String, detail: Option<String> },
    SystemActionResult { peer_id: String, action: SystemAction, ok: bool, error: Option<String> },
    Kvm { peer_id: String, active: bool },
    /// A peer sent a link (opened) or text (now on the clipboard).
    Shared { name: String, what: String, text: String },
    /// The pointer was locked to this computer (Ctrl+Alt+L), or unlocked.
    KvmLocked { locked: bool },
    /// macOS: sound being shared has been pure silence since it started,
    /// which usually means System Audio Recording is off for Tether.
    AudioSilent,
    /// Files are being dragged against the screen edge at (x, y), in pointer
    /// coordinates: show a spot to drop them on (hide it when `show` is false).
    DragEdge { show: bool, x: f64, y: f64, vertical: bool },
    /// Files arrived by dragging: show them in the file manager.
    Reveal { path: String },
    Error { message: String },
}

pub(crate) struct PairingWindow {
    code: String,
    expires: Instant,
    failures: u32,
}

pub(crate) struct Inner {
    pub node: Node,
    pub store: Mutex<PeerStore>,
    pub settings: Mutex<Settings>,
    pub settings_path: PathBuf,
    pub sessions: Mutex<HashMap<String, Arc<session::PeerSession>>>,
    /// Why the last attempt to reach each offline peer failed.
    pub last_error: Mutex<HashMap<String, String>>,
    pub discovered: Mutex<HashMap<String, DiscoveredPeer>>,
    pub events: broadcast::Sender<AgentEvent>,
    pub pairing: Mutex<Option<PairingWindow>>,
    /// Pending "may I view your screen?" prompts: id -> (asking peer, answer).
    pub remote_requests: Mutex<HashMap<u64, (String, oneshot::Sender<bool>)>>,
    pub backends: Backends,
    pub viewer_command: Option<(PathBuf, Vec<String>)>,
    pub info: Mutex<DeviceInfo>,
    pub features: backends::FeatureHandles,
    /// How notification reading started: (status, detail).
    pub notifications_status: Mutex<Option<(String, Option<String>)>>,
    pub kvm: kvm::KvmState,
    pub shut_down: std::sync::atomic::AtomicBool,
    /// The runtime the agent was started on. Synchronous methods enter it so
    /// they can be called from any thread (e.g. a UI main thread).
    pub rt: tokio::runtime::Handle,
}

impl Inner {
    pub fn emit(&self, e: AgentEvent) {
        let _ = self.events.send(e);
    }

    pub fn session(&self, peer_id: &str) -> Option<Arc<session::PeerSession>> {
        self.sessions.lock().unwrap().get(peer_id).cloned()
    }

    pub fn peer(&self, peer_id: &str) -> Option<PairedPeer> {
        self.store.lock().unwrap().get(peer_id).cloned()
    }

    pub fn permissions(&self, peer_id: &str) -> Permissions {
        self.peer(peer_id).map(|p| p.permissions).unwrap_or_default()
    }

    /// How shortcuts typed here should carry over to `peer_id`.
    pub fn shortcut_map(&self, peer_id: &str) -> tether_proto::ShortcutMap {
        match self.peer(peer_id) {
            Some(p) if p.permissions.shortcuts == tether_net::Shortcuts::Natural => tether_proto::ShortcutMap::natural(Os::current(), p.os),
            _ => tether_proto::ShortcutMap::AsIs,
        }
    }

    pub fn device_info(&self) -> DeviceInfo {
        self.info.lock().unwrap().clone()
    }

    /// This computer's screens right now.
    pub fn displays(&self) -> Vec<tether_proto::DisplayInfo> {
        (self.backends.displays)().into_iter().map(|(d, _)| d).collect()
    }

    pub fn my_id(&self) -> String {
        self.node.identity.device_id()
    }
}

#[derive(Clone)]
pub struct Agent {
    pub(crate) inner: Arc<Inner>,
    _discovery: Option<Arc<tether_net::Discovery>>,
}

fn bind(identity: Identity, listen: SocketAddr) -> Result<Node> {
    if listen.port() == 0 {
        let preferred = SocketAddr::new(listen.ip(), DEFAULT_PORT);
        if let Ok(n) = Node::bind(identity.clone(), preferred) {
            return Ok(n);
        }
    }
    Node::bind(identity, listen)
}

impl Agent {
    /// Start the agent. Must be called inside a Tokio runtime.
    pub async fn start(cfg: AgentConfig) -> Result<Self> {
        std::fs::create_dir_all(&cfg.config_dir)?;
        let identity = Identity::load_or_create(&cfg.config_dir)?;
        let store = PeerStore::open(cfg.config_dir.join("peers.json"))?;
        let settings_path = cfg.config_dir.join("settings.json");
        let settings = Settings::load(&settings_path);
        let node = bind(identity, cfg.listen)?;
        let port = node.local_addr()?.port();
        let info = DeviceInfo {
            id: node.identity.device_id(),
            name: settings.device_name.clone(),
            os: Os::current(),
            macs: tether_system::local_macs(),
            displays: (cfg.backends.displays)().into_iter().map(|(d, _)| d).collect(),
        };
        let (events, _) = broadcast::channel(256);
        let inner = Arc::new(Inner {
            node,
            store: Mutex::new(store),
            settings: Mutex::new(settings),
            settings_path,
            sessions: Mutex::new(HashMap::new()),
            last_error: Mutex::new(HashMap::new()),
            discovered: Mutex::new(HashMap::new()),
            events,
            pairing: Mutex::new(None),
            remote_requests: Mutex::new(HashMap::new()),
            features: backends::FeatureHandles::default(),
            notifications_status: Mutex::new(None),
            backends: cfg.backends,
            viewer_command: cfg.viewer_command,
            info: Mutex::new(info),
            kvm: kvm::KvmState::default(),
            shut_down: std::sync::atomic::AtomicBool::new(false),
            rt: tokio::runtime::Handle::current(),
        });
        tracing::info!(id = %inner.my_id(), port, "agent started");

        tokio::spawn(session::accept_loop(inner.clone()));
        tokio::spawn(session::reconnect_loop(inner.clone()));
        backends::start_features(&inner);
        kvm::start(&inner);
        lid::start(&inner);

        let discovery = if let Some(dcfg) = cfg.discovery {
            let name = inner.settings.lock().unwrap().device_name.clone();
            match tether_net::Discovery::start_with(&inner.my_id(), &name, port, dcfg) {
                Ok((d, rx)) => {
                    tokio::spawn(discovery_loop(inner.clone(), rx));
                    Some(Arc::new(d))
                }
                Err(e) => {
                    tracing::warn!("discovery unavailable: {e:#}");
                    None
                }
            }
        } else {
            None
        };
        Ok(Self { inner, _discovery: discovery })
    }

    /// Close every connection and stop listening.
    pub async fn shutdown(&self) {
        self.inner.shut_down.store(true, std::sync::atomic::Ordering::SeqCst);
        let sessions: Vec<_> = self.inner.sessions.lock().unwrap().drain().map(|(_, s)| s).collect();
        for s in sessions {
            remote::stop_hosting_session(&self.inner, &s, "shutting down");
            s.conn.close(0u32.into(), b"shutting down");
        }
        lid::release(&self.inner).await;
        self.inner.node.endpoint.close(0u32.into(), b"shutting down");
        let _ = tokio::time::timeout(Duration::from_secs(2), self.inner.node.endpoint.wait_idle()).await;
    }

    pub fn subscribe(&self) -> broadcast::Receiver<AgentEvent> {
        self.inner.events.subscribe()
    }

    /// How notification reading started, as in [`AgentEvent::NotificationsStatus`]
    /// (which is sent during [`Agent::start`], before anyone can subscribe).
    pub fn notifications_status(&self) -> Option<(String, Option<String>)> {
        self.inner.notifications_status.lock().unwrap().clone()
    }

    pub fn device_id(&self) -> String {
        self.inner.my_id()
    }

    /// Files were dropped on the screen-edge drop spot: take them, and the
    /// pointer, to the other computer.
    pub fn drop_across(&self, paths: Vec<PathBuf>) {
        kvm::drop_across(&self.inner, paths);
    }

    /// Send files to `peer_id` as if dropped on the screen edge (for tests;
    /// the pointer stays put).
    #[doc(hidden)]
    pub fn drag_files_to(&self, peer_id: &str, paths: Vec<PathBuf>) {
        clipfiles::send_drag(&self.inner, peer_id, paths);
    }

    /// This computer's screens, for arranging them next to another's.
    pub fn displays(&self) -> Vec<tether_proto::DisplayInfo> {
        self.inner.displays()
    }

    /// Addresses other computers on the local network can reach this one at.
    pub fn local_addresses(&self) -> Vec<SocketAddr> {
        let port = self.inner.node.local_addr().map(|a| a.port()).unwrap_or(DEFAULT_PORT);
        tether_net::local_ipv4s().into_iter().map(|ip| SocketAddr::new(ip.into(), port)).collect()
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.inner.node.local_addr()
    }

    pub fn settings(&self) -> Settings {
        self.inner.settings.lock().unwrap().clone()
    }

    pub fn set_settings(&self, s: Settings) -> Result<()> {
        let _rt = self.inner.rt.enter();
        s.save(&self.inner.settings_path)?;
        self.inner.info.lock().unwrap().name = s.device_name.clone();
        *self.inner.settings.lock().unwrap() = s;
        // Crossing rules come from Settings.
        kvm::refresh(&self.inner);
        Ok(())
    }

    /// Paired and discovered devices, paired first.
    pub fn peers(&self) -> Vec<PeerView> {
        let inner = &self.inner;
        let sessions = inner.sessions.lock().unwrap();
        let discovered = inner.discovered.lock().unwrap();
        let kvm_peer = inner.kvm.active_peer();
        let errors = inner.last_error.lock().unwrap().clone();
        let mut out: Vec<PeerView> = inner
            .store
            .lock()
            .unwrap()
            .all()
            .iter()
            .map(|p| {
                let s = sessions.get(&p.id);
                PeerView {
                    id: p.id.clone(),
                    name: p.name.clone(),
                    os: p.os,
                    paired: true,
                    online: s.is_some(),
                    permissions: Some(p.permissions.clone()),
                    can_wake: !p.macs.is_empty(),
                    viewing: s.map(|s| s.is_viewing()).unwrap_or(false),
                    view_pending: s.map(|s| s.is_view_pending()).unwrap_or(false),
                    hosting: s.map(|s| s.is_hosting()).unwrap_or(false),
                    kvm_active: kvm_peer.as_deref() == Some(p.id.as_str()),
                    link: p.link,
                    last_error: if s.is_some() { None } else { errors.get(&p.id).cloned() },
                    last_addr: p.last_addr.map(|a| a.to_string()),
                    displays: s.map(|s| s.displays()).unwrap_or_default(),
                }
            })
            .collect();
        for d in discovered.values() {
            if !out.iter().any(|p| p.id == d.id) {
                out.push(PeerView {
                    id: d.id.clone(),
                    name: d.name.clone(),
                    os: d.os,
                    paired: false,
                    online: true,
                    permissions: None,
                    can_wake: false,
                    viewing: false,
                    view_pending: false,
                    hosting: false,
                    kvm_active: false,
                    link: None,
                    last_error: None,
                    last_addr: None,
                    displays: Vec::new(),
                });
            }
        }
        out
    }

    /// Show a pairing code for 2 minutes; the other device types it in.
    pub fn open_pairing(&self) -> String {
        let _rt = self.inner.rt.enter();
        let code = tether_net::pairing::generate_code();
        let secs = 120;
        *self.inner.pairing.lock().unwrap() =
            Some(PairingWindow { code: code.clone(), expires: Instant::now() + Duration::from_secs(secs), failures: 0 });
        self.inner.emit(AgentEvent::PairingCode { code: code.clone(), expires_in_secs: secs });
        let inner = self.inner.clone();
        let c2 = code.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(secs)).await;
            let mut p = inner.pairing.lock().unwrap();
            if p.as_ref().map(|w| w.code == c2).unwrap_or(false) {
                *p = None;
                drop(p);
                inner.emit(AgentEvent::PairingClosed);
            }
        });
        code
    }

    pub fn close_pairing(&self) {
        let _rt = self.inner.rt.enter();
        if self.inner.pairing.lock().unwrap().take().is_some() {
            self.inner.emit(AgentEvent::PairingClosed);
        }
    }

    /// Pair with a discovered device (by id) or an address ("192.168.1.20:47800").
    pub async fn pair(&self, target: &str, code: &str) -> Result<PairedPeer> {
        let addrs: Vec<SocketAddr> = match self.inner.discovered.lock().unwrap().get(target) {
            Some(d) => d.addrs.clone(),
            None => vec![parse_peer_addr(target).map_err(|_| anyhow!("unknown device or address: {target}"))?],
        };
        let r = session::pair_with(&self.inner, addrs, code).await;
        match &r {
            Ok(p) => self.inner.emit(AgentEvent::Paired { peer_id: p.id.clone(), name: p.name.clone() }),
            Err(e) => self.inner.emit(AgentEvent::PairingFailed { reason: e.to_string() }),
        }
        r
    }

    pub fn unpair(&self, peer_id: &str) -> Result<()> {
        let _rt = self.inner.rt.enter();
        self.inner.store.lock().unwrap().remove(peer_id)?;
        if let Some(s) = self.inner.sessions.lock().unwrap().remove(peer_id) {
            s.conn.close(1u32.into(), b"unpaired");
        }
        self.inner.emit(AgentEvent::PeersChanged);
        Ok(())
    }

    pub fn set_permissions(&self, peer_id: &str, perms: Permissions) -> Result<()> {
        let _rt = self.inner.rt.enter();
        let before = self.inner.peer(peer_id).map(|p| p.permissions.layout);
        let layout = perms.layout;
        if !self.inner.store.lock().unwrap().update(peer_id, |p| p.permissions = perms)? {
            bail!("not paired with {peer_id}");
        }
        if let (Some(l), Some(s)) = (layout.filter(|_| before != Some(layout)), self.inner.session(peer_id)) {
            // The other computer keeps the same arrangement, seen from its side.
            let _ = s.send(Control::Layout { dx: l.dx, dy: l.dy });
        }
        kvm::refresh(&self.inner);
        self.inner.emit(AgentEvent::PeersChanged);
        Ok(())
    }

    /// Try to reach a paired peer now, at every address it's known by.
    pub async fn reconnect(&self, peer_id: &str) -> Result<()> {
        let peer = self.inner.peer(peer_id).ok_or_else(|| anyhow!("not paired with {peer_id}"))?;
        if self.inner.session(peer_id).is_some() {
            return Ok(());
        }
        let addrs = session::peer_addrs(&self.inner, &peer);
        if addrs.is_empty() {
            bail!("no known address for {}; use Connect by address", peer.name);
        }
        session::dial_peer(&self.inner, peer_id, addrs).await
    }

    /// Connect now to a paired peer at a known address (useful when mDNS is
    /// blocked on the network).
    pub async fn connect(&self, addr: SocketAddr) -> Result<()> {
        session::dial(&self.inner, vec![addr]).await
    }

    pub fn send_files(&self, peer_id: &str, paths: Vec<PathBuf>) -> Result<Vec<u64>> {
        let _rt = self.inner.rt.enter();
        let s = self.inner.session(peer_id).context("device is offline")?;
        Ok(paths.into_iter().map(|p| session::spawn_send_file(&self.inner, &s, p)).collect())
    }

    pub async fn system_action(&self, peer_id: &str, action: SystemAction) -> Result<()> {
        let s = self.inner.session(peer_id).context("device is offline")?;
        s.send(Control::System(action))
    }

    /// Send a link (opened there), text (put on its clipboard) or a media key.
    pub async fn share(&self, peer_id: &str, item: tether_proto::ShareItem) -> Result<()> {
        share::send(&self.inner, peer_id, item).await
    }

    pub async fn wake(&self, peer_id: &str) -> Result<()> {
        let p = self.inner.peer(peer_id).context("not paired")?;
        if p.macs.is_empty() {
            bail!("no network address known for waking {}", p.name);
        }
        for mac in p.macs {
            tether_system::wake(mac).await?;
        }
        Ok(())
    }

    /// Measure the connection to a peer in both directions (about 4 s) and
    /// remember the result for choosing screen-sharing quality.
    pub async fn speed_test(&self, peer_id: &str) -> Result<LinkStats> {
        let r = speed_test(&self.inner, peer_id, 2_000).await;
        match &r {
            Ok(l) => self.inner.emit(AgentEvent::SpeedTest { peer_id: peer_id.into(), result: Some(*l), error: None }),
            Err(e) => self.inner.emit(AgentEvent::SpeedTest { peer_id: peer_id.into(), result: None, error: Some(format!("{e:#}")) }),
        }
        r
    }

    /// Ask to view and control a peer's screen. Opens the viewer window
    /// once the peer accepts.
    pub async fn start_remote(&self, peer_id: &str, display: Option<u32>) -> Result<()> {
        remote::request(&self.inner, peer_id, display).await
    }

    pub fn stop_remote(&self, peer_id: &str) {
        let _rt = self.inner.rt.enter();
        remote::stop_viewing(&self.inner, peer_id);
    }

    /// Stop a peer from viewing this machine.
    pub fn stop_hosting(&self, peer_id: &str) {
        let _rt = self.inner.rt.enter();
        remote::stop_hosting(&self.inner, peer_id, "ended by the host");
    }

    pub fn answer_remote_request(&self, request_id: u64, accept: bool) {
        let _rt = self.inner.rt.enter();
        if let Some((_, tx)) = self.inner.remote_requests.lock().unwrap().remove(&request_id) {
            let _ = tx.send(accept);
        }
    }

    pub fn download_dir(&self) -> PathBuf {
        self.inner.settings.lock().unwrap().download_dir.clone()
    }
}

/// Run a speed test and save the result on the paired peer.
pub(crate) async fn speed_test(inner: &Arc<Inner>, peer_id: &str, millis: u32) -> Result<LinkStats> {
    let mut s = inner.session(peer_id).context("device is offline")?;
    let link = match speed::run(&s, millis).await {
        Ok(l) => l,
        // The connection went away during the test (the other computer
        // restarted Tether, say). Test the one that takes its place.
        Err(e) if s.conn.close_reason().is_some() => {
            s = replacement(inner, &s, Duration::from_secs(5)).await.ok_or(e)?;
            speed::run(&s, millis).await?
        }
        Err(e) => return Err(e),
    };
    tracing::info!(peer = %s.name(), "speed test: down {:.0} Mbit/s, up {:.0} Mbit/s, {} ms", link.down_mbps, link.up_mbps, link.rtt_ms);
    inner.store.lock().unwrap().update(peer_id, |p| p.link = Some(link))?;
    inner.emit(AgentEvent::PeersChanged);
    Ok(link)
}

/// The live session that takes over from `old`, if one is set up in time.
async fn replacement(inner: &Inner, old: &Arc<session::PeerSession>, within: Duration) -> Option<Arc<session::PeerSession>> {
    let deadline = Instant::now() + within;
    loop {
        let new = inner.session(&old.peer_id).filter(|s| !Arc::ptr_eq(s, old) && s.conn.close_reason().is_none());
        if new.is_some() || Instant::now() >= deadline {
            return new;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A random id that survives the trip through JavaScript, whose numbers are
/// exact only up to 2^53.
pub(crate) fn js_id() -> u64 {
    rand::random::<u64>() >> 11
}

/// Parse an address typed by a person: `192.168.1.20:47800`, or just the IP
/// for the default port.
pub fn parse_peer_addr(s: &str) -> Result<SocketAddr> {
    let s = s.trim();
    if let Ok(a) = s.parse::<SocketAddr>() {
        return Ok(a);
    }
    let ip: std::net::IpAddr = s.trim_start_matches('[').trim_end_matches(']').parse().map_err(|_| anyhow!("enter an address like 192.168.1.20"))?;
    Ok(SocketAddr::new(ip, DEFAULT_PORT))
}

async fn discovery_loop(inner: Arc<Inner>, mut rx: tokio::sync::mpsc::Receiver<DiscoveryEvent>) {
    while let Some(ev) = rx.recv().await {
        match ev {
            DiscoveryEvent::Found(p) => {
                let paired = inner.peer(&p.id).is_some();
                let id = p.id.clone();
                let online = inner.session(&p.id).is_some();
                let addrs = p.addrs.clone();
                inner.discovered.lock().unwrap().insert(p.id.clone(), p);
                inner.emit(AgentEvent::PeersChanged);
                if paired && !online {
                    let i = inner.clone();
                    tokio::spawn(async move {
                        let _ = session::dial_peer(&i, &id, addrs).await;
                    });
                }
            }
            DiscoveryEvent::Lost { id } => {
                inner.discovered.lock().unwrap().remove(&id);
                inner.emit(AgentEvent::PeersChanged);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_typed_addresses() {
        assert_eq!(parse_peer_addr("192.168.1.20").unwrap(), "192.168.1.20:47800".parse().unwrap());
        assert_eq!(parse_peer_addr(" 10.0.0.5:5000 ").unwrap(), "10.0.0.5:5000".parse().unwrap());
        assert_eq!(parse_peer_addr("fe80::1").unwrap().port(), DEFAULT_PORT);
        assert!(parse_peer_addr("my-mac").is_err());
    }
}
