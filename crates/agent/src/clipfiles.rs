//! Copy & paste of files between computers.
//!
//! When files are copied, the computer offers their list to its peers as a
//! clipboard item. A peer fetches each file into a cache folder over the
//! verified file transfer, then puts the cached copies on its own clipboard
//! so Paste in Explorer or Finder copies them.

use crate::backends::ClipIn;
use crate::session::PeerSession;
use crate::{AgentEvent, Inner};
use anyhow::{anyhow, Result};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tether_net::transport::open_bi;
use tether_proto::{read_frame, write_frame, ClipboardFetch, FileEntry, StreamKind};

/// More files than this in one copy are not offered.
pub const MAX_FILES: usize = 2000;
/// Copied file lists kept for peers to fetch from, and fetched copies kept.
const KEEP: usize = 3;

/// File lists this computer copied, newest last, for peers to fetch.
#[derive(Default)]
pub struct Offered(Mutex<VecDeque<OfferedFiles>>);

struct OfferedFiles {
    hash: [u8; 32],
    sources: Vec<PathBuf>,
    /// Dragged to this peer only; `None` for copies, which any peer allowed
    /// to sync the clipboard may fetch.
    to: Option<String>,
}

impl Offered {
    pub fn add(&self, hash: [u8; 32], sources: Vec<PathBuf>, to: Option<String>) {
        let mut q = self.0.lock().unwrap();
        q.retain(|o| o.hash != hash);
        q.push_back(OfferedFiles { hash, sources, to });
        while q.len() > KEEP {
            q.pop_front();
        }
    }

    fn get(&self, hash: &[u8; 32], index: u32, peer: &str, clipboard_allowed: bool) -> Option<PathBuf> {
        let q = self.0.lock().unwrap();
        let o = q.iter().find(|o| o.hash == *hash)?;
        let allowed = match &o.to {
            Some(p) => p == peer,
            None => clipboard_allowed,
        };
        o.sources.get(index as usize).filter(|_| allowed).cloned()
    }
}

/// A peer asked for one of the files this computer copied.
pub async fn serve(inner: &Arc<Inner>, s: &Arc<PeerSession>, mut send: quinn::SendStream, mut recv: quinn::RecvStream) {
    let req = match read_frame::<_, ClipboardFetch>(&mut recv).await {
        Ok(Some(r)) => r,
        _ => return,
    };
    let path = inner.features.offered.get(&req.hash, req.index, &s.peer_id, inner.permissions(&s.peer_id).clipboard);
    let Some(path) = path else {
        let _ = send.reset(1u32.into());
        return;
    };
    if let Err(e) = tether_files::send_file(&mut recv, &mut send, &path, 0, |_, _| {}).await {
        tracing::debug!("clipboard file {}: {e:#}", path.display());
    }
    let _ = send.finish();
}

fn cache_root(inner: &Inner) -> PathBuf {
    inner.settings_path.parent().map(|p| p.join("clipboard-cache")).unwrap_or_default()
}

/// Is `p` a copy fetched from a peer?
pub fn is_cached(inner: &Inner, p: &Path) -> bool {
    p.starts_with(cache_root(inner))
}

fn hex(h: &[u8; 32]) -> String {
    h[..6].iter().map(|b| format!("{b:02x}")).collect()
}

/// Keep the newest `keep` folders in `root`.
fn prune(root: &Path, keep: usize) {
    let Ok(rd) = std::fs::read_dir(root) else { return };
    let mut dirs: Vec<_> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.0));
    for (_, p) in dirs.into_iter().skip(keep) {
        let _ = std::fs::remove_dir_all(p);
    }
}

/// The folders under `dir` an entry's path asks for, made safe: no `..`,
/// no absolute paths, no characters Windows or macOS refuse.
fn safe_parent(dir: &Path, rel: &str) -> PathBuf {
    let parts: Vec<&str> = rel.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    let mut out = dir.to_path_buf();
    for p in &parts[..parts.len().saturating_sub(1)] {
        out.push(tether_files::sanitize_name(p));
    }
    out
}

/// The copied items themselves (top-level files and folders), as fetched.
fn top_level(dir: &Path, entries: &[FileEntry], fetched: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for (e, got) in entries.iter().zip(fetched) {
        let p = if e.path.contains(['/', '\\']) {
            let first = e.path.split(['/', '\\']).find(|p| !p.is_empty()).unwrap_or("");
            dir.join(tether_files::sanitize_name(first))
        } else {
            got.clone()
        };
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// A peer copied files: fetch them, then put them on this clipboard.
pub fn on_offer(inner: &Arc<Inner>, s: &Arc<PeerSession>, hash: [u8; 32], entries: Vec<FileEntry>) {
    let perms = inner.permissions(&s.peer_id);
    if !perms.clipboard || !perms.files || entries.is_empty() {
        return;
    }
    let max = inner.settings.lock().unwrap().clipboard_files_max_mb as u64 * 1024 * 1024;
    if max == 0 {
        return; // turned off in Settings
    }
    let total: u64 = entries.iter().map(|e| e.size).sum();
    if total > max {
        inner.emit(AgentEvent::Error {
            message: format!(
                "Files copied on {} are too big to paste here ({} MB, the limit is {} MB). Use Send files, or raise the limit in Settings.",
                s.name(),
                total / (1024 * 1024),
                max / (1024 * 1024)
            ),
        });
        return;
    }
    inner.features.clipboard(ClipIn::Expect(hash));
    let inner = inner.clone();
    let s = s.clone();
    tokio::spawn(async move {
        let transfer_id = crate::js_id();
        let name = match entries.len() {
            1 => format!("Clipboard: {}", entries[0].path.rsplit('/').next().unwrap_or("file")),
            n => format!("Clipboard: {n} files"),
        };
        let root = cache_root(&inner);
        let dir = root.join(hex(&hash));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let _ = tokio::fs::create_dir_all(&dir).await;
        prune(&root, KEEP);
        let result = fetch(&inner, &s, hash, &entries, &dir, transfer_id, &name, total).await;
        let (path, error) = match result {
            Ok(fetched) => {
                inner.features.clipboard(ClipIn::Files { hash, paths: top_level(&dir, &entries, &fetched) });
                (Some(dir.display().to_string()), None)
            }
            Err(e) => (None, Some(format!("{e:#}"))),
        };
        inner.emit(AgentEvent::FileFinished { transfer_id, peer_id: s.peer_id.clone(), name, incoming: true, path, error });
    });
}

/// Files were dragged across the edge onto this computer: fetch them into
/// the download folder and show them there.
pub fn on_drag(inner: &Arc<Inner>, s: &Arc<PeerSession>, hash: [u8; 32], entries: Vec<FileEntry>) {
    if !inner.permissions(&s.peer_id).files || entries.is_empty() {
        let _ = s.send(tether_proto::Control::Error("files from this device are turned off on the other computer".into()));
        return;
    }
    let inner = inner.clone();
    let s = s.clone();
    tokio::spawn(async move {
        let transfer_id = crate::js_id();
        let total: u64 = entries.iter().map(|e| e.size).sum();
        let name = match entries.len() {
            1 => entries[0].path.rsplit('/').next().unwrap_or("file").to_string(),
            n => format!("{n} files"),
        };
        let dir = inner.settings.lock().unwrap().download_dir.clone();
        let result = async {
            tokio::fs::create_dir_all(&dir).await?;
            fetch(&inner, &s, hash, &entries, &dir, transfer_id, &name, total).await
        }
        .await;
        let (path, error) = match result {
            Ok(fetched) => {
                let top = top_level(&dir, &entries, &fetched);
                if let Some(first) = top.first() {
                    inner.emit(AgentEvent::Reveal { path: first.display().to_string() });
                }
                (top.first().map(|p| p.display().to_string()), None)
            }
            Err(e) => (None, Some(format!("{e:#}"))),
        };
        inner.emit(AgentEvent::FileFinished { transfer_id, peer_id: s.peer_id.clone(), name, incoming: true, path, error });
    });
}

/// Send files dropped on the screen edge to `peer`.
pub fn send_drag(inner: &Arc<Inner>, peer: &str, paths: Vec<PathBuf>) {
    let Some(s) = inner.session(peer) else { return };
    let inner = inner.clone();
    std::thread::spawn(move || match tether_clipboard::list_files(&paths, MAX_FILES) {
        Ok(list) if !list.entries.is_empty() => {
            let hash = tether_clipboard::files_hash(&paths);
            inner.features.offered.add(hash, list.sources, Some(s.peer_id.clone()));
            let _ = s.send(tether_proto::Control::DragFiles { hash, entries: list.entries });
        }
        Ok(_) => {}
        Err(e) => inner.emit(AgentEvent::Error { message: format!("Can't drag those across: {e:#}") }),
    });
}

#[allow(clippy::too_many_arguments)]
async fn fetch(
    inner: &Arc<Inner>,
    s: &Arc<PeerSession>,
    hash: [u8; 32],
    entries: &[FileEntry],
    dir: &Path,
    transfer_id: u64,
    name: &str,
    total: u64,
) -> Result<Vec<PathBuf>> {
    let mut fetched = Vec::with_capacity(entries.len());
    let mut before = 0u64;
    let mut last = Instant::now();
    for (i, e) in entries.iter().enumerate() {
        let (mut send, mut recv) = open_bi(&s.conn, StreamKind::ClipboardFetch).await?;
        write_frame(&mut send, &ClipboardFetch { hash, index: i as u32 }).await?;
        let parent = safe_parent(dir, &e.path);
        let got = tether_files::receive_file(
            &mut recv,
            &mut send,
            &parent,
            |_| Ok(()),
            |_, done| {
                if last.elapsed().as_millis() >= 200 {
                    last = Instant::now();
                    inner.emit(AgentEvent::FileProgress {
                        transfer_id,
                        peer_id: s.peer_id.clone(),
                        name: name.to_string(),
                        incoming: true,
                        done: before + done,
                        total,
                    });
                }
            },
        )
        .await
        .map_err(|err| anyhow!("{}: {err:#}", e.path))?;
        let _ = send.finish();
        before += e.size;
        fetched.push(got);
    }
    Ok(fetched)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_paths_stay_inside_the_cache() {
        let d = Path::new("/cache/abc");
        assert_eq!(safe_parent(d, "photos/2024/a.jpg"), d.join("photos").join("2024"));
        assert_eq!(safe_parent(d, "a.jpg"), d.to_path_buf());
        assert_eq!(safe_parent(d, "../../etc/passwd"), d.join("file").join("file").join("etc"));
        assert_eq!(safe_parent(d, "/abs/x"), d.join("abs"));
        assert_eq!(safe_parent(d, "C:\\Windows\\x"), d.join("C_").join("Windows"));
    }

    #[test]
    fn top_level_items_are_what_was_copied() {
        let d = Path::new("/c");
        let entries = vec![
            FileEntry { path: "notes.txt".into(), size: 1 },
            FileEntry { path: "photos/a.jpg".into(), size: 1 },
            FileEntry { path: "photos/b/c.jpg".into(), size: 1 },
        ];
        let fetched = vec![d.join("notes (1).txt"), d.join("photos/a.jpg"), d.join("photos/b/c.jpg")];
        assert_eq!(top_level(d, &entries, &fetched), vec![d.join("notes (1).txt"), d.join("photos")]);
    }

    #[test]
    fn dragged_files_are_only_for_the_computer_they_were_dragged_to() {
        let o = Offered::default();
        o.add([1; 32], vec![PathBuf::from("/a")], Some("mac".into()));
        o.add([2; 32], vec![PathBuf::from("/b")], None);
        assert_eq!(o.get(&[1; 32], 0, "mac", false), Some(PathBuf::from("/a")));
        assert_eq!(o.get(&[1; 32], 0, "laptop", true), None);
        assert_eq!(o.get(&[2; 32], 0, "laptop", true), Some(PathBuf::from("/b")));
        assert_eq!(o.get(&[2; 32], 0, "laptop", false), None);
        assert_eq!(o.get(&[2; 32], 5, "laptop", true), None);
        for i in 3..7 {
            o.add([i; 32], vec![], None);
        }
        assert_eq!(o.get(&[2; 32], 0, "laptop", true), None, "only the last few are kept");
    }
}
