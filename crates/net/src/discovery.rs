//! Finding other Tether devices on the local network.
//!
//! Two independent methods feed one stream of events:
//! - mDNS (`_tether._udp`), the standard way, which some routers, Wi-Fi
//!   access points and OS mDNS services interfere with;
//! - a small UDP broadcast beacon on [`BEACON_PORT`], which usually gets
//!   through where multicast doesn't.
//!
//! A device is reported `Found` when either method sees it and `Lost` once
//! neither does.

use anyhow::Result;
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tether_proto::{Os, SERVICE_TYPE};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};

/// UDP port of the broadcast beacon.
pub const BEACON_PORT: u16 = 47801;
const BEACON_MAGIC: [u8; 4] = *b"TTHR";
const BEACON_EVERY: Duration = Duration::from_secs(3);
const BEACON_TTL: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPeer {
    pub id: String,
    pub name: String,
    pub os: Os,
    pub addrs: Vec<SocketAddr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryEvent {
    Found(DiscoveredPeer),
    Lost { id: String },
}

/// Which discovery methods to run.
#[derive(Debug, Clone)]
pub struct DiscoveryConfig {
    pub mdns: bool,
    pub beacon: bool,
    /// Port the beacon listens on and sends to.
    pub beacon_port: u16,
    /// Extra unicast addresses to send beacons to (used by tests).
    pub beacon_extra_targets: Vec<SocketAddr>,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self { mdns: true, beacon: true, beacon_port: BEACON_PORT, beacon_extra_targets: Vec::new() }
    }
}

pub struct Discovery {
    mdns: Option<(ServiceDaemon, String)>,
    /// Dropping this stops the beacon and merge tasks.
    _stop: watch::Sender<()>,
}

fn os_str(os: Os) -> &'static str {
    match os {
        Os::Windows => "windows",
        Os::MacOs => "macos",
        Os::Linux => "linux",
        Os::Other => "other",
    }
}

fn parse_os(s: &str) -> Os {
    match s {
        "windows" => Os::Windows,
        "macos" => Os::MacOs,
        "linux" => Os::Linux,
        _ => Os::Other,
    }
}

/// This machine's IPv4 addresses on local networks (no loopback).
pub fn local_ipv4s() -> Vec<Ipv4Addr> {
    let mut out: Vec<Ipv4Addr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.addr {
            if_addrs::IfAddr::V4(a) if !a.ip.is_loopback() && !a.ip.is_link_local() => Some(a.ip),
            _ => None,
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

fn broadcast_targets(port: u16, extra: &[SocketAddr]) -> Vec<SocketAddr> {
    let mut out = vec![SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::BROADCAST, port))];
    for i in if_addrs::get_if_addrs().unwrap_or_default() {
        if let if_addrs::IfAddr::V4(a) = i.addr {
            if a.ip.is_loopback() {
                continue;
            }
            if let Some(b) = a.broadcast {
                out.push(SocketAddr::V4(SocketAddrV4::new(b, port)));
            }
        }
    }
    out.extend_from_slice(extra);
    out.sort();
    out.dedup();
    out
}

#[derive(Serialize, Deserialize)]
struct Beacon {
    magic: [u8; 4],
    id: String,
    name: String,
    os: String,
    port: u16,
}

enum Source {
    Mdns,
    Beacon,
}

/// What a source saw, sent to the merger.
enum Seen {
    Found(Source, DiscoveredPeer),
    Lost(Source, String),
}

#[derive(Default)]
struct Entry {
    mdns: Option<DiscoveredPeer>,
    beacon: Option<(DiscoveredPeer, Instant)>,
    reported: Option<DiscoveredPeer>,
}

impl Entry {
    /// The combined view: name/os from whichever source has it, addresses from both.
    fn merged(&self) -> Option<DiscoveredPeer> {
        let base = self.mdns.clone().or_else(|| self.beacon.as_ref().map(|b| b.0.clone()))?;
        let mut addrs = base.addrs.clone();
        if let Some((b, _)) = &self.beacon {
            addrs.extend(b.addrs.iter().copied());
        }
        addrs.sort();
        addrs.dedup();
        Some(DiscoveredPeer { addrs, ..base })
    }
}

impl Discovery {
    /// Advertise this device and look for others. Events for this device
    /// itself are filtered out. Must be called inside a Tokio runtime.
    pub fn start(my_id: &str, my_name: &str, port: u16) -> Result<(Self, mpsc::Receiver<DiscoveryEvent>)> {
        Self::start_with(my_id, my_name, port, DiscoveryConfig::default())
    }

    pub fn start_with(my_id: &str, my_name: &str, port: u16, cfg: DiscoveryConfig) -> Result<(Self, mpsc::Receiver<DiscoveryEvent>)> {
        let (seen_tx, seen_rx) = mpsc::channel::<Seen>(64);
        let (tx, rx) = mpsc::channel(64);
        let (stop_tx, stop) = watch::channel(());
        let mut errors = Vec::new();

        let mdns = if cfg.mdns {
            match start_mdns(my_id, my_name, port, seen_tx.clone()) {
                Ok(d) => Some(d),
                Err(e) => {
                    tracing::warn!("mDNS discovery unavailable: {e:#}");
                    errors.push(e);
                    None
                }
            }
        } else {
            None
        };
        let beacon = if cfg.beacon {
            match start_beacon(my_id, my_name, port, &cfg, seen_tx.clone(), stop.clone()) {
                Ok(()) => true,
                Err(e) => {
                    tracing::warn!("broadcast discovery unavailable: {e:#}");
                    errors.push(e);
                    false
                }
            }
        } else {
            false
        };
        if mdns.is_none() && !beacon {
            if let Some(e) = errors.pop() {
                return Err(e);
            }
        }
        tokio::spawn(merge(seen_rx, tx, stop));
        Ok((Self { mdns, _stop: stop_tx }, rx))
    }
}

fn start_mdns(my_id: &str, my_name: &str, port: u16, seen: mpsc::Sender<Seen>) -> Result<(ServiceDaemon, String)> {
    let daemon = ServiceDaemon::new()?;
    let host = format!("tether-{my_id}.local.");
    let props = [("id", my_id), ("name", my_name), ("os", os_str(Os::current()))];
    let info = ServiceInfo::new(SERVICE_TYPE, my_id, &host, "", port, &props[..])?.enable_addr_auto();
    let fullname = info.get_fullname().to_string();
    daemon.register(info)?;

    let browse = daemon.browse(SERVICE_TYPE)?;
    let me = my_id.to_string();
    tokio::spawn(async move {
        // fullname -> id, so removals can be reported by id.
        let mut names: HashMap<String, String> = HashMap::new();
        while let Ok(ev) = browse.recv_async().await {
            let out = match ev {
                ServiceEvent::ServiceResolved(s) => {
                    let Some(id) = s.get_property_val_str("id").map(str::to_string) else { continue };
                    if id == me {
                        continue;
                    }
                    let port = s.get_port();
                    let mut addrs: Vec<SocketAddr> =
                        s.get_addresses().iter().map(|a| SocketAddr::new(a.to_ip_addr(), port)).filter(|a| a.is_ipv4()).collect();
                    addrs.sort();
                    names.insert(s.get_fullname().to_string(), id.clone());
                    Seen::Found(
                        Source::Mdns,
                        DiscoveredPeer {
                            name: s.get_property_val_str("name").unwrap_or(&id).to_string(),
                            os: parse_os(s.get_property_val_str("os").unwrap_or("")),
                            id,
                            addrs,
                        },
                    )
                }
                ServiceEvent::ServiceRemoved(_, fullname) => match names.remove(&fullname) {
                    Some(id) => Seen::Lost(Source::Mdns, id),
                    None => continue,
                },
                _ => continue,
            };
            if seen.send(out).await.is_err() {
                break;
            }
        }
    });
    Ok((daemon, fullname))
}

fn beacon_socket(port: u16) -> Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    // Several Tether instances on one machine (e.g. tests) share the port.
    s.set_reuse_address(true)?;
    // Linux shares UDP ports with SO_REUSEADDR alone; BSDs (macOS) need SO_REUSEPORT.
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android", target_os = "solaris", target_os = "illumos"))))]
    s.set_reuse_port(true)?;
    s.set_broadcast(true)?;
    s.set_nonblocking(true)?;
    s.bind(&SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port)).into())?;
    Ok(UdpSocket::from_std(s.into())?)
}

fn start_beacon(my_id: &str, my_name: &str, port: u16, cfg: &DiscoveryConfig, seen: mpsc::Sender<Seen>, mut stop: watch::Receiver<()>) -> Result<()> {
    let sock = Arc::new(beacon_socket(cfg.beacon_port)?);
    let packet = tether_proto::encode(&Beacon {
        magic: BEACON_MAGIC,
        id: my_id.to_string(),
        name: my_name.to_string(),
        os: os_str(Os::current()).to_string(),
        port,
    })?;

    // Sender.
    let (s2, mut stop2, beacon_port, extra) = (sock.clone(), stop.clone(), cfg.beacon_port, cfg.beacon_extra_targets.clone());
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(BEACON_EVERY);
        let mut warned = false;
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = stop2.changed() => break,
            }
            let mut sent = false;
            for t in broadcast_targets(beacon_port, &extra) {
                match s2.send_to(&packet, t).await {
                    Ok(_) => sent = true,
                    Err(e) => tracing::trace!("beacon to {t}: {e}"),
                }
            }
            if !sent && !warned {
                warned = true;
                tracing::warn!("could not send discovery broadcasts on any network");
            }
        }
    });

    // Receiver.
    let me = my_id.to_string();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 1500];
        loop {
            let (n, from) = tokio::select! {
                r = sock.recv_from(&mut buf) => match r {
                    Ok(r) => r,
                    Err(e) => {
                        // Windows reports ICMP "port unreachable" as a receive error; keep going.
                        tracing::trace!("beacon receive: {e}");
                        continue;
                    }
                },
                _ = stop.changed() => break,
            };
            let Ok(b) = tether_proto::decode::<Beacon>(&buf[..n]) else { continue };
            if b.magic != BEACON_MAGIC || b.id == me || b.port == 0 {
                continue;
            }
            let peer = DiscoveredPeer { name: b.name, os: parse_os(&b.os), addrs: vec![SocketAddr::new(from.ip(), b.port)], id: b.id };
            if seen.send(Seen::Found(Source::Beacon, peer)).await.is_err() {
                break;
            }
        }
    });
    Ok(())
}

/// Combine both sources into Found/Lost events, expiring silent beacons.
async fn merge(mut seen: mpsc::Receiver<Seen>, tx: mpsc::Sender<DiscoveryEvent>, mut stop: watch::Receiver<()>) {
    let mut peers: HashMap<String, Entry> = HashMap::new();
    let mut sweep = tokio::time::interval(Duration::from_secs(3));
    loop {
        let changed: Vec<String> = tokio::select! {
            s = seen.recv() => match s {
                Some(Seen::Found(src, p)) => {
                    let id = p.id.clone();
                    let e = peers.entry(id.clone()).or_default();
                    match src {
                        Source::Mdns => e.mdns = Some(p),
                        Source::Beacon => e.beacon = Some((p, Instant::now())),
                    }
                    vec![id]
                }
                Some(Seen::Lost(Source::Mdns, id)) => {
                    if let Some(e) = peers.get_mut(&id) { e.mdns = None; }
                    vec![id]
                }
                Some(Seen::Lost(Source::Beacon, id)) => {
                    if let Some(e) = peers.get_mut(&id) { e.beacon = None; }
                    vec![id]
                }
                None => break,
            },
            _ = sweep.tick() => {
                let mut ids = Vec::new();
                for (id, e) in peers.iter_mut() {
                    if e.beacon.as_ref().is_some_and(|(_, t)| t.elapsed() > BEACON_TTL) {
                        e.beacon = None;
                        ids.push(id.clone());
                    }
                }
                ids
            }
            _ = stop.changed() => break,
        };
        for id in changed {
            let Some(e) = peers.get_mut(&id) else { continue };
            let now = e.merged();
            if now == e.reported {
                continue;
            }
            let ev = match &now {
                Some(p) => DiscoveryEvent::Found(p.clone()),
                None => DiscoveryEvent::Lost { id: id.clone() },
            };
            e.reported = now;
            if e.reported.is_none() {
                peers.remove(&id);
            }
            if tx.send(ev).await.is_err() {
                return;
            }
        }
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        if let Some((daemon, fullname)) = &self.mdns {
            let _ = daemon.unregister(fullname);
            let _ = daemon.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn beacons_find_each_other() {
        // Both on one machine: share a beacon port and also send to loopback.
        let port = 47_000 + (std::process::id() % 500) as u16;
        let cfg = DiscoveryConfig {
            mdns: false,
            beacon: true,
            beacon_port: port,
            beacon_extra_targets: vec![SocketAddr::from(([127, 0, 0, 1], port))],
        };
        let (_a, mut ra) = Discovery::start_with("aaaa", "Alpha", 1111, cfg.clone()).unwrap();
        let (b, mut rb) = Discovery::start_with("bbbb", "Beta", 2222, cfg).unwrap();
        let found = tokio::time::timeout(Duration::from_secs(10), ra.recv()).await.unwrap().unwrap();
        let DiscoveryEvent::Found(p) = found else { panic!("{found:?}") };
        assert_eq!((p.id.as_str(), p.name.as_str(), p.os), ("bbbb", "Beta", Os::current()));
        assert!(p.addrs.iter().all(|a| a.port() == 2222), "{:?}", p.addrs);
        let found = tokio::time::timeout(Duration::from_secs(10), rb.recv()).await.unwrap().unwrap();
        assert!(matches!(found, DiscoveryEvent::Found(p) if p.id == "aaaa"));
        drop(b);
    }

    #[test]
    fn entry_merges_addresses() {
        let p = |a: &str| DiscoveredPeer { id: "x".into(), name: "X".into(), os: Os::Linux, addrs: vec![a.parse().unwrap()] };
        let e = Entry { mdns: Some(p("10.0.0.2:1")), beacon: Some((p("10.0.0.3:1"), Instant::now())), reported: None };
        assert_eq!(e.merged().unwrap().addrs.len(), 2);
        assert!(Entry::default().merged().is_none());
    }
}
