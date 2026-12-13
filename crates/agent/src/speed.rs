//! Connection speed test between two paired devices, over their existing
//! QUIC connection (so it measures what screen sharing will actually get).
//!
//! The opener sends a [`SpeedTest`] header. For `ToResponder` it then sends
//! filler for `millis` and the responder answers with what it received; for
//! `FromResponder` the responder sends and the opener measures.

use crate::session::PeerSession;
use anyhow::{bail, Context, Result};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tether_net::transport::open_bi;
use tether_net::LinkStats;
use tether_proto::{read_frame, write_frame, SpeedDirection, SpeedTest, SpeedTestResult, StreamKind};

const CHUNK: usize = 64 * 1024;
/// The responder never sends or waits for longer than this.
pub const MAX_MILLIS: u32 = 5_000;

fn mbps(r: SpeedTestResult) -> f64 {
    if r.micros == 0 {
        return 0.0;
    }
    r.bytes as f64 * 8.0 / r.micros as f64
}

/// Send filler for `millis`. The caller finishes the stream.
async fn send_filler(send: &mut quinn::SendStream, millis: u32) -> Result<()> {
    let buf = bytes::Bytes::from(vec![0u8; CHUNK]);
    let end = Instant::now() + Duration::from_millis(millis as u64);
    while Instant::now() < end {
        send.write_chunk(buf.clone()).await?;
    }
    Ok(())
}

/// Count bytes until the sender finishes. Timing starts at the first byte,
/// so connection setup isn't counted.
async fn receive_filler(recv: &mut quinn::RecvStream, millis: u32) -> Result<SpeedTestResult> {
    let deadline = Duration::from_millis(millis as u64 + 5_000);
    let mut bytes = 0u64;
    let mut start: Option<Instant> = None;
    let mut last = Instant::now();
    tokio::time::timeout(deadline, async {
        while let Some(c) = recv.read_chunk(usize::MAX, true).await? {
            start.get_or_insert_with(Instant::now);
            bytes += c.bytes.len() as u64;
            last = Instant::now();
        }
        anyhow::Ok(())
    })
    .await
    .context("speed test timed out")??;
    let micros = start.map(|s| last.duration_since(s).as_micros() as u64).unwrap_or(0);
    Ok(SpeedTestResult { bytes, micros })
}

async fn one_way(s: &PeerSession, direction: SpeedDirection, millis: u32) -> Result<f64> {
    let (mut send, mut recv) = open_bi(&s.conn, StreamKind::SpeedTest).await?;
    write_frame(&mut send, &SpeedTest { direction, millis }).await?;
    let result = match direction {
        SpeedDirection::ToResponder => {
            send_filler(&mut send, millis).await?;
            send.finish()?;
            read_frame::<_, SpeedTestResult>(&mut recv).await?.context("no speed test result")?
        }
        SpeedDirection::FromResponder => receive_filler(&mut recv, millis).await?,
    };
    Ok(mbps(result))
}

/// Measure both directions, `millis` each.
pub async fn run(s: &PeerSession, millis: u32) -> Result<LinkStats> {
    let millis = millis.clamp(200, MAX_MILLIS);
    let up_mbps = one_way(s, SpeedDirection::ToResponder, millis).await?;
    let down_mbps = one_way(s, SpeedDirection::FromResponder, millis).await?;
    let tested_at = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    Ok(LinkStats { down_mbps, up_mbps, rtt_ms: s.conn.rtt().as_millis() as u32, tested_at })
}

/// Answer a speed test the peer started. One at a time per connection.
pub async fn respond(s: &PeerSession, mut send: quinn::SendStream, mut recv: quinn::RecvStream) -> Result<()> {
    if s.speed_busy.swap(true, Ordering::SeqCst) {
        let _ = send.reset(1u32.into());
        bail!("a speed test is already running");
    }
    let r = async {
        let t: SpeedTest = read_frame(&mut recv).await?.context("no speed test header")?;
        let millis = t.millis.min(MAX_MILLIS);
        match t.direction {
            SpeedDirection::ToResponder => {
                let result = receive_filler(&mut recv, millis).await?;
                write_frame(&mut send, &result).await?;
            }
            SpeedDirection::FromResponder => send_filler(&mut send, millis).await?,
        }
        send.finish()?;
        anyhow::Ok(())
    }
    .await;
    // Free for the next test before waiting on the network: the other side
    // may start one the moment it has our last byte.
    s.speed_busy.store(false, Ordering::SeqCst);
    // Let what we sent reach the other side before the stream drops.
    if r.is_ok() {
        let _ = send.stopped().await;
    }
    r
}
