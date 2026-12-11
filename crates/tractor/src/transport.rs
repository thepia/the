//! The **transport port** (SPEC-0009 `IMPL5`, realizing `ADDR1`/`ADDR3`): the single pluggable seam by
//! which an [`Envelope`] is carried to a peer node, so a sender never branches on location. A destination
//! Address's [`NodeRef`](crate::NodeRef) selects the transport.
//!
//! `tractor` ships the **local-socket** transport ([`LocalSocketTransport`], `ADDR3b`: same-host UDS, WIRE
//! framing). The **iroh** transport (`ADDR3c`: QUIC+TLS, dial-by-NodeId) is supplied by the host (`cli`),
//! so this crate's core stays **iroh-free**: a `NodeRef::Node` carries the opaque 32-byte ed25519 key that
//! is byte-identical to an iroh NodeId, interpreted only by the cli-side transport.
//!
//! The port is **send-only**: it carries outbound frames. Inbound framing and reply correlation stay the
//! hub's job (`VERB6`): a receiving end runs its own read loop (see `provider`/`thepiad`) feeding the
//! router.

use std::io;
use std::path::Path;
use std::sync::Arc;

use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::sync::Mutex;

use crate::Envelope;

/// Largest frame written (1 MiB), matching the hub's `MAX_FRAME` (`WIRE2`).
const MAX_FRAME: usize = 1 << 20;

/// Why a transport could not carry an envelope to a peer node.
#[derive(Debug)]
pub enum TransportError {
    /// The peer connection is not established, or dropped before the frame was written.
    Disconnected,
    /// Serialization or framing failed.
    Io(io::Error),
    /// The encoded frame exceeds `WIRE2` `MAX_FRAME`.
    TooLarge(usize),
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TransportError::Disconnected => f.write_str("transport peer disconnected"),
            TransportError::Io(e) => write!(f, "transport io error: {e}"),
            TransportError::TooLarge(n) => write!(f, "frame of {n} bytes exceeds MAX_FRAME"),
        }
    }
}

impl std::error::Error for TransportError {}

/// The **transport port** (`IMPL5`): carry an [`Envelope`] to its destination peer. Resolves when the frame
/// is written / handed off, **not** when a reply arrives (reply correlation is the hub's job, `VERB6`). A
/// `NodeRef` selects the `Transport`; `the` provides the local-socket impl, `cli` the iroh impl, so a sender
/// realizes `ADDR1` location-transparency without branching on location.
pub trait Transport: Send + Sync {
    /// Deliver `env` to the peer this transport is connected to.
    fn send(
        &self,
        env: &Envelope,
    ) -> impl std::future::Future<Output = Result<(), TransportError>> + Send;
}

/// The same-host **local-socket** transport (`ADDR3b`): frames an [`Envelope`] per `WIRE` (a 4-byte
/// big-endian length prefix then the JSON body) over a held [`UnixStream`]. One half of the pluggable
/// transport port; the iroh half is cli-side. The stream is behind a mutex so the transport is `Sync` and a
/// clone can be shared across tasks (one writer at a time, frames never interleave).
#[derive(Clone)]
pub struct LocalSocketTransport {
    out: Arc<Mutex<UnixStream>>,
}

impl LocalSocketTransport {
    /// Connect to a peer listening at `path`.
    pub async fn connect(path: &Path) -> io::Result<Self> {
        Ok(Self::from_stream(UnixStream::connect(path).await?))
    }

    /// Wrap an already-connected stream (e.g. an accepted connection).
    pub fn from_stream(stream: UnixStream) -> Self {
        Self {
            out: Arc::new(Mutex::new(stream)),
        }
    }
}

impl Transport for LocalSocketTransport {
    async fn send(&self, env: &Envelope) -> Result<(), TransportError> {
        let body = serde_json::to_vec(env).map_err(|e| TransportError::Io(io::Error::other(e)))?;
        if body.len() > MAX_FRAME {
            return Err(TransportError::TooLarge(body.len()));
        }
        let mut s = self.out.lock().await;
        s.write_all(&(body.len() as u32).to_be_bytes())
            .await
            .map_err(TransportError::Io)?;
        s.write_all(&body).await.map_err(TransportError::Io)?;
        s.flush().await.map_err(TransportError::Io)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Address, NodeId, NodeRef};
    use serde_json::json;
    use tokio::io::AsyncReadExt;
    use tokio::net::UnixListener;

    #[test]
    fn node_id_hex_round_trips() {
        let id = NodeId([7u8; 32]);
        let hex = id.to_hex();
        assert_eq!(hex.len(), 64);
        assert_eq!(NodeId::from_hex(&hex), Some(id));
        assert_eq!(NodeId::from_hex("zz"), None, "malformed hex rejected");
        assert_eq!(NodeId::from_hex("ab"), None, "wrong length rejected");
    }

    #[test]
    fn address_node_defaults_local_and_is_wire_backward_compatible() {
        // A bare {actor} (no node field) decodes as Local, so old frames keep working.
        let bare: Address = serde_json::from_value(json!({ "actor": "chat" })).unwrap();
        assert_eq!(bare.node, NodeRef::Local);

        // A Local address serializes WITHOUT a node field (identical wire to before the node dimension).
        let local = Address::new("chat");
        let v = serde_json::to_value(&local).unwrap();
        assert!(v.get("node").is_none(), "Local node is omitted on the wire");

        // A remote-node address round-trips, and serializes the node as one compact hex token.
        let id = NodeId([9u8; 32]);
        let remote = Address::at(NodeRef::Node(id), "hwd");
        let v = serde_json::to_value(&remote).unwrap();
        assert_eq!(v["node"], "09".repeat(32));
        let back: Address = serde_json::from_value(v).unwrap();
        assert_eq!(back, remote);
        assert_eq!(back.node, NodeRef::Node(id));
    }

    /// The local-socket transport carries an envelope to a peer, framed per WIRE, and it decodes identically
    /// on the other end (`IMPL5`/`ADDR3b`).
    #[tokio::test]
    async fn local_socket_transport_carries_an_envelope() {
        let path =
            std::env::temp_dir().join(format!("tractor-transport-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).expect("bind");

        let p = path.clone();
        let sender = tokio::spawn(async move {
            let t = LocalSocketTransport::connect(&p).await.expect("connect");
            t.send(&Envelope::request("hwd", json!({ "cmd": "status" })))
                .await
                .expect("send");
        });

        let (mut peer, _) = listener.accept().await.expect("accept");
        let mut len = [0u8; 4];
        peer.read_exact(&mut len).await.expect("len prefix");
        let n = u32::from_be_bytes(len) as usize;
        let mut body = vec![0u8; n];
        peer.read_exact(&mut body).await.expect("body");
        let env: Envelope = serde_json::from_slice(&body).expect("decode envelope");
        assert_eq!(env.cap, "hwd");
        assert_eq!(env.payload["cmd"], "status");

        sender.await.expect("join");
        let _ = std::fs::remove_file(&path);
    }
}
