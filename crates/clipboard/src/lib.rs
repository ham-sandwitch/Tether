//! Clipboard sync: detect local changes and apply remote ones without
//! bouncing the same content back and forth.

use anyhow::Result;
use sha2::{Digest, Sha256};
use tether_proto::{ClipboardContent, ClipboardItem};

/// Images bigger than this are not synced (raw RGBA; 8K screenshot ≈ 132 MB).
pub const MAX_IMAGE_BYTES: usize = 48 * 1024 * 1024;

pub trait ClipboardBackend: Send {
    fn read(&mut self) -> Result<Option<ClipboardContent>>;
    fn write(&mut self, content: &ClipboardContent) -> Result<()>;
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
    pub fn poll(&mut self, backend: &mut dyn ClipboardBackend) -> Result<Option<ClipboardItem>> {
        let Some(content) = backend.read()? else { return Ok(None) };
        if let ClipboardContent::Image { rgba, .. } = &content {
            if rgba.len() > MAX_IMAGE_BYTES {
                return Ok(None);
            }
        }
        let h = hash(&content);
        if self.last == Some(h) {
            return Ok(None);
        }
        let first = self.last.is_none();
        self.last = Some(h);
        // Don't push whatever happened to be on the clipboard at startup.
        if first {
            return Ok(None);
        }
        Ok(Some(ClipboardItem { hash: h, content }))
    }

    /// Put a peer's item on the local clipboard. Recording its hash first
    /// means the next `poll` won't send it back.
    pub fn apply(&mut self, backend: &mut dyn ClipboardBackend, item: &ClipboardItem) -> Result<bool> {
        let h = hash(&item.content);
        if h != item.hash || self.last == Some(h) {
            return Ok(false);
        }
        self.last = Some(h);
        backend.write(&item.content)?;
        Ok(true)
    }
}

/// In-memory clipboard, for tests and headless use.
#[derive(Default)]
pub struct MemoryClipboard(pub Option<ClipboardContent>);

impl ClipboardBackend for MemoryClipboard {
    fn read(&mut self) -> Result<Option<ClipboardContent>> {
        Ok(self.0.clone())
    }
    fn write(&mut self, content: &ClipboardContent) -> Result<()> {
        self.0 = Some(content.clone());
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

        fn write(&mut self, content: &ClipboardContent) -> Result<()> {
            match content {
                ClipboardContent::Text(t) => self.0.set_text(t.clone())?,
                ClipboardContent::Image { width, height, rgba } => self.0.set_image(arboard::ImageData {
                    width: *width as usize,
                    height: *height as usize,
                    bytes: std::borrow::Cow::Borrowed(rgba),
                })?,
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

    #[test]
    fn sends_changes_but_not_startup_content() {
        let mut cb = MemoryClipboard(Some(text("old")));
        let mut sync = ClipboardSync::new();
        assert!(sync.poll(&mut cb).unwrap().is_none());
        assert!(sync.poll(&mut cb).unwrap().is_none());
        cb.0 = Some(text("new"));
        let item = sync.poll(&mut cb).unwrap().unwrap();
        assert_eq!(item.content, text("new"));
        assert!(sync.poll(&mut cb).unwrap().is_none());
    }

    #[test]
    fn applied_items_do_not_echo() {
        let mut a_cb = MemoryClipboard(Some(text("start")));
        let mut b_cb = MemoryClipboard(Some(text("start-b")));
        let (mut a, mut b) = (ClipboardSync::new(), ClipboardSync::new());
        a.poll(&mut a_cb).unwrap();
        b.poll(&mut b_cb).unwrap();

        a_cb.0 = Some(text("hello"));
        let item = a.poll(&mut a_cb).unwrap().unwrap();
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
}
