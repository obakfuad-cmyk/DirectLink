use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use rand::RngCore;
use tokio::net::UdpSocket;

use crate::error::NetError;

/// RFC 5389 / RFC 8489 STUN magic cookie (`0x2112A442`).
pub const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
const MSG_BINDING_REQUEST: u16 = 0x0001;
const MSG_BINDING_RESPONSE: u16 = 0x0101;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// Default public RFC 8489 STUN servers (user-configurable; zero DirectLink servers).
pub const DEFAULT_STUN_SERVERS: &[&str] = &[
    "stun.cloudflare.com:3478",
    "stun.l.google.com:19302",
];

/// Build a 20-byte RFC 8489 STUN Binding Request with a random 96-bit transaction ID.
pub fn build_binding_request() -> ([u8; 20], [u8; 12]) {
    let mut tx_id = [0u8; 12];
    rand::rngs::OsRng.fill_bytes(&mut tx_id);
    let mut pkt = [0u8; 20];
    pkt[0..2].copy_from_slice(&MSG_BINDING_REQUEST.to_be_bytes());
    pkt[2..4].copy_from_slice(&0u16.to_be_bytes());
    pkt[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    pkt[8..20].copy_from_slice(&tx_id);
    (pkt, tx_id)
}

/// Build a STUN Binding Success Response carrying `XOR-MAPPED-ADDRESS` (used by tests & LAN probes).
pub fn build_binding_response(tx_id: &[u8; 12], reflexive: SocketAddr) -> Vec<u8> {
    let cookie_bytes = STUN_MAGIC_COOKIE.to_be_bytes();
    let xport = reflexive.port() ^ (STUN_MAGIC_COOKIE >> 16) as u16;
    let mut attr = Vec::with_capacity(24);
    attr.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());

    match reflexive.ip() {
        IpAddr::V4(ip) => {
            attr.extend_from_slice(&8u16.to_be_bytes());
            attr.push(0);
            attr.push(0x01); // IPv4 family
            attr.extend_from_slice(&xport.to_be_bytes());
            let octets = ip.octets();
            for i in 0..4 {
                attr.push(octets[i] ^ cookie_bytes[i]);
            }
        }
        IpAddr::V6(ip) => {
            attr.extend_from_slice(&20u16.to_be_bytes());
            attr.push(0);
            attr.push(0x02); // IPv6 family
            attr.extend_from_slice(&xport.to_be_bytes());
            let octets = ip.octets();
            let mut key = [0u8; 16];
            key[0..4].copy_from_slice(&cookie_bytes);
            key[4..16].copy_from_slice(tx_id);
            for i in 0..16 {
                attr.push(octets[i] ^ key[i]);
            }
        }
    }

    let mut pkt = Vec::with_capacity(20 + attr.len());
    pkt.extend_from_slice(&MSG_BINDING_RESPONSE.to_be_bytes());
    pkt.extend_from_slice(&(attr.len() as u16).to_be_bytes());
    pkt.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    pkt.extend_from_slice(tx_id);
    pkt.extend_from_slice(&attr);
    pkt
}

/// Check if a UDP packet looks like a STUN Binding Request and return its 12-byte transaction ID.
pub fn parse_binding_request(pkt: &[u8]) -> Option<[u8; 12]> {
    if pkt.len() < 20 {
        return None;
    }
    let msg_type = u16::from_be_bytes([pkt[0], pkt[1]]);
    let cookie = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
    if msg_type != MSG_BINDING_REQUEST || cookie != STUN_MAGIC_COOKIE {
        return None;
    }
    let mut tx_id = [0u8; 12];
    tx_id.copy_from_slice(&pkt[8..20]);
    Some(tx_id)
}

/// Parse a STUN Binding Success Response and verify the transaction ID.
pub fn parse_binding_response(pkt: &[u8], expected_tx_id: &[u8; 12]) -> Result<SocketAddr, NetError> {
    if pkt.len() < 20 {
        return Err(NetError::Stun("response shorter than 20 bytes".into()));
    }
    let msg_type = u16::from_be_bytes([pkt[0], pkt[1]]);
    let msg_len = usize::from(u16::from_be_bytes([pkt[2], pkt[3]]));
    let cookie = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
    if msg_type != MSG_BINDING_RESPONSE {
        return Err(NetError::Stun(format!("unexpected message type 0x{msg_type:04x}")));
    }
    if cookie != STUN_MAGIC_COOKIE {
        return Err(NetError::Stun("magic cookie mismatch".into()));
    }
    if &pkt[8..20] != expected_tx_id {
        return Err(NetError::Stun("transaction ID mismatch".into()));
    }
    if pkt.len() < 20 + msg_len {
        return Err(NetError::Stun("truncated STUN attributes".into()));
    }

    let cookie_bytes = STUN_MAGIC_COOKIE.to_be_bytes();
    let mut offset = 20usize;
    let end = 20 + msg_len;
    let mut fallback_mapped = None;

    while offset + 4 <= end {
        let attr_type = u16::from_be_bytes([pkt[offset], pkt[offset + 1]]);
        let attr_len = usize::from(u16::from_be_bytes([pkt[offset + 2], pkt[offset + 3]]));
        offset += 4;
        if offset + attr_len > end {
            return Err(NetError::Stun("truncated attribute payload".into()));
        }
        let val = &pkt[offset..offset + attr_len];
        // Attributes are padded to 4-byte boundaries.
        offset += (attr_len + 3) & !3;

        if attr_type == ATTR_XOR_MAPPED_ADDRESS || attr_type == ATTR_MAPPED_ADDRESS {
            if val.len() < 8 {
                continue;
            }
            let family = val[1];
            let raw_port = u16::from_be_bytes([val[2], val[3]]);
            let port = if attr_type == ATTR_XOR_MAPPED_ADDRESS {
                raw_port ^ (STUN_MAGIC_COOKIE >> 16) as u16
            } else {
                raw_port
            };

            let addr = match family {
                0x01 if val.len() >= 8 => {
                    let mut octets = [val[4], val[5], val[6], val[7]];
                    if attr_type == ATTR_XOR_MAPPED_ADDRESS {
                        for i in 0..4 {
                            octets[i] ^= cookie_bytes[i];
                        }
                    }
                    Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(octets)), port))
                }
                0x02 if val.len() >= 20 => {
                    let mut octets = [0u8; 16];
                    octets.copy_from_slice(&val[4..20]);
                    if attr_type == ATTR_XOR_MAPPED_ADDRESS {
                        let mut key = [0u8; 16];
                        key[0..4].copy_from_slice(&cookie_bytes);
                        key[4..16].copy_from_slice(expected_tx_id);
                        for i in 0..16 {
                            octets[i] ^= key[i];
                        }
                    }
                    Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), port))
                }
                _ => None,
            };

            if let Some(sa) = addr {
                if attr_type == ATTR_XOR_MAPPED_ADDRESS {
                    return Ok(sa);
                }
                fallback_mapped = Some(sa);
            }
        }
    }

    fallback_mapped.ok_or_else(|| NetError::Stun("no mapped address attribute found".into()))
}

/// Discover this socket's reflexive `IP:Port` using the given STUN server address.
pub async fn discover_reflexive_addr(
    socket: &UdpSocket,
    stun_server: SocketAddr,
    timeout: Duration,
) -> Result<SocketAddr, NetError> {
    let (req, tx_id) = build_binding_request();
    socket.send_to(&req, stun_server).await?;

    let mut buf = [0u8; 512];
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(NetError::Timeout("STUN binding response"));
        }
        let (n, _from) = tokio::time::timeout(remaining, socket.recv_from(&mut buf))
            .await
            .map_err(|_| NetError::Timeout("STUN binding response"))??;
        if let Ok(addr) = parse_binding_response(&buf[..n], &tx_id) {
            return Ok(addr);
        }
    }
}
