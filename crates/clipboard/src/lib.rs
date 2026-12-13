//! Clipboard sync: detect local changes and apply remote ones without
//! bouncing the same content back and forth.

use anyhow::{bail, Result};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tether_proto::{ClipboardContent, ClipboardItem, FileEntry};

/// Images bigger than this are not synced (raw RGBA; 8K screenshot ≈ 132 MB).
pub const MAX_IMAGE_BYTES: usize = 48 * 1024 * 1024;

pub trait ClipboardBackend: Send {
    fn read(&mut self) -> Result<Option<ClipboardContent>>;
    fn write(&mut self, content: &ClipboardContent) -> Result<()>;
    /// Files and folders copied in Explorer or Finder, if that's what the
    /// clipboard holds.
    fn read_files(&mut self) -> Result<Option<Vec<PathBuf>>> {
        Ok(None)
    }
    /// Put files on the clipboard so Paste in a file manager copies them.
    fn write_files(&mut self, _paths: &[PathBuf]) -> Result<()> {
        bail!("this clipboard can't hold files")
    }
}

/// What the user copied.
#[derive(Debug, Clone, PartialEq)]
pub enum Copied {
    /// Text or an image, ready to send.
    Item(ClipboardItem),
    /// Files and folders on this computer; `hash` names this copy.
    Files { hash: [u8; 32], paths: Vec<PathBuf> },
}

/// Identifies a set of copied files by their names, sizes and change times,
/// without reading them. Names rather than full paths, so the same files
/// read back with a differently spelled path still match.
pub fn files_hash(paths: &[PathBuf]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"files\0");
    for p in paths {
        h.update(p.file_name().unwrap_or_default().to_string_lossy().as_bytes());
        h.update([0]);
        if let Ok(m) = std::fs::metadata(p) {
            h.update(m.len().to_le_bytes());
            if let Ok(t) = m.modified().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).map_err(std::io::Error::other)) {
                h.update(t.as_nanos().to_le_bytes());
            }
        }
    }
    h.finalize().into()
}

/// Copied files and folders, expanded into the files inside them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileList {
    pub entries: Vec<FileEntry>,
    /// Where each entry is on this computer.
    pub sources: Vec<PathBuf>,
    pub total: u64,
}

/// List the files in `roots` (descending into folders, skipping links),
/// failing if there are more than `max_files`.
pub fn list_files(roots: &[PathBuf], max_files: usize) -> Result<FileList> {
    fn walk(path: &Path, rel: String, out: &mut FileList, max: usize) -> Result<()> {
        let m = std::fs::symlink_metadata(path)?;
        if m.is_dir() {
            let mut children: Vec<_> = std::fs::read_dir(path)?.filter_map(|e| e.ok()).collect();
            children.sort_by_key(|e| e.file_name());
            for c in children {
                let name = c.file_name().to_string_lossy().into_owned();
                walk(&c.path(), format!("{rel}/{name}"), out, max)?;
            }
        } else if m.is_file() {
            if out.entries.len() >= max {
                bail!("more than {max} files");
            }
            out.entries.push(FileEntry { path: rel, size: m.len() });
            out.sources.push(path.to_path_buf());
            out.total += m.len();
        }
        Ok(())
    }
    let mut out = FileList::default();
    for root in roots {
        let Some(name) = root.file_name() else { continue };
        walk(root, name.to_string_lossy().into_owned(), &mut out, max_files)?;
    }
    Ok(out)
}

pub fn hash(content: &ClipboardContent) -> [u8; 32] {
    let mut h = Sha256::new();
    match content {
        ClipboardContent::Text(t) => {
            h.update(b"text\0");
            h.update(t.as_bytes());
        }
        ClipboardContent::Image { width, height, rgba } => {
            h.update(b"image\0");
            h.update(width.to_le_bytes());
            h.update(height.to_le_bytes());
            h.update(rgba);
        }
        ClipboardContent::Files(entries) => {
            // Named by the sender's hash instead; see `Copied::Files`.
            h.update(b"filelist\0");
            for e in entries {
                h.update(e.path.as_bytes());
                h.update(e.size.to_le_bytes());
            }
        }
    }
    h.finalize().into()
}

/// Tracks the last content seen, whether it came from the user or a peer.
#[derive(Default)]
pub struct ClipboardSync {
    last: Option<[u8; 32]>,
}

impl ClipboardSync {
    pub fn new() -> Self {
        Self::default()
    }

    /// Call this every few hundred milliseconds. Returns an item to send when
    /// the user copied something new.
    pub fn poll(&mut self, backend: &mut dyn ClipboardBackend) -> Result<Option<Copied>> {
        // Files first: a file manager also offers the names as text.
        if let Some(paths) = backend.read_files().ok().flatten().filter(|p| !p.is_empty()) {
            let h = files_hash(&paths);
            return Ok(self.seen(h).then_some(Copied::Files { hash: h, paths }));
        }
        let Some(content) = backend.read()? else { return Ok(None) };
        if let ClipboardContent::Image { rgba, .. } = &content {
            if rgba.len() > MAX_IMAGE_BYTES {
                return Ok(None);
            }
        }
        let h = hash(&content);
        Ok(self.seen(h).then_some(Copied::Item(ClipboardItem { hash: h, content })))
    }

    /// Record `h` as the clipboard's content; true when it is new and worth
    /// sending. Whatever was on the clipboard at startup is not sent.
    fn seen(&mut self, h: [u8; 32]) -> bool {
        if self.last == Some(h) {
            return false;
        }
        let first = self.last.is_none();
        self.last = Some(h);
        !first
    }

    /// The content last seen or applied.
    pub fn last(&self) -> Option<[u8; 32]> {
        self.last
    }

    /// Put files fetched from a peer on the local clipboard, without sending
    /// them back.
    pub fn apply_files(&mut self, backend: &mut dyn ClipboardBackend, paths: &[PathBuf]) -> Result<()> {
        backend.write_files(paths)?;
        self.last = Some(files_hash(paths));
        Ok(())
    }

    /// Put a peer's item on the local clipboard. Recording its hash first
    /// means the next `poll` won't send it back.
    pub fn apply(&mut self, backend: &mut dyn ClipboardBackend, item: &ClipboardItem) -> Result<bool> {
        if matches!(item.content, ClipboardContent::Files(_)) {
            return Ok(false);
        }
        let h = hash(&item.content);
        if h != item.hash || self.last == Some(h) {
            return Ok(false);
        }
        self.last = Some(h);
        backend.write(&item.content)?;
        Ok(true)
    }
}

/// In-memory clipboard, for tests and headless use. Holds either content
/// or a file list, like a real clipboard.
#[derive(Default)]
pub struct MemoryClipboard(pub Option<ClipboardContent>, pub Option<Vec<PathBuf>>);

impl ClipboardBackend for MemoryClipboard {
    fn read(&mut self) -> Result<Option<ClipboardContent>> {
        Ok(self.0.clone())
    }
    fn write(&mut self, content: &ClipboardContent) -> Result<()> {
        self.0 = Some(content.clone());
        self.1 = None;
        Ok(())
    }
    fn read_files(&mut self) -> Result<Option<Vec<PathBuf>>> {
        Ok(self.1.clone())
    }
    fn write_files(&mut self, paths: &[PathBuf]) -> Result<()> {
        self.1 = Some(paths.to_vec());
        self.0 = None;
        Ok(())
    }
}

#[cfg(feature = "native")]
pub use native::SystemClipboard;

#[cfg(feature = "native")]
mod native {
    use super::*;

    /// The OS clipboard (Windows, macOS, X11/Wayland) via `arboard`.
    pub struct SystemClipboard(arboard::Clipboard);

    impl SystemClipboard {
        pub fn new() -> Result<Self> {
            Ok(Self(arboard::Clipboard::new()?))
        }
    }

    impl ClipboardBackend for SystemClipboard {
        fn read(&mut self) -> Result<Option<ClipboardContent>> {
            // Prefer text: copying text from most apps also offers an image.
            match self.0.get_text() {
                Ok(t) if !t.is_empty() => return Ok(Some(ClipboardContent::Text(t))),
                _ => {}
            }
            match self.0.get_image() {
                Ok(img) => Ok(Some(ClipboardContent::Image {
                    width: img.width as u32,
                    height: img.height as u32,
                    rgba: img.bytes.into_owned(),
                })),
                Err(_) => Ok(None),
            }
        }

        fn read_files(&mut self) -> Result<Option<Vec<PathBuf>>> {
            Ok(self.0.get().file_list().ok().filter(|f| !f.is_empty()))
        }

        fn write_files(&mut self, paths: &[PathBuf]) -> Result<()> {
            self.0.set().file_list(paths)?;
            Ok(())
        }

        fn write(&mut self, content: &ClipboardContent) -> Result<()> {
            match content {
                ClipboardContent::Text(t) => self.0.set_text(t.clone())?,
                ClipboardContent::Image { width, height, rgba } => self.0.set_image(arboard::ImageData {
                    width: *width as usize,
                    height: *height as usize,
                    bytes: std::borrow::Cow::Borrowed(rgba),
                })?,
                ClipboardContent::Files(_) => bail!("a file list is fetched, not written"),
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> ClipboardContent {
        ClipboardContent::Text(s.into())
    }

    fn item_of(c: Option<Copied>) -> ClipboardItem {
        match c {
            Some(Copied::Item(i)) => i,
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn sends_changes_but_not_startup_content() {
        let mut cb = MemoryClipboard(Some(text("old")), None);
        let mut sync = ClipboardSync::new();
        assert!(sync.poll(&mut cb).unwrap().is_none());
        assert!(sync.poll(&mut cb).unwrap().is_none());
        cb.0 = Some(text("new"));
        let item = item_of(sync.poll(&mut cb).unwrap());
        assert_eq!(item.content, text("new"));
        assert!(sync.poll(&mut cb).unwrap().is_none());
    }

    #[test]
    fn applied_items_do_not_echo() {
        let mut a_cb = MemoryClipboard(Some(text("start")), None);
        let mut b_cb = MemoryClipboard(Some(text("start-b")), None);
        let (mut a, mut b) = (ClipboardSync::new(), ClipboardSync::new());
        a.poll(&mut a_cb).unwrap();
        b.poll(&mut b_cb).unwrap();

        a_cb.0 = Some(text("hello"));
        let item = item_of(a.poll(&mut a_cb).unwrap());
        assert!(b.apply(&mut b_cb, &item).unwrap());
        assert_eq!(b_cb.0, Some(text("hello")));
        // B must not send it back.
        assert!(b.poll(&mut b_cb).unwrap().is_none());
        // Re-applying the same item is a no-op.
        assert!(!b.apply(&mut b_cb, &item).unwrap());
    }

    #[test]
    fn rejects_item_with_wrong_hash() {
        let mut cb = MemoryClipboard::default();
        let mut s = ClipboardSync::new();
        let item = ClipboardItem { hash: [0; 32], content: text("x") };
        assert!(!s.apply(&mut cb, &item).unwrap());
        assert!(cb.0.is_none());
    }

    #[test]
    fn copied_files_are_offered_and_fetched_ones_do_not_echo() {
        let dir = std::env::temp_dir().join(format!("tether-cb-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("photos/2024")).unwrap();
        std::fs::write(dir.join("notes.txt"), b"hello").unwrap();
        std::fs::write(dir.join("photos/a.jpg"), vec![1u8; 300]).unwrap();
        std::fs::write(dir.join("photos/2024/b.jpg"), vec![2u8; 200]).unwrap();

        let mut cb = MemoryClipboard(Some(text("start")), None);
        let mut sync = ClipboardSync::new();
        sync.poll(&mut cb).unwrap();
        // A file manager copy also offers the names as text: files win.
        cb.0 = Some(text("notes.txt photos"));
        cb.1 = Some(vec![dir.join("notes.txt"), dir.join("photos")]);
        let Some(Copied::Files { paths, .. }) = sync.poll(&mut cb).unwrap() else { panic!() };
        assert!(sync.poll(&mut cb).unwrap().is_none());

        let list = list_files(&paths, 100).unwrap();
        let names: Vec<_> = list.entries.iter().map(|e| (e.path.as_str(), e.size)).collect();
        assert_eq!(names, [("notes.txt", 5), ("photos/2024/b.jpg", 200), ("photos/a.jpg", 300)]);
        assert_eq!(list.total, 505);
        assert_eq!(list.sources[2], dir.join("photos/a.jpg"));
        assert!(list_files(&paths, 2).is_err());

        // Files put on the clipboard from a peer aren't offered back.
        let mut other = ClipboardSync::new();
        let mut cb2 = MemoryClipboard(Some(text("x")), None);
        other.poll(&mut cb2).unwrap();
        other.apply_files(&mut cb2, &[dir.join("photos")]).unwrap();
        assert!(other.poll(&mut cb2).unwrap().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
