//! Resumable, verified file transfer over any ordered byte stream (a QUIC
//! bidirectional stream in the app).
//!
//! Protocol: the sender sends [`FileMsg::Offer`] with the file's size and
//! SHA-256. The receiver answers `Accept { offset }`, where `offset` is the
//! length of a partial download it already has (resume), or `Decline`. The
//! sender streams the raw bytes from `offset`; the receiver checks the hash
//! of the whole file and answers `Done`.

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tether_proto::{read_frame, write_frame, FileMsg};
use tokio::fs::{File, OpenOptions};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt};

const BUF: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    pub transfer_id: u64,
    pub name: String,
    pub size: u64,
    pub sha256: [u8; 32],
}

pub async fn hash_file(path: &Path) -> Result<[u8; 32]> {
    let mut f = File::open(path).await?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; BUF];
    loop {
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().into())
}

/// Send `path`. `progress(sent, total)` is called as bytes go out.
pub async fn send_file<R, W>(
    r: &mut R,
    w: &mut W,
    path: &Path,
    transfer_id: u64,
    mut progress: impl FnMut(u64, u64),
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let name = path.file_name().and_then(|n| n.to_str()).context("file has no name")?.to_string();
    let size = tokio::fs::metadata(path).await?.len();
    let sha256 = hash_file(path).await?;
    write_frame(w, &FileMsg::Offer { transfer_id, name, size, sha256 }).await?;

    let offset = match read_frame::<_, FileMsg>(r).await? {
        Some(FileMsg::Accept { offset }) if offset <= size => offset,
        Some(FileMsg::Accept { .. }) => bail!("receiver asked for an offset past the end of the file"),
        Some(FileMsg::Decline { reason }) => bail!("declined: {reason}"),
        _ => bail!("unexpected reply to file offer"),
    };

    let mut f = File::open(path).await?;
    f.seek(std::io::SeekFrom::Start(offset)).await?;
    let mut sent = offset;
    progress(sent, size);
    let mut buf = vec![0u8; BUF];
    while sent < size {
        let want = ((size - sent) as usize).min(BUF);
        let n = f.read(&mut buf[..want]).await?;
        if n == 0 {
            bail!("file shrank while sending");
        }
        w.write_all(&buf[..n]).await?;
        sent += n as u64;
        progress(sent, size);
    }
    w.flush().await?;

    match read_frame::<_, FileMsg>(r).await? {
        Some(FileMsg::Done { ok: true, .. }) => Ok(()),
        Some(FileMsg::Done { ok: false, error }) => bail!("receiver failed: {}", error.unwrap_or_default()),
        _ => bail!("no completion from receiver"),
    }
}

/// Keep only the final path component and drop characters that are invalid
/// on Windows or macOS, so a peer can't write outside the download folder.
pub fn sanitize_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .map(|c| if c.is_control() || r#"<>:"|?*"#.contains(c) { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim().trim_matches('.').to_string();
    if cleaned.is_empty() {
        "file".into()
    } else {
        cleaned
    }
}

/// `dir/name`, or `dir/name (1).ext`, `(2)`… if that already exists.
fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let p = dir.join(name);
    if !p.exists() {
        return p;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    (1..)
        .map(|i| dir.join(format!("{stem} ({i}){ext}")))
        .find(|p| !p.exists())
        .unwrap()
}

/// Receive one file into `dir`. `decide` sees the offer and returns
/// `Err(reason)` to decline. Returns the saved path.
pub async fn receive_file<R, W>(
    r: &mut R,
    w: &mut W,
    dir: &Path,
    decide: impl FnOnce(&Offer) -> std::result::Result<(), String>,
    mut progress: impl FnMut(&Offer, u64),
) -> Result<PathBuf>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let offer = match read_frame::<_, FileMsg>(r).await? {
        Some(FileMsg::Offer { transfer_id, name, size, sha256 }) => {
            Offer { transfer_id, name: sanitize_name(&name), size, sha256 }
        }
        _ => bail!("expected a file offer"),
    };
    if let Err(reason) = decide(&offer) {
        write_frame(w, &FileMsg::Decline { reason: reason.clone() }).await?;
        bail!("declined: {reason}");
    }
    tokio::fs::create_dir_all(dir).await?;
    // The partial file is keyed by the content hash, so a resumed transfer
    // only ever continues the same file.
    let part = dir.join(format!(".{}.{}.part", offer.name, hex8(&offer.sha256)));
    let mut offset = tokio::fs::metadata(&part).await.map(|m| m.len()).unwrap_or(0);
    if offset > offer.size {
        tokio::fs::remove_file(&part).await?;
        offset = 0;
    }
    write_frame(w, &FileMsg::Accept { offset }).await?;

    let result = async {
        let mut f = OpenOptions::new().create(true).append(true).open(&part).await?;
        let mut got = offset;
        progress(&offer, got);
        let mut buf = vec![0u8; BUF];
        while got < offer.size {
            let want = ((offer.size - got) as usize).min(BUF);
            let n = r.read(&mut buf[..want]).await?;
            if n == 0 {
                bail!("connection closed after {got} of {} bytes (partial file kept for resume)", offer.size);
            }
            f.write_all(&buf[..n]).await?;
            got += n as u64;
            progress(&offer, got);
        }
        f.flush().await?;
        drop(f);
        if hash_file(&part).await? != offer.sha256 {
            let _ = tokio::fs::remove_file(&part).await;
            bail!("checksum mismatch");
        }
        let dest = unique_path(dir, &offer.name);
        tokio::fs::rename(&part, &dest).await?;
        Ok(dest)
    }
    .await;

    let done = match &result {
        Ok(_) => FileMsg::Done { ok: true, error: None },
        Err(e) => FileMsg::Done { ok: false, error: Some(e.to_string()) },
    };
    let _ = write_frame(w, &done).await;
    result
}

fn hex8(h: &[u8; 32]) -> String {
    h[..4].iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn write_random(path: &Path, len: usize) {
        let data: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
        tokio::fs::write(path, data).await.unwrap();
    }

    #[tokio::test]
    async fn transfers_and_verifies() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let path = src.path().join("report.bin");
        write_random(&path, 1_000_003).await;

        let (a, b) = tokio::io::duplex(64 * 1024);
        let (mut ar, mut aw) = tokio::io::split(a);
        let (mut br, mut bw) = tokio::io::split(b);
        let (s, r) = tokio::join!(
            send_file(&mut ar, &mut aw, &path, 1, |_, _| {}),
            receive_file(&mut br, &mut bw, dst.path(), |_| Ok(()), |_, _| {}),
        );
        s.unwrap();
        let saved = r.unwrap();
        assert_eq!(saved.file_name().unwrap(), "report.bin");
        assert_eq!(tokio::fs::read(&saved).await.unwrap(), tokio::fs::read(&path).await.unwrap());

        // Second copy gets a unique name.
        let (a, b) = tokio::io::duplex(64 * 1024);
        let (mut ar, mut aw) = tokio::io::split(a);
        let (mut br, mut bw) = tokio::io::split(b);
        let (_, r) = tokio::join!(
            send_file(&mut ar, &mut aw, &path, 2, |_, _| {}),
            receive_file(&mut br, &mut bw, dst.path(), |_| Ok(()), |_, _| {}),
        );
        assert_eq!(r.unwrap().file_name().unwrap(), "report (1).bin");
    }

    #[tokio::test]
    async fn resumes_from_partial_file() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let path = src.path().join("big.dat");
        write_random(&path, 500_000).await;
        let full = tokio::fs::read(&path).await.unwrap();
        let hash = hash_file(&path).await.unwrap();
        // Pretend an earlier attempt got 200 kB.
        let part = dst.path().join(format!(".big.dat.{}.part", hex8(&hash)));
        tokio::fs::write(&part, &full[..200_000]).await.unwrap();

        let (a, b) = tokio::io::duplex(64 * 1024);
        let (mut ar, mut aw) = tokio::io::split(a);
        let (mut br, mut bw) = tokio::io::split(b);
        let mut first = None;
        let (s, r) = tokio::join!(
            send_file(&mut ar, &mut aw, &path, 1, |sent, _| {
                first.get_or_insert(sent);
            }),
            receive_file(&mut br, &mut bw, dst.path(), |_| Ok(()), |_, _| {}),
        );
        s.unwrap();
        assert_eq!(first, Some(200_000));
        assert_eq!(tokio::fs::read(r.unwrap()).await.unwrap(), full);
        assert!(!part.exists());
    }

    #[tokio::test]
    async fn corrupt_partial_is_rejected_and_removed() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let path = src.path().join("x.bin");
        write_random(&path, 10_000).await;
        let hash = hash_file(&path).await.unwrap();
        let part = dst.path().join(format!(".x.bin.{}.part", hex8(&hash)));
        tokio::fs::write(&part, vec![0xFFu8; 5_000]).await.unwrap();

        let (a, b) = tokio::io::duplex(64 * 1024);
        let (mut ar, mut aw) = tokio::io::split(a);
        let (mut br, mut bw) = tokio::io::split(b);
        let (s, r) = tokio::join!(
            send_file(&mut ar, &mut aw, &path, 1, |_, _| {}),
            receive_file(&mut br, &mut bw, dst.path(), |_| Ok(()), |_, _| {}),
        );
        assert!(s.is_err());
        assert!(r.unwrap_err().to_string().contains("checksum"));
        assert!(!part.exists());
    }

    #[tokio::test]
    async fn decline_is_reported_to_sender() {
        let src = tempfile::tempdir().unwrap();
        let path = src.path().join("y.bin");
        write_random(&path, 10).await;
        let (a, b) = tokio::io::duplex(1024);
        let (mut ar, mut aw) = tokio::io::split(a);
        let (mut br, mut bw) = tokio::io::split(b);
        let (s, _) = tokio::join!(
            send_file(&mut ar, &mut aw, &path, 1, |_, _| {}),
            receive_file(&mut br, &mut bw, src.path(), |_| Err("no thanks".into()), |_, _| {}),
        );
        assert!(s.unwrap_err().to_string().contains("no thanks"));
    }

    #[test]
    fn names_are_sanitized() {
        assert_eq!(sanitize_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_name("C:\\Windows\\evil.exe"), "evil.exe");
        assert_eq!(sanitize_name("a<b>c?.txt"), "a_b_c_.txt");
        assert_eq!(sanitize_name(".."), "file");
        assert_eq!(sanitize_name(""), "file");
    }
}
