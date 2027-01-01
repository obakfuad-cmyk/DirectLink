use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

use tokio::net::UdpSocket;

use crate::error::NetError;

/// Build a standard 102-byte Wake-on-LAN Magic Packet (`6x 0xFF` + `16x MAC`).
pub fn build_magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut pkt = [0u8; 102];
    pkt[0..6].fill(0xFF);
    for i in 0..16 {
        let start = 6 + i * 6;
        pkt[start..start + 6].copy_from_slice(&mac);
    }
    pkt
}

/// Parse a colon/dash-separated MAC address string (e.g., `"AA:BB:CC:DD:EE:FF"`).
pub fn parse_mac(s: &str) -> Result<[u8; 6], NetError> {
    let parts: Vec<&str> = s.trim().split([':', '-']).collect();
    if parts.len() != 6 {
        return Err(NetError::InvalidMac(s.to_owned()));
    }
    let mut mac = [0u8; 6];
    for (i, part) in parts.iter().enumerate() {
        mac[i] = u8::from_str_radix(part, 16).map_err(|_| NetError::InvalidMac(s.to_owned()))?;
    }
    Ok(mac)
}

/// Broadcast a Wake-on-LAN Magic Packet on UDP port 9 (and optionally a targeted broadcast).
pub async fn send_wake_on_lan(mac: [u8; 6], broadcast_addr: Option<Ipv4Addr>) -> Result<(), NetError> {
    let pkt = build_magic_packet(mac);
    let sock = UdpSocket::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))).await?;
    sock.set_broadcast(true)?;
    let target = SocketAddrV4::new(broadcast_addr.unwrap_or(Ipv4Addr::BROADCAST), 9);
    sock.send_to(&pkt, target).await?;
    Ok(())
}
