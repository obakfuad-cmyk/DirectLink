use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use tokio::net::UdpSocket;

use crate::error::NetError;

/// NAT-PMP (RFC 6886) UDP port.
pub const NAT_PMP_PORT: u16 = 5351;
/// UPnP SSDP multicast address.
pub const SSDP_MULTICAST: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 1900);

/// Result of a successful NAT-PMP or UPnP IGD port mapping request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortMappingLease {
    pub internal_port: u16,
    pub external_port: u16,
    pub lifetime_secs: u32,
}

/// Build a 12-byte RFC 6886 NAT-PMP UDP mapping request packet.
pub fn build_nat_pmp_udp_request(
    internal_port: u16,
    external_port: u16,
    lifetime_secs: u32,
) -> [u8; 12] {
    let mut pkt = [0u8; 12];
    pkt[0] = 0; // version 0
    pkt[1] = 1; // opcode 1 = map UDP
    pkt[2..4].copy_from_slice(&0u16.to_be_bytes());
    pkt[4..6].copy_from_slice(&internal_port.to_be_bytes());
    pkt[6..8].copy_from_slice(&external_port.to_be_bytes());
    pkt[8..12].copy_from_slice(&lifetime_secs.to_be_bytes());
    pkt
}

/// Parse a 16-byte RFC 6886 NAT-PMP UDP mapping response.
pub fn parse_nat_pmp_response(pkt: &[u8]) -> Result<PortMappingLease, NetError> {
    if pkt.len() < 16 {
        return Err(NetError::PortMap("NAT-PMP response shorter than 16 bytes".into()));
    }
    if pkt[0] != 0 || pkt[1] != 129 {
        return Err(NetError::PortMap(format!(
            "unexpected NAT-PMP version/opcode: {}/{}",
            pkt[0], pkt[1]
        )));
    }
    let result_code = u16::from_be_bytes([pkt[2], pkt[3]]);
    if result_code != 0 {
        return Err(NetError::PortMap(format!(
            "NAT-PMP gateway returned error code {result_code}"
        )));
    }
    Ok(PortMappingLease {
        internal_port: u16::from_be_bytes([pkt[8], pkt[9]]),
        external_port: u16::from_be_bytes([pkt[10], pkt[11]]),
        lifetime_secs: u32::from_be_bytes([pkt[12], pkt[13], pkt[14], pkt[15]]),
    })
}

/// Attempt a NAT-PMP UDP port mapping against `gateway_ip:5351`.
pub async fn request_nat_pmp_mapping(
    gateway_ip: Ipv4Addr,
    internal_port: u16,
    external_port: u16,
    lifetime_secs: u32,
    timeout: Duration,
) -> Result<PortMappingLease, NetError> {
    let sock = UdpSocket::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))).await?;
    let req = build_nat_pmp_udp_request(internal_port, external_port, lifetime_secs);
    sock.send_to(&req, SocketAddrV4::new(gateway_ip, NAT_PMP_PORT))
        .await?;
    let mut buf = [0u8; 64];
    let (n, _from) = tokio::time::timeout(timeout, sock.recv_from(&mut buf))
        .await
        .map_err(|_| NetError::Timeout("NAT-PMP mapping response"))??;
    parse_nat_pmp_response(&buf[..n])
}

/// Build an SSDP M-SEARCH payload for UPnP IGD (`WANIPConnection:1`).
pub fn build_ssdp_discover() -> &'static str {
    "M-SEARCH * HTTP/1.1\r\n\
     HOST: 239.255.255.250:1900\r\n\
     ST: urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\n\
     MAN: \"ssdp:discover\"\r\n\
     MX: 2\r\n\r\n"
}

/// Build a SOAP XML body for UPnP IGD `AddPortMapping`.
pub fn build_upnp_add_port_mapping_soap(
    internal_ip: Ipv4Addr,
    internal_port: u16,
    external_port: u16,
    lifetime_secs: u32,
    description: &str,
) -> String {
    format!(
        "<?xml version=\"1.0\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body><u:AddPortMapping xmlns:u=\"urn:schemas-upnp-org:service:WANIPConnection:1\">\
         <NewRemoteHost></NewRemoteHost>\
         <NewExternalPort>{external_port}</NewExternalPort>\
         <NewProtocol>UDP</NewProtocol>\
         <NewInternalPort>{internal_port}</NewInternalPort>\
         <NewInternalClient>{internal_ip}</NewInternalClient>\
         <NewEnabled>1</NewEnabled>\
         <NewPortMappingDescription>{description}</NewPortMappingDescription>\
         <NewLeaseDuration>{lifetime_secs}</NewLeaseDuration>\
         </u:AddPortMapping></s:Body></s:Envelope>"
    )
}

/// Probe the LAN via SSDP multicast to locate a UPnP IGD control description URL.
pub async fn discover_upnp_igd_location(timeout: Duration) -> Result<String, NetError> {
    let sock = UdpSocket::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))).await?;
    sock.send_to(build_ssdp_discover().as_bytes(), SSDP_MULTICAST)
        .await?;
    let mut buf = [0u8; 2048];
    let (n, _from) = tokio::time::timeout(timeout, sock.recv_from(&mut buf))
        .await
        .map_err(|_| NetError::Timeout("UPnP SSDP response"))??;
    let text = std::str::from_utf8(&buf[..n])
        .map_err(|_| NetError::PortMap("invalid UTF-8 in SSDP response".into()))?;
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("location:") {
            let trimmed_len = rest.trim().len();
            let orig = &line[line.len() - trimmed_len..];
            return Ok(orig.trim().to_owned());
        }
    }
    Err(NetError::PortMap("SSDP response missing LOCATION header".into()))
}
