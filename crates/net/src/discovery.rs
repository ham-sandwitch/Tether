//! Finding other Tether devices on the local network with mDNS.

use anyhow::Result;
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use std::collections::HashMap;
use std::net::SocketAddr;
use tether_proto::{Os, SERVICE_TYPE};
use tokio::sync::mpsc;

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

pub struct Discovery {
    daemon: ServiceDaemon,
    fullname: String,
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

impl Discovery {
    /// Advertise this device and browse for others. Events for this device
    /// itself are filtered out.
    pub fn start(my_id: &str, my_name: &str, port: u16) -> Result<(Self, mpsc::Receiver<DiscoveryEvent>)> {
        let daemon = ServiceDaemon::new()?;
        let host = format!("tether-{my_id}.local.");
        let props = [("id", my_id), ("name", my_name), ("os", os_str(Os::current()))];
        let info = ServiceInfo::new(SERVICE_TYPE, my_id, &host, "", port, &props[..])?.enable_addr_auto();
        let fullname = info.get_fullname().to_string();
        daemon.register(info)?;

        let browse = daemon.browse(SERVICE_TYPE)?;
        let (tx, rx) = mpsc::channel(64);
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
                        DiscoveryEvent::Found(DiscoveredPeer {
                            name: s.get_property_val_str("name").unwrap_or(&id).to_string(),
                            os: parse_os(s.get_property_val_str("os").unwrap_or("")),
                            id,
                            addrs,
                        })
                    }
                    ServiceEvent::ServiceRemoved(_, fullname) => match names.remove(&fullname) {
                        Some(id) => DiscoveryEvent::Lost { id },
                        None => continue,
                    },
                    _ => continue,
                };
                if tx.send(out).await.is_err() {
                    break;
                }
            }
        });
        Ok((Self { daemon, fullname }, rx))
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        let _ = self.daemon.unregister(&self.fullname);
        let _ = self.daemon.shutdown();
    }
}
