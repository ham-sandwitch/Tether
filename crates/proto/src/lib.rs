//! Wire protocol shared by every Tether feature.
//!
//! Every QUIC stream starts with a single [`StreamKind`] byte, then carries
//! length-prefixed [postcard](https://docs.rs/postcard) frames. Video uses
//! QUIC datagrams instead (see [`VideoChunk`]).

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub mod input;
pub use input::{InputEvent, Key, MouseButton, ShortcutMap, ShortcutMapper};

/// Bumped on any incompatible change to the messages below.
pub const PROTOCOL_VERSION: u16 = 4;
/// mDNS service type advertised by every device.
pub const SERVICE_TYPE: &str = "_tether._udp.local.";
/// ALPN used on the QUIC connection.
pub const ALPN: &[u8] = b"tether/1";
/// Largest single frame we will accept (clipboard images can be large).
pub const MAX_FRAME: usize = 64 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("decode: {0}")]
    Decode(#[from] postcard::Error),
    #[error("frame of {0} bytes exceeds limit")]
    TooLarge(usize),
    #[error("unknown stream kind {0}")]
    UnknownStream(u8),
}

/// First byte of every stream, telling the receiver what it carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum StreamKind {
    /// Long-lived bidirectional stream opened by the dialer: [`Control`] both ways.
    Control = 1,
    /// Pairing handshake (bidirectional): [`Pair`] both ways.
    Pair = 2,
    /// One clipboard item (unidirectional): a single [`ClipboardItem`].
    Clipboard = 3,
    /// One file transfer (bidirectional): [`FileMsg`] both ways, raw bytes after `Accept`.
    File = 4,
    /// Input events for a remote-desktop or KVM session (unidirectional): [`InputEvent`] stream.
    Input = 5,
    /// Connection speed test (bidirectional): a [`SpeedTest`] header, then
    /// filler bytes one way, then a [`SpeedTestResult`] back when the
    /// responder was the receiver.
    SpeedTest = 6,
    /// Fetch one file of a copied file list (bidirectional): a [`ClipboardFetch`]
    /// from the opener, then a file transfer as for [`StreamKind::File`].
    ClipboardFetch = 7,
}

/// Which copied file to send: entry `index` of the list with `hash`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardFetch {
    pub hash: [u8; 32],
    pub index: u32,
}

/// Which way the filler bytes of a speed test flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpeedDirection {
    /// The side that opened the stream sends; the other measures.
    ToResponder,
    /// The other side sends for `millis`; the opener measures.
    FromResponder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeedTest {
    pub direction: SpeedDirection,
    pub millis: u32,
}

/// What the receiving side measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeedTestResult {
    pub bytes: u64,
    pub micros: u64,
}

impl TryFrom<u8> for StreamKind {
    type Error = ProtoError;
    fn try_from(v: u8) -> Result<Self, ProtoError> {
        Ok(match v {
            1 => Self::Control,
            2 => Self::Pair,
            3 => Self::Clipboard,
            4 => Self::File,
            5 => Self::Input,
            6 => Self::SpeedTest,
            7 => Self::ClipboardFetch,
            o => return Err(ProtoError::UnknownStream(o)),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Os {
    Windows,
    MacOs,
    Linux,
    Other,
}

impl Os {
    pub fn current() -> Self {
        if cfg!(target_os = "windows") {
            Os::Windows
        } else if cfg!(target_os = "macos") {
            Os::MacOs
        } else if cfg!(target_os = "linux") {
            Os::Linux
        } else {
            Os::Other
        }
    }
}

/// What a device says about itself after connecting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub os: Os,
    /// MAC addresses usable for Wake-on-LAN.
    pub macs: Vec<[u8; 6]>,
    pub displays: Vec<DisplayInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub id: u32,
    pub name: String,
    /// Size in real pixels (not macOS points).
    pub width: u32,
    pub height: u32,
    pub primary: bool,
    /// Where the display sits in the pointer's coordinates (macOS points,
    /// Windows pixels), used to arrange screens for keyboard & mouse sharing.
    pub frame: Frame,
}

/// A rectangle in a computer's pointer coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Frame {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SystemAction {
    Lock,
    Sleep,
    Restart,
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

/// A notification captured on one device, to be shown on the other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notification {
    /// Stable id on the source device, used for dismissal sync.
    pub id: String,
    pub app: String,
    pub title: String,
    pub body: String,
    /// PNG bytes of the app icon, when available.
    pub icon_png: Option<Vec<u8>>,
    pub timestamp_ms: u64,
}

/// Messages on the control stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Control {
    Hello { version: u16, device: DeviceInfo },
    Ping(u64),
    Pong(u64),

    // System actions
    System(SystemAction),
    SystemResult { action: SystemAction, ok: bool, error: Option<String> },

    // Notifications
    Notify(Notification),
    NotifyDismissed { id: String },

    // Remote desktop: the viewer asks, the host answers.
    /// `max_bitrate_kbps` is the most the viewer wants to receive; 0 lets the
    /// host choose.
    RemoteRequest { display: Option<u32>, max_width: u32, max_height: u32, max_bitrate_kbps: u32 },
    RemoteAccepted { session: u32, width: u32, height: u32 },
    RemoteDenied { reason: String },
    RemoteEnd { session: u32 },
    KeyframeRequest { session: u32 },
    /// The viewer's window changed size: stream at no more than this.
    RemoteResize { session: u32, max_width: u32, max_height: u32 },
    /// From the host: why input from the viewer can't work right now (e.g.
    /// macOS Accessibility isn't allowed), or `None` once it can.
    RemoteStatus { session: u32, note: Option<String> },
    /// Viewer feedback used for adaptive bitrate.
    RemoteStats { session: u32, lost_frames: u32, rtt_ms: u32 },
    /// From the host: its screens and which one is being shared. Sent when a
    /// session starts and after every switch.
    RemoteDisplays { session: u32, displays: Vec<DisplayInfo>, current: u32 },
    /// From the viewer: share this screen instead.
    RemoteSwitch { session: u32, display: u32 },

    // Shared keyboard/mouse (KVM)
    /// The pointer crossed onto the receiver at (`x`, `y`). Positions are in
    /// the receiver's pointer coordinates; `home` is where the sender's
    /// screens sit in them, so the receiver knows where to hand back.
    KvmEnter { x: f64, y: f64, home: Vec<Frame> },
    /// Control goes back: the pointer left the receiver at (`x`, `y`) in the
    /// receiver's coordinates, or the sender pressed the return hotkey.
    KvmLeave { x: f64, y: f64 },
    /// The user arranged screens: the receiver's screens sit at (`dx`, `dy`)
    /// in the sender's coordinates. The receiver stores the mirror image.
    Layout { dx: i32, dy: i32 },
    /// Files dragged across the screen edge onto the receiver. It fetches
    /// them like copied files ([`StreamKind::ClipboardFetch`] with `hash`).
    DragFiles { hash: [u8; 32], entries: Vec<FileEntry> },

    /// Error the peer should show to the user.
    Error(String),
}

/// Pairing handshake messages (see `tether-net::pairing`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Pair {
    Spake(Vec<u8>),
    Confirm(Vec<u8>),
    Info(DeviceInfo),
    Rejected(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardContent {
    Text(String),
    /// RGBA8 pixels.
    Image { width: u32, height: u32, rgba: Vec<u8> },
    /// Files copied on the sending computer. The receiver fetches each one
    /// with [`StreamKind::ClipboardFetch`]; the item's hash names the list.
    Files(Vec<FileEntry>),
}

/// One copied file. `path` is relative to the copied items, `/`-separated,
/// starting with the copied file or folder's name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardItem {
    /// Hash of the content, used for loop prevention.
    pub hash: [u8; 32],
    pub content: ClipboardContent,
}

/// File transfer: sender sends `Offer`, receiver answers `Accept`/`Decline`,
/// sender streams raw bytes from `offset` and finishes the stream, receiver
/// answers `Done`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileMsg {
    Offer { transfer_id: u64, name: String, size: u64, sha256: [u8; 32] },
    Accept { offset: u64 },
    Decline { reason: String },
    Done { ok: bool, error: Option<String> },
}

/// One piece of an encoded video frame, sent as a QUIC datagram.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoChunk {
    pub session: u32,
    pub frame: u32,
    pub index: u16,
    pub count: u16,
    pub keyframe: bool,
    #[serde(with = "serde_bytes_compat")]
    pub data: Vec<u8>,
}

mod serde_bytes_compat {
    // postcard encodes Vec<u8> as length + bytes already; this module exists so
    // the representation is explicit and stays stable.
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    pub fn serialize<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        Vec::<u8>::deserialize(d)
    }
}

pub fn encode<T: Serialize>(msg: &T) -> Result<Vec<u8>, ProtoError> {
    Ok(postcard::to_stdvec(msg)?)
}

pub fn decode<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, ProtoError> {
    Ok(postcard::from_bytes(bytes)?)
}

/// Write one length-prefixed frame.
pub async fn write_frame<W, T>(w: &mut W, msg: &T) -> Result<(), ProtoError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let bytes = encode(msg)?;
    if bytes.len() > MAX_FRAME {
        return Err(ProtoError::TooLarge(bytes.len()));
    }
    w.write_u32(bytes.len() as u32).await?;
    w.write_all(&bytes).await?;
    Ok(())
}

/// Read one length-prefixed frame. Returns `Ok(None)` on a clean end of stream.
pub async fn read_frame<R, T>(r: &mut R) -> Result<Option<T>, ProtoError>
where
    R: AsyncRead + Unpin,
    T: for<'de> Deserialize<'de>,
{
    let len = match r.read_u32().await {
        Ok(n) => n as usize,
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if len > MAX_FRAME {
        return Err(ProtoError::TooLarge(len));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await?;
    Ok(Some(decode(&buf)?))
}

/// Largest video payload per datagram; leaves room for headers under a 1200-byte MTU.
pub const VIDEO_CHUNK_PAYLOAD: usize = 1100;

/// Split an encoded frame into datagram-sized chunks.
pub fn chunk_frame(session: u32, frame: u32, keyframe: bool, data: &[u8]) -> Vec<VideoChunk> {
    let parts: Vec<&[u8]> = if data.is_empty() {
        vec![&[][..]]
    } else {
        data.chunks(VIDEO_CHUNK_PAYLOAD).collect()
    };
    let count = parts.len().min(u16::MAX as usize) as u16;
    parts
        .into_iter()
        .take(count as usize)
        .enumerate()
        .map(|(i, p)| VideoChunk { session, frame, index: i as u16, count, keyframe, data: p.to_vec() })
        .collect()
}

/// Reassembles [`VideoChunk`]s into whole frames, dropping frames that are
/// superseded before they complete.
/// Frame number, keyframe flag, the chunks received so far, and how many.
type PartialFrame = (u32, bool, Vec<Option<Vec<u8>>>, usize);

#[derive(Default)]
pub struct FrameAssembler {
    current: Option<PartialFrame>,
    /// Frames that were started but never completed.
    pub lost: u32,
    last_complete: Option<u32>,
}

impl FrameAssembler {
    /// Feed a chunk. Returns `(frame, keyframe, bytes)` when a frame completes.
    pub fn push(&mut self, c: VideoChunk) -> Option<(u32, bool, Vec<u8>)> {
        if let Some(last) = self.last_complete {
            if c.frame <= last {
                return None; // late chunk of an old frame
            }
        }
        match &mut self.current {
            Some((f, _, _, _)) if *f == c.frame => {}
            Some((f, _, _, _)) if *f > c.frame => return None,
            _ => {
                if self.current.is_some() {
                    self.lost += 1;
                }
                self.current = Some((c.frame, c.keyframe, vec![None; c.count as usize], 0));
            }
        }
        let (frame, key, parts, filled) = self.current.as_mut().unwrap();
        let idx = c.index as usize;
        if idx >= parts.len() || parts[idx].is_some() {
            return None;
        }
        parts[idx] = Some(c.data);
        *filled += 1;
        if *filled == parts.len() {
            let (frame, key) = (*frame, *key);
            let bytes = std::mem::take(parts).into_iter().flatten().flatten().collect();
            self.current = None;
            self.last_complete = Some(frame);
            return Some((frame, key, bytes));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frame_roundtrip() {
        let msgs = vec![
            Control::Ping(7),
            Control::System(SystemAction::Lock),
            Control::Notify(Notification {
                id: "n1".into(),
                app: "Mail".into(),
                title: "Hi".into(),
                body: "Body".into(),
                icon_png: None,
                timestamp_ms: 1,
            }),
            Control::KvmEnter { x: 3.0, y: 540.0, home: vec![Frame { x: -1920, y: 0, w: 1920, h: 1080 }] },
            Control::Layout { dx: 1920, dy: -100 },
        ];
        let mut buf = Vec::new();
        for m in &msgs {
            write_frame(&mut buf, m).await.unwrap();
        }
        let mut r = &buf[..];
        for m in &msgs {
            let got: Control = read_frame(&mut r).await.unwrap().unwrap();
            assert_eq!(&got, m);
        }
        assert!(read_frame::<_, Control>(&mut r).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn rejects_oversized_frame() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&((MAX_FRAME as u32) + 1).to_be_bytes());
        let mut r = &buf[..];
        assert!(matches!(read_frame::<_, Control>(&mut r).await, Err(ProtoError::TooLarge(_))));
    }

    #[test]
    fn chunk_and_reassemble() {
        let data: Vec<u8> = (0..5000u32).map(|i| i as u8).collect();
        let chunks = chunk_frame(1, 3, true, &data);
        assert_eq!(chunks.len(), 5);
        let mut a = FrameAssembler::default();
        let mut out = None;
        // deliver out of order
        for c in chunks.into_iter().rev() {
            let wire = encode(&c).unwrap();
            assert!(wire.len() <= 1200);
            out = a.push(decode(&wire).unwrap()).or(out);
        }
        assert_eq!(out, Some((3, true, data)));
    }

    #[test]
    fn incomplete_frame_counts_as_lost() {
        let mut a = FrameAssembler::default();
        let f1 = chunk_frame(1, 1, true, &[1u8; 3000]);
        let f2 = chunk_frame(1, 2, false, &[2u8; 100]);
        a.push(f1[0].clone());
        assert!(a.push(f2[0].clone()).is_some());
        assert_eq!(a.lost, 1);
        // late chunk from frame 1 is ignored
        assert!(a.push(f1[1].clone()).is_none());
    }
}
