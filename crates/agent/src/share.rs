//! Links, text and media keys sent from a device card (as KDE Connect does).

use crate::backends::InjectMsg;
use crate::session::PeerSession;
use crate::{AgentEvent, Inner};
use anyhow::{bail, Result};
use std::sync::Arc;
use tether_proto::{ClipboardContent, ClipboardItem, InputEvent, Key, ShareItem, StreamKind};

/// Keys a peer may press here with the media permission.
pub fn is_media_key(k: Key) -> bool {
    matches!(
        k,
        Key::MediaPlayPause | Key::MediaTrackNext | Key::MediaTrackPrevious | Key::MediaStop | Key::AudioVolumeMute | Key::AudioVolumeDown | Key::AudioVolumeUp
    )
}

/// Only web addresses are opened, never files or other schemes.
pub fn is_web_link(s: &str) -> bool {
    let l = s.trim().to_ascii_lowercase();
    (l.starts_with("http://") || l.starts_with("https://")) && !s.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Send `item` to a peer.
pub async fn send(inner: &Arc<Inner>, peer_id: &str, item: ShareItem) -> Result<()> {
    match &item {
        ShareItem::Link(u) if !is_web_link(u) => bail!("only http and https links can be sent"),
        ShareItem::MediaKey(k) if !is_media_key(*k) => bail!("not a media key"),
        _ => {}
    }
    let s = inner.session(peer_id).ok_or_else(|| anyhow::anyhow!("device is offline"))?;
    let mut w = tether_net::transport::open_uni(&s.conn, StreamKind::Share).await?;
    tether_proto::write_frame(&mut w, &item).await?;
    w.finish()?;
    Ok(())
}

/// Act on an item a peer sent, within its permissions.
pub fn receive(inner: &Arc<Inner>, s: &Arc<PeerSession>, item: ShareItem) {
    let perms = inner.permissions(&s.peer_id);
    match item {
        ShareItem::Link(url) if perms.clipboard && is_web_link(&url) => {
            tether_system::open_url(url.trim());
            inner.emit(AgentEvent::Shared { name: s.name(), what: "link".into(), text: url });
        }
        ShareItem::Text(text) if perms.clipboard => {
            let content = ClipboardContent::Text(text.clone());
            let hash = tether_clipboard::hash(&content);
            inner.features.apply_clipboard(ClipboardItem { hash, content });
            let preview: String = text.chars().take(80).collect();
            inner.emit(AgentEvent::Shared { name: s.name(), what: "text".into(), text: preview });
        }
        ShareItem::MediaKey(key) if perms.media && is_media_key(key) => {
            for down in [true, false] {
                inner.features.inject(InjectMsg { ev: InputEvent::Key { key, down }, target: None, after: None });
            }
        }
        // Only the peer viewing this computer, which it already allowed.
        ShareItem::Privacy(on) => crate::remote::on_privacy(s, on),
        other => tracing::info!(peer = %s.name(), "ignored {other:?}: not allowed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_links_and_media_keys() {
        assert!(is_web_link("https://example.com/a?b=c"));
        assert!(is_web_link("HTTP://x.y"));
        assert!(!is_web_link("file:///etc/passwd"));
        assert!(!is_web_link("javascript:alert(1)"));
        assert!(!is_web_link("https://x.y/a b"));
        assert!(is_media_key(Key::MediaPlayPause));
        assert!(!is_media_key(Key::KeyA));
    }
}
