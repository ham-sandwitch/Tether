//! QUIC endpoint shared by every feature.

use crate::identity::Identity;
use crate::tls;
use anyhow::{Context, Result};
use std::net::SocketAddr;
use tether_proto::StreamKind;

/// One QUIC endpoint that both accepts and dials.
#[derive(Clone)]
pub struct Node {
    pub endpoint: quinn::Endpoint,
    pub identity: Identity,
}

impl Node {
    /// Bind to `addr` (use port 0 to pick any free port).
    pub fn bind(identity: Identity, addr: SocketAddr) -> Result<Self> {
        let mut endpoint = quinn::Endpoint::server(tls::server_config(&identity)?, addr)
            .with_context(|| format!("binding QUIC endpoint on {addr}"))?;
        endpoint.set_default_client_config(tls::client_config(&identity)?);
        Ok(Self { endpoint, identity })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.endpoint.local_addr()?)
    }

    pub async fn dial(&self, addr: SocketAddr) -> Result<quinn::Connection> {
        let conn = self.endpoint.connect(addr, "tether")?.await.with_context(|| format!("connecting to {addr}"))?;
        Ok(conn)
    }

    pub async fn accept(&self) -> Option<quinn::Incoming> {
        self.endpoint.accept().await
    }
}

/// How a connection to a peer is set up. LAN is direct; an internet relay
/// or hole-punching connector can implement the same trait later.
pub trait Connector: Send + Sync {
    fn connect(
        &self,
        node: &Node,
        candidates: Vec<SocketAddr>,
    ) -> impl std::future::Future<Output = Result<quinn::Connection>> + Send;
}

/// Tries each candidate address directly, in order.
pub struct LanConnector;

impl Connector for LanConnector {
    async fn connect(&self, node: &Node, candidates: Vec<SocketAddr>) -> Result<quinn::Connection> {
        let mut last = None;
        for addr in candidates {
            match tokio::time::timeout(std::time::Duration::from_secs(4), node.dial(addr)).await {
                Ok(Ok(c)) => return Ok(c),
                Ok(Err(e)) => last = Some(e),
                Err(_) => last = Some(anyhow::anyhow!("timed out connecting to {addr}")),
            }
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("no address known for peer")))
    }
}

/// Open a unidirectional stream tagged with `kind`.
pub async fn open_uni(conn: &quinn::Connection, kind: StreamKind) -> Result<quinn::SendStream> {
    let mut s = conn.open_uni().await?;
    s.write_all(&[kind as u8]).await?;
    Ok(s)
}

/// Open a bidirectional stream tagged with `kind`.
pub async fn open_bi(conn: &quinn::Connection, kind: StreamKind) -> Result<(quinn::SendStream, quinn::RecvStream)> {
    let (mut s, r) = conn.open_bi().await?;
    s.write_all(&[kind as u8]).await?;
    Ok((s, r))
}

/// Read the [`StreamKind`] tag at the start of an incoming stream.
pub async fn read_kind(r: &mut quinn::RecvStream) -> Result<StreamKind> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b).await?;
    Ok(StreamKind::try_from(b[0])?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tether_proto::{read_frame, write_frame, Control};

    #[tokio::test]
    async fn connects_and_sees_pinned_fingerprints() {
        let a = Node::bind(Identity::generate().unwrap(), "127.0.0.1:0".parse().unwrap()).unwrap();
        let b = Node::bind(Identity::generate().unwrap(), "127.0.0.1:0".parse().unwrap()).unwrap();
        let b_addr = b.local_addr().unwrap();
        let (fa, fb) = (a.identity.fingerprint, b.identity.fingerprint);

        let server = tokio::spawn(async move {
            let conn = b.accept().await.unwrap().await.unwrap();
            assert_eq!(tls::peer_fingerprint(&conn), Some(fa));
            let (mut s, mut r) = conn.accept_bi().await.unwrap();
            assert_eq!(read_kind(&mut r).await.unwrap(), StreamKind::Control);
            let m: Control = read_frame(&mut r).await.unwrap().unwrap();
            write_frame(&mut s, &m).await.unwrap();
            s.finish().unwrap();
            conn.closed().await;
        });

        let conn = LanConnector.connect(&a, vec![b_addr]).await.unwrap();
        assert_eq!(tls::peer_fingerprint(&conn), Some(fb));
        let (mut s, mut r) = open_bi(&conn, StreamKind::Control).await.unwrap();
        write_frame(&mut s, &Control::Ping(42)).await.unwrap();
        let echo: Control = read_frame(&mut r).await.unwrap().unwrap();
        assert_eq!(echo, Control::Ping(42));
        conn.close(0u32.into(), b"done");
        server.await.unwrap();
    }
}
