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
    /// Swap Ctrl and Cmd/Win when sending input to this peer.
    pub swap_ctrl_meta: bool,
    /// Which edge of this machine's screens the peer sits beyond (KVM).
    pub kvm_edge: Option<Edge>,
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
            swap_ctrl_meta: false,
            kvm_edge: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
        };
        s.upsert(peer.clone()).unwrap();
        s.update("abc", |p| p.permissions.kvm = true).unwrap();
        let s2 = PeerStore::open(path).unwrap();
        assert_eq!(s2.all().len(), 1);
        assert!(s2.get("abc").unwrap().permissions.kvm);
        assert_eq!(s2.by_fingerprint(&[7; 32]).unwrap().name, "Mac");
    }
}
