use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};

use crate::error::NetError;

/// mDNS-SD service type advertised by DirectLink hosts on LAN and USB-C/USB4 direct links.
pub const MDNS_SERVICE_TYPE: &str = "_directlink._udp.local.";

/// Link tier classification used to score candidate paths (USB4/10GbE > 1GbE > Wi-Fi > WAN > Relay).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum InterfaceKind {
    Relay = 0,
    Ipv4Punched = 10,
    Ipv6Global = 20,
    Wifi = 30,
    Ethernet1G = 40,
    Ethernet10G = 50,
    Usb4Thunderbolt = 60,
}

/// Scored network candidate address for Happy Eyeballs & automatic QUIC path selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScoredCandidate {
    pub addr: SocketAddr,
    pub kind: InterfaceKind,
    pub score: u16,
}

/// Classify a socket address for initial priority ordering.
pub fn score_candidate(addr: SocketAddr, hint: Option<InterfaceKind>) -> ScoredCandidate {
    let kind = hint.unwrap_or_else(|| match addr.ip() {
        IpAddr::V4(ip) => {
            if ip.is_loopback() || ip.is_link_local() {
                InterfaceKind::Usb4Thunderbolt
            } else if ip.is_private() {
                InterfaceKind::Ethernet1G
            } else {
                InterfaceKind::Ipv4Punched
            }
        }
        IpAddr::V6(ip) => {
            if ip.is_loopback() || is_ipv6_link_local(ip) {
                InterfaceKind::Usb4Thunderbolt
            } else if is_ipv6_ula(ip) {
                InterfaceKind::Ethernet1G
            } else {
                InterfaceKind::Ipv6Global
            }
        }
    });
    // Prefer IPv6 slightly over IPv4 within the same tier (Happy Eyeballs bias).
    let ipv6_bonus = u16::from(addr.is_ipv6());
    let score = (kind as u16) * 10 + ipv6_bonus;
    ScoredCandidate { addr, kind, score }
}

/// Sort candidates highest-score first for parallel Happy Eyeballs probing.
pub fn rank_candidates(candidates: &mut [ScoredCandidate]) {
    candidates.sort_by(|a, b| b.score.cmp(&a.score));
}

fn is_ipv6_link_local(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xffc0) == 0xfe80
}

fn is_ipv6_ula(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xfe00) == 0xfc00
}

/// Discovered local LAN / USB-C peer returned by mDNS-SD.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPeer {
    pub peer_id: String,
    pub display_name: String,
    pub addresses: Vec<SocketAddr>,
}

/// Tier 1 mDNS-SD advertiser and browser.
pub struct MdnsDiscovery {
    daemon: ServiceDaemon,
    registered_fullname: Option<String>,
}

impl MdnsDiscovery {
    pub fn new() -> Result<Self, NetError> {
        let daemon = ServiceDaemon::new().map_err(|e| NetError::Mdns(e.to_string()))?;
        Ok(Self {
            daemon,
            registered_fullname: None,
        })
    }

    /// Advertise this host on `_directlink._udp.local.` with PeerId TXT metadata.
    pub fn advertise(
        &mut self,
        peer_id_base32: &str,
        display_name: &str,
        port: u16,
    ) -> Result<(), NetError> {
        let host_label = format!("dl-{peer_id_base32}.local.");
        let mut props = HashMap::new();
        props.insert("peer_id".to_owned(), peer_id_base32.to_owned());
        props.insert("name".to_owned(), display_name.to_owned());
        props.insert("proto".to_owned(), "1".to_owned());

        let service_info = ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            peer_id_base32,
            &host_label,
            "",
            port,
            props,
        )
        .map_err(|e| NetError::Mdns(e.to_string()))?
        .enable_addr_auto();

        let fullname = service_info.get_fullname().to_owned();
        self.daemon
            .register(service_info)
            .map_err(|e| NetError::Mdns(e.to_string()))?;
        self.registered_fullname = Some(fullname);
        Ok(())
    }

    /// Browse for nearby DirectLink peers until `timeout` elapses.
    pub fn browse_once(&self, timeout: std::time::Duration) -> Result<Vec<DiscoveredPeer>, NetError> {
        let receiver = self
            .daemon
            .browse(MDNS_SERVICE_TYPE)
            .map_err(|e| NetError::Mdns(e.to_string()))?;
        let deadline = std::time::Instant::now() + timeout;
        let mut peers: HashMap<String, DiscoveredPeer> = HashMap::new();

        while let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) {
            if remaining.is_zero() {
                break;
            }
            match receiver.recv_timeout(remaining.min(std::time::Duration::from_millis(100))) {
                Ok(ServiceEvent::ServiceResolved(info)) => {
                    let peer_id = info
                        .get_property_val_str("peer_id")
                        .unwrap_or_else(|| info.get_fullname())
                        .to_owned();
                    let display_name = info
                        .get_property_val_str("name")
                        .unwrap_or(&peer_id)
                        .to_owned();
                    let port = info.get_port();
                    let addresses: Vec<SocketAddr> = info
                        .get_addresses()
                        .iter()
                        .map(|ip| SocketAddr::new(*ip, port))
                        .collect();
                    peers.insert(
                        peer_id.clone(),
                        DiscoveredPeer {
                            peer_id,
                            display_name,
                            addresses,
                        },
                    );
                }
                Ok(_) => {}
                Err(flume_err) => {
                    if flume_err.to_string().contains("disconnected") {
                        break;
                    }
                }
            }
        }
        let _ = self.daemon.stop_browse(MDNS_SERVICE_TYPE);
        Ok(peers.into_values().collect())
    }
}

impl Drop for MdnsDiscovery {
    fn drop(&mut self) {
        if let Some(fullname) = self.registered_fullname.take() {
            let _ = self.daemon.unregister(&fullname);
        }
        let _ = self.daemon.shutdown();
    }
}
