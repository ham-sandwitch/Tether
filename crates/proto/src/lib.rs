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
    /// System audio while a remote-desktop session runs (unidirectional,
    /// host to viewer): [`AudioPacket`]s. Older versions ignore it.
    Audio = 8,
    /// Something sent from a device card (unidirectional): one [`ShareItem`].
    /// Older versions ignore it.
    Share = 9,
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
            8 => Self::Audio,
            9 => Self::Share,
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

/// Sent from one computer's device card to the other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShareItem {
    /// Open this web address there (http and https only).
    Link(String),
    /// Put this text on the clipboard there.
    Text(String),
    /// Press a media or volume key there (play/pause, next, volume...).
    MediaKey(crate::input::Key),
    /// From a viewer: cover (or uncover) the host's own screens while the
    /// view lasts, so people beside it can't watch (privacy mode).
    Privacy(bool),
}

/// About 10 ms of interleaved 16-bit PCM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioPacket {
    pub rate: u32,
    pub channels: u16,
    pub samples: Vec<i16>,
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

/// Data chunks covered by one parity chunk. One chunk lost in each group
/// can be rebuilt; the cost is one extra datagram per group (12.5%).
pub const FEC_GROUP: usize = 8;

/// Parity chunks for `chunks` (from [`chunk_frame`]): one per
/// [`FEC_GROUP`] data chunks, numbered from `count` up, so viewers that
/// don't know about them ignore them as out of range. Each holds the XOR of
/// its group's lengths (2 bytes) and then of their bytes.
pub fn parity_chunks(chunks: &[VideoChunk]) -> Vec<VideoChunk> {
    let Some(first) = chunks.first() else { return vec![] };
    let count = first.count as usize;
    if count < 2 {
        return vec![];
    }
    let groups = count.div_ceil(FEC_GROUP);
    if count + groups > u16::MAX as usize {
        return vec![];
    }
    (0..groups)
        .map(|g| {
            let members = &chunks[g * FEC_GROUP..((g + 1) * FEC_GROUP).min(chunks.len())];
            let longest = members.iter().map(|c| c.data.len()).max().unwrap_or(0);
            let mut data = vec![0u8; 2 + longest];
            for c in members {
                let len = (c.data.len() as u16).to_be_bytes();
                data[0] ^= len[0];
                data[1] ^= len[1];
                for (d, b) in data[2..].iter_mut().zip(&c.data) {
                    *d ^= b;
                }
            }
            VideoChunk { session: first.session, frame: first.frame, index: (count + g) as u16, count: first.count, keyframe: first.keyframe, data }
        })
        .collect()
}

/// Reassembles [`VideoChunk`]s into whole frames, dropping frames that are
/// superseded before they complete, and rebuilding a lost chunk from its
/// group's parity chunk when it can.
struct PartialFrame {
    frame: u32,
    key: bool,
    parts: Vec<Option<Vec<u8>>>,
    filled: usize,
    parity: Vec<Option<Vec<u8>>>,
}

#[derive(Default)]
pub struct FrameAssembler {
    current: Option<PartialFrame>,
    /// Frames that were started but never completed.
    pub lost: u32,
    /// Chunks rebuilt from parity.
    pub recovered: u32,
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
        match &self.current {
            Some(p) if p.frame == c.frame => {}
            Some(p) if p.frame > c.frame => return None,
            _ => {
                if self.current.is_some() {
                    self.lost += 1;
                }
                let n = c.count as usize;
                self.current = Some(PartialFrame { frame: c.frame, key: c.keyframe, parts: vec![None; n], filled: 0, parity: vec![None; n.div_ceil(FEC_GROUP)] });
            }
        }
        let p = self.current.as_mut().unwrap();
        let idx = c.index as usize;
        let n = p.parts.len();
        if idx >= n {
            // A parity chunk.
            let g = idx - n;
            if g >= p.parity.len() || p.parity[g].is_some() {
                return None;
            }
            p.parity[g] = Some(c.data);
            if Self::repair(p, g) {
                self.recovered += 1;
            }
        } else {
            if p.parts[idx].is_some() {
                return None;
            }
            p.parts[idx] = Some(c.data);
            p.filled += 1;
            if p.filled < n && Self::repair(p, idx / FEC_GROUP) {
                self.recovered += 1;
            }
        }
        if p.filled == n {
            let p = self.current.take().unwrap();
            let bytes = p.parts.into_iter().flatten().flatten().collect();
            self.last_complete = Some(p.frame);
            return Some((p.frame, p.key, bytes));
        }
        None
    }

    /// Rebuild group `g`'s one missing chunk from its parity, if possible.
    fn repair(p: &mut PartialFrame, g: usize) -> bool {
        let Some(Some(parity)) = p.parity.get(g) else { return false };
        let range = g * FEC_GROUP..((g + 1) * FEC_GROUP).min(p.parts.len());
        let missing: Vec<usize> = range.clone().filter(|&i| p.parts[i].is_none()).collect();
        if missing.len() != 1 || parity.len() < 2 {
            return false;
        }
        let mut len = u16::from_be_bytes([parity[0], parity[1]]);
        let mut data = parity[2..].to_vec();
        for i in range {
            if let Some(d) = &p.parts[i] {
                len ^= d.len() as u16;
                for (x, b) in data.iter_mut().zip(d) {
                    *x ^= b;
                }
            }
        }
        if len as usize > data.len() {
            return false;
        }
        data.truncate(len as usize);
        p.parts[missing[0]] = Some(data);
        p.filled += 1;
        true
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

    #[test]
    fn parity_rebuilds_one_lost_chunk_per_group() {
        let data: Vec<u8> = (0..20_000u32).map(|i| (i * 7) as u8).collect();
        let chunks = chunk_frame(1, 5, false, &data);
        let parity = parity_chunks(&chunks);
        assert_eq!(parity.len(), chunks.len().div_ceil(FEC_GROUP));
        for p in &parity {
            assert!(encode(p).unwrap().len() <= 1200);
        }
        // Lose the second chunk and the last (short) one: different groups.
        let last = chunks.len() - 1;
        let mut a = FrameAssembler::default();
        let mut out = None;
        for (i, c) in chunks.iter().enumerate() {
            if i != 1 && i != last {
                out = a.push(c.clone()).or(out);
            }
        }
        for p in &parity {
            out = a.push(p.clone()).or(out);
        }
        assert_eq!(out, Some((5, false, data)));
        assert_eq!(a.recovered, 2);
        assert_eq!(a.lost, 0);
    }

    #[test]
    fn two_losses_in_one_group_still_lose_the_frame() {
        let data = vec![9u8; 5000];
        let chunks = chunk_frame(1, 1, true, &data);
        let parity = parity_chunks(&chunks);
        let mut a = FrameAssembler::default();
        for c in chunks.iter().skip(2).chain(&parity) {
            assert!(a.push(c.clone()).is_none());
        }
        assert!(a.push(chunk_frame(1, 2, false, &[1])[0].clone()).is_some());
        assert_eq!(a.lost, 1);
    }

    #[test]
    fn parity_arriving_first_still_works() {
        let data: Vec<u8> = (0..3000u32).map(|i| i as u8).collect();
        let chunks = chunk_frame(1, 1, true, &data);
        let parity = parity_chunks(&chunks);
        let mut a = FrameAssembler::default();
        assert!(a.push(parity[0].clone()).is_none());
        assert!(a.push(chunks[0].clone()).is_none());
        assert_eq!(a.push(chunks[2].clone()), Some((1, true, data)));
    }
}
