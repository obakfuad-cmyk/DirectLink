use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;
use tokio::sync::{oneshot, Mutex};

use crate::error::NetError;

/// Compact stateless BYON blind relay packet header:
/// - Register:  `DLRLR` + `self_peer_id(16)` (21 bytes)
/// - Forward:   `DLRLF` + `dst_peer_id(16)` + `opaque_payload`
pub const RELAY_REGISTER_MAGIC: &[u8; 5] = b"DLRLR";
pub const RELAY_FORWARD_MAGIC: &[u8; 5] = b"DLRLF";
pub const RELAY_ACK_MAGIC: &[u8; 5] = b"DLRLA";
const SESSION_TTL: Duration = Duration::from_secs(60);

/// Build a 21-byte relay registration packet.
pub fn build_register_packet(self_peer_id: &[u8; 16]) -> [u8; 21] {
    let mut pkt = [0u8; 21];
    pkt[0..5].copy_from_slice(RELAY_REGISTER_MAGIC);
    pkt[5..21].copy_from_slice(self_peer_id);
    pkt
}

/// Build a blind forward packet targeting `dst_peer_id` carrying opaque encrypted bytes.
pub fn build_forward_packet(dst_peer_id: &[u8; 16], payload: &[u8]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(21 + payload.len());
    pkt.extend_from_slice(RELAY_FORWARD_MAGIC);
    pkt.extend_from_slice(dst_peer_id);
    pkt.extend_from_slice(payload);
    pkt
}

/// Optional self-hosted stateless blind UDP forwarder (Tier 4 BYON fallback).
///
/// Never terminates TLS or inspects payloads; forwards opaque bytes purely by 16-byte `PeerId`.
pub struct RelayServer {
    addr: SocketAddr,
    stop_tx: oneshot::Sender<()>,
}

impl RelayServer {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub async fn spawn(bind: SocketAddr) -> Result<Self, NetError> {
        let sock = Arc::new(UdpSocket::bind(bind).await?);
        let addr = sock.local_addr()?;
        let peers: Arc<Mutex<HashMap<[u8; 16], (SocketAddr, Instant)>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (stop_tx, mut stop_rx) = oneshot::channel();

        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let mut cleanup_tick = tokio::time::interval(Duration::from_secs(15));
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    _ = cleanup_tick.tick() => {
                        let now = Instant::now();
                        peers.lock().await.retain(|_, (_, seen)| now.duration_since(*seen) < SESSION_TTL);
                    }
                    res = sock.recv_from(&mut buf) => {
                        let Ok((n, from)) = res else { continue };
                        if n < 21 { continue; }
                        let mut id = [0u8; 16];
                        id.copy_from_slice(&buf[5..21]);
                        if &buf[0..5] == RELAY_REGISTER_MAGIC {
                            peers.lock().await.insert(id, (from, Instant::now()));
                            let _ = sock.send_to(RELAY_ACK_MAGIC, from).await;
                        } else if &buf[0..5] == RELAY_FORWARD_MAGIC {
                            let target = peers.lock().await.get(&id).map(|&(a, _)| a);
                            if let Some(dst_addr) = target {
                                let _ = sock.send_to(&buf[21..n], dst_addr).await;
                            }
                        }
                    }
                }
            }
        });

        Ok(Self { addr, stop_tx })
    }

    pub fn stop(self) {
        let _ = self.stop_tx.send(());
    }
}

/// Register a local UDP socket with a BYON relay server.
pub async fn register_with_relay(
    socket: &UdpSocket,
    relay_addr: SocketAddr,
    self_peer_id: [u8; 16],
    timeout: Duration,
) -> Result<(), NetError> {
    let reg = build_register_packet(&self_peer_id);
    socket.send_to(&reg, relay_addr).await?;
    let mut buf = [0u8; 64];
    let (n, _) = tokio::time::timeout(timeout, socket.recv_from(&mut buf))
        .await
        .map_err(|_| NetError::Timeout("relay register ack"))??;
    if n >= 5 && &buf[0..5] == RELAY_ACK_MAGIC {
        Ok(())
    } else {
        Err(NetError::Relay("unexpected relay ack".into()))
    }
}

/// Send an opaque encrypted payload through a BYON relay to `target_peer_id`.
pub async fn send_via_relay(
    socket: &UdpSocket,
    relay_addr: SocketAddr,
    target_peer_id: [u8; 16],
    payload: &[u8],
) -> Result<usize, NetError> {
    let pkt = build_forward_packet(&target_peer_id, payload);
    Ok(socket.send_to(&pkt, relay_addr).await?)
}
