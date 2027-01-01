use std::net::SocketAddr;
use std::time::Duration;

use tokio::net::UdpSocket;

use crate::error::NetError;

/// Magic header for simultaneous UDP hole-punch probes (never collides with QUIC headers).
pub const PUNCH_MAGIC: &[u8; 8] = b"DLPUNCH1";
const PUNCH_ACK_MAGIC: &[u8; 8] = b"DLPNACK1";

/// Expand candidate endpoints with sequential port-delta predictions (`+1..=+port_spread`)
/// for predictable symmetric NATs.
pub fn expand_predicted_candidates(base_candidates: &[SocketAddr], port_spread: u16) -> Vec<SocketAddr> {
    let mut out = Vec::with_capacity(base_candidates.len() * (usize::from(port_spread) + 1));
    for &addr in base_candidates {
        out.push(addr);
        for delta in 1..=port_spread {
            if let Some(p) = addr.port().checked_add(delta) {
                out.push(SocketAddr::new(addr.ip(), p));
            }
        }
    }
    out
}

/// Build a 24-byte punch probe carrying our 16-byte `rendezvous_nonce`.
pub fn build_punch_probe(nonce: &[u8; 16], is_ack: bool) -> [u8; 24] {
    let mut pkt = [0u8; 24];
    pkt[0..8].copy_from_slice(if is_ack { PUNCH_ACK_MAGIC } else { PUNCH_MAGIC });
    pkt[8..24].copy_from_slice(nonce);
    pkt
}

/// Execute simultaneous UDP burst hole punching on the shared socket and return the first
/// peer address that completed the probe/ACK exchange.
pub async fn punch_simultaneous(
    socket: &UdpSocket,
    candidates: &[SocketAddr],
    rendezvous_nonce: [u8; 16],
    port_spread: u16,
    timeout: Duration,
) -> Result<SocketAddr, NetError> {
    if candidates.is_empty() {
        return Err(NetError::HolePunch("no candidate endpoints provided".into()));
    }

    let targets = expand_predicted_candidates(candidates, port_spread);
    let probe = build_punch_probe(&rendezvous_nonce, false);
    let ack = build_punch_probe(&rendezvous_nonce, true);
    let deadline = tokio::time::Instant::now() + timeout;
    let mut interval = tokio::time::interval(Duration::from_millis(40));
    let mut buf = [0u8; 256];
    let mut got_peer_probe = false;
    let mut confirmed_addr: Option<SocketAddr> = None;

    loop {
        if tokio::time::Instant::now() >= deadline {
            if let Some(addr) = confirmed_addr {
                return Ok(addr);
            }
            return Err(NetError::HolePunch("simultaneous UDP punch timed out".into()));
        }

        tokio::select! {
            _ = interval.tick() => {
                for &target in &targets {
                    let _ = socket.send_to(&probe, target).await;
                }
            }
            recv = socket.recv_from(&mut buf) => {
                let Ok((n, from)) = recv else { continue };
                if n != 24 || &buf[8..24] != rendezvous_nonce.as_slice() {
                    continue;
                }
                if &buf[0..8] == PUNCH_MAGIC {
                    let _ = socket.send_to(&ack, from).await;
                    got_peer_probe = true;
                    confirmed_addr = Some(from);
                } else if &buf[0..8] == PUNCH_ACK_MAGIC {
                    // Send one extra ACK in case peer missed our first reply.
                    let _ = socket.send_to(&ack, from).await;
                    if got_peer_probe {
                        return Ok(from);
                    }
                    confirmed_addr = Some(from);
                    got_peer_probe = true;
                }
            }
        }
    }
}
