//! Pairing two devices with a 6-digit code.
//!
//! The responder (the device showing the code) and the initiator (the device
//! where the code is typed) are already connected over QUIC, so each knows
//! the other's certificate fingerprint. They run SPAKE2 with the code as the
//! password and both fingerprints as the identities, then prove to each
//! other they derived the same key. A man-in-the-middle would have different
//! fingerprints on each side, so the identities (and keys) would not match.
//! An attacker who doesn't know the code gets one guess per attempt.

use anyhow::{anyhow, bail, Result};
use hmac::{Hmac, Mac};
use rand::Rng;
use sha2::Sha256;
use spake2::{Ed25519Group, Identity as SpakeId, Password, Spake2};
use subtle::ConstantTimeEq;
use tether_proto::{read_frame, write_frame, DeviceInfo, Pair};
use tokio::io::{AsyncRead, AsyncWrite};

pub const CODE_LEN: usize = 6;

/// A fresh random 6-digit code.
pub fn generate_code() -> String {
    let n: u32 = rand::rng().random_range(0..1_000_000);
    format!("{n:06}")
}

fn normalize(code: &str) -> String {
    code.chars().filter(|c| c.is_ascii_digit()).collect()
}

fn confirm_tag(key: &[u8], role: &[u8], fp_initiator: &[u8; 32], fp_responder: &[u8; 32]) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("hmac accepts any key length");
    mac.update(b"tether-pair-confirm-");
    mac.update(role);
    mac.update(fp_initiator);
    mac.update(fp_responder);
    mac.finalize().into_bytes().to_vec()
}

async fn recv<R: AsyncRead + Unpin>(r: &mut R) -> Result<Pair> {
    match read_frame::<_, Pair>(r).await? {
        Some(Pair::Rejected(why)) => bail!("pairing rejected: {why}"),
        Some(m) => Ok(m),
        None => bail!("peer closed the pairing stream"),
    }
}

/// Run on the device where the user typed the code.
pub async fn initiate<R, W>(
    r: &mut R,
    w: &mut W,
    code: &str,
    my_fp: &[u8; 32],
    peer_fp: &[u8; 32],
    my_info: &DeviceInfo,
) -> Result<DeviceInfo>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let code = normalize(code);
    let (state, msg) = Spake2::<Ed25519Group>::start_a(
        &Password::new(code.as_bytes()),
        &SpakeId::new(my_fp),
        &SpakeId::new(peer_fp),
    );
    write_frame(w, &Pair::Spake(msg)).await?;
    let Pair::Spake(peer_msg) = recv(r).await? else { bail!("unexpected pairing message") };
    let key = state.finish(&peer_msg).map_err(|e| anyhow!("spake2: {e:?}"))?;
    write_frame(w, &Pair::Confirm(confirm_tag(&key, b"A", my_fp, peer_fp))).await?;
    let Pair::Confirm(tag) = recv(r).await? else { bail!("unexpected pairing message") };
    let expected = confirm_tag(&key, b"B", my_fp, peer_fp);
    if !bool::from(tag.ct_eq(&expected)) {
        bail!("pairing failed: wrong code");
    }
    write_frame(w, &Pair::Info(my_info.clone())).await?;
    let Pair::Info(info) = recv(r).await? else { bail!("unexpected pairing message") };
    Ok(info)
}

/// Run on the device showing the code.
pub async fn respond<R, W>(
    r: &mut R,
    w: &mut W,
    code: &str,
    my_fp: &[u8; 32],
    peer_fp: &[u8; 32],
    my_info: &DeviceInfo,
) -> Result<DeviceInfo>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let code = normalize(code);
    let Pair::Spake(peer_msg) = recv(r).await? else { bail!("unexpected pairing message") };
    let (state, msg) = Spake2::<Ed25519Group>::start_b(
        &Password::new(code.as_bytes()),
        &SpakeId::new(peer_fp),
        &SpakeId::new(my_fp),
    );
    write_frame(w, &Pair::Spake(msg)).await?;
    let key = state.finish(&peer_msg).map_err(|e| anyhow!("spake2: {e:?}"))?;
    let Pair::Confirm(tag) = recv(r).await? else { bail!("unexpected pairing message") };
    if !bool::from(tag.ct_eq(&confirm_tag(&key, b"A", peer_fp, my_fp))) {
        let _ = write_frame(w, &Pair::Rejected("wrong code".into())).await;
        bail!("pairing failed: wrong code");
    }
    write_frame(w, &Pair::Confirm(confirm_tag(&key, b"B", peer_fp, my_fp))).await?;
    let Pair::Info(info) = recv(r).await? else { bail!("unexpected pairing message") };
    write_frame(w, &Pair::Info(my_info.clone())).await?;
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tether_proto::Os;

    fn info(name: &str) -> DeviceInfo {
        DeviceInfo { id: name.into(), name: name.into(), os: Os::Linux, macs: vec![], displays: vec![] }
    }

    async fn run(code_a: &str, code_b: &str, fp_seen_by_b: [u8; 32]) -> (Result<DeviceInfo>, Result<DeviceInfo>) {
        let (a, b) = tokio::io::duplex(4096);
        let (mut ar, mut aw) = tokio::io::split(a);
        let (mut br, mut bw) = tokio::io::split(b);
        let fa = [1u8; 32];
        let fb = [2u8; 32];
        let ia = info("a");
        let ib = info("b");
        tokio::join!(
            initiate(&mut ar, &mut aw, code_a, &fa, &fb, &ia),
            respond(&mut br, &mut bw, code_b, &fb, &fp_seen_by_b, &ib),
        )
    }

    #[tokio::test]
    async fn same_code_pairs() {
        let (a, b) = run("123 456", "123456", [1u8; 32]).await;
        assert_eq!(a.unwrap().name, "b");
        assert_eq!(b.unwrap().name, "a");
    }

    #[tokio::test]
    async fn wrong_code_fails_both_sides() {
        let (a, b) = run("123456", "654321", [1u8; 32]).await;
        assert!(a.is_err());
        assert!(b.is_err());
    }

    #[tokio::test]
    async fn mismatched_fingerprints_fail() {
        // B sees a different initiator certificate (as with a MITM relay).
        let (a, b) = run("123456", "123456", [9u8; 32]).await;
        assert!(a.is_err());
        assert!(b.is_err());
    }

    #[test]
    fn codes_are_six_digits() {
        for _ in 0..100 {
            let c = generate_code();
            assert_eq!(c.len(), CODE_LEN);
            assert!(c.chars().all(|c| c.is_ascii_digit()));
        }
    }
}
