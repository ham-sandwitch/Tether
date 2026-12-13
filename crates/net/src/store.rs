//! Paired peers and their per-feature permissions, stored as JSON.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tether_proto::{Edge, Os};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum RemotePolicy {
    /// The host asks the user each time.
    #[default]
    Ask,
    AlwaysAllow,
    Deny,
}

/// How keyboard shortcuts carry over to the other computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Shortcuts {
    /// Translate to the other system's (Ctrl+C becomes Cmd+C on a Mac, …).
    #[default]
    Natural,
    /// Send keys exactly as pressed.
    AsIs,
}

/// How the peer's screen is shown when viewing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ViewSize {
    /// Scaled to the window.
    #[default]
    Fit,
    /// Pixel for pixel, scrolling when bigger than the window.
    Actual,
}

/// The offset to add to the peer's pointer coordinates to place its screens
/// among this computer's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Layout {
    pub dx: i32,
    pub dy: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Permissions {
    /// May this peer view and control *this* machine?
    pub remote_control: RemotePolicy,
    pub clipboard: bool,
    pub notifications: bool,
    pub files: bool,
    pub system_actions: bool,
    pub kvm: bool,
    /// May this peer play, pause and skip media and change the volume here?
    pub media: bool,
    /// Shortcuts when this computer's keyboard controls the peer.
    pub shortcuts: Shortcuts,
    /// When the peer controls this computer: reverse its scroll direction.
    pub invert_scroll: bool,
    /// When the peer's mouse moves the pointer here (shared keyboard and
    /// mouse): speed in percent.
    pub pointer_speed: u32,
    /// Older setting: which edge of this machine's screens the peer sits
    /// beyond. Used until screens are arranged (`layout`).
    pub kvm_edge: Option<Edge>,
    /// Where the peer's screens sit in this computer's pointer coordinates.
    pub layout: Option<Layout>,
    /// When viewing *this peer's* screen: the most video bitrate to ask for,
    /// in kbit/s. 0 means automatic, from the last speed test.
    pub view_quality_kbps: u32,
    /// When viewing *this peer's* screen: fit it to the window or show it
    /// pixel for pixel.
    pub view_size: ViewSize,
    /// When viewing *this peer's* screen: cover its own screens meanwhile
    /// (privacy mode; Windows hosts only).
    pub view_privacy: bool,
    /// When viewing *this peer's* screen: save it to an MP4 in the
    /// downloads folder's Recordings.
    pub view_record: bool,
}

impl Default for Permissions {
    fn default() -> Self {
        Self {
            remote_control: RemotePolicy::Ask,
            clipboard: true,
            notifications: true,
            files: true,
            system_actions: false,
            kvm: false,
            media: true,
            shortcuts: Shortcuts::Natural,
            invert_scroll: false,
            pointer_speed: 100,
            kvm_edge: None,
            layout: None,
            view_quality_kbps: 0,
            view_size: ViewSize::Fit,
            view_privacy: false,
            view_record: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairedPeer {
    pub id: String,
    pub name: String,
    pub os: Os,
    #[serde(with = "hex_fp")]
    pub fingerprint: [u8; 32],
    #[serde(default)]
    pub macs: Vec<[u8; 6]>,
    #[serde(default)]
    pub last_addr: Option<std::net::SocketAddr>,
    #[serde(default)]
    pub permissions: Permissions,
    /// Last measured connection speed to this device.
    #[serde(default)]
    pub link: Option<LinkStats>,
}

/// Result of a connection speed test, from this device's point of view.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LinkStats {
    /// From the other device to this one.
    pub down_mbps: f64,
    /// From this device to the other one.
    pub up_mbps: f64,
    pub rtt_ms: u32,
    /// Unix time in seconds.
    pub tested_at: u64,
}

mod hex_fp {
    use serde::{de::Error, Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(v: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&hex::encode(v))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
        let s = String::deserialize(d)?;
        let v = hex::decode(s).map_err(D::Error::custom)?;
        v.try_into().map_err(|_| D::Error::custom("fingerprint must be 32 bytes"))
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StoreFile {
    peers: Vec<PairedPeer>,
}

/// Paired peers, persisted to `peers.json` on every change.
#[derive(Debug)]
pub struct PeerStore {
    path: Option<PathBuf>,
    peers: Vec<PairedPeer>,
}

impl PeerStore {
    pub fn in_memory() -> Self {
        Self { path: None, peers: Vec::new() }
    }

    pub fn open(path: PathBuf) -> Result<Self> {
        let peers = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice::<StoreFile>(&b)?.peers,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        Ok(Self { path: Some(path), peers })
    }

    fn save(&self) -> Result<()> {
        if let Some(p) = &self.path {
            if let Some(dir) = p.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let tmp = p.with_extension("json.tmp");
            std::fs::write(&tmp, serde_json::to_vec_pretty(&StoreFile { peers: self.peers.clone() })?)?;
            std::fs::rename(tmp, p)?;
        }
        Ok(())
    }

    pub fn all(&self) -> &[PairedPeer] {
        &self.peers
    }

    pub fn get(&self, id: &str) -> Option<&PairedPeer> {
        self.peers.iter().find(|p| p.id == id)
    }

    pub fn by_fingerprint(&self, fp: &[u8; 32]) -> Option<&PairedPeer> {
        self.peers.iter().find(|p| &p.fingerprint == fp)
    }

    /// Insert or replace (by id) and save.
    pub fn upsert(&mut self, peer: PairedPeer) -> Result<()> {
        match self.peers.iter_mut().find(|p| p.id == peer.id) {
            Some(p) => *p = peer,
            None => self.peers.push(peer),
        }
        self.save()
    }

    pub fn update(&mut self, id: &str, f: impl FnOnce(&mut PairedPeer)) -> Result<bool> {
        match self.peers.iter_mut().find(|p| p.id == id) {
            Some(p) => {
                f(p);
                self.save()?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    pub fn remove(&mut self, id: &str) -> Result<bool> {
        let before = self.peers.len();
        self.peers.retain(|p| p.id != id);
        let removed = self.peers.len() != before;
        if removed {
            self.save()?;
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persists_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("peers.json");
        let mut s = PeerStore::open(path.clone()).unwrap();
        let peer = PairedPeer {
            id: "abc".into(),
            name: "Mac".into(),
            os: Os::MacOs,
            fingerprint: [7; 32],
            macs: vec![[1, 2, 3, 4, 5, 6]],
            last_addr: None,
            permissions: Permissions::default(),
            link: None,
        };
        s.upsert(peer.clone()).unwrap();
        s.update("abc", |p| p.permissions.kvm = true).unwrap();
        let s2 = PeerStore::open(path).unwrap();
        assert_eq!(s2.all().len(), 1);
        assert!(s2.get("abc").unwrap().permissions.kvm);
        assert_eq!(s2.by_fingerprint(&[7; 32]).unwrap().name, "Mac");
    }
}
