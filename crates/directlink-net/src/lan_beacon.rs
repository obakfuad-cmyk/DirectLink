//! LAN discovery over a small UDP probe/reply exchange.
//!
//! Lets a client find the PC that is currently showing a pairing code, and reconnect to saved
//! computers after DHCP hands them a new address. Replies never contain anything derived from
//! the pairing code: a hash of six digits can be reversed instantly.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::sync::oneshot;

use crate::error::NetError;

/// Default UDP port for instant DirectLink LAN beacon probes.
pub const DEFAULT_BEACON_PORT: u16 = 44332;
const PROBE_MAGIC: &[u8; 7] = b"DLDISC2";
const REPLY_MAGIC: &[u8; 7] = b"DLRESP2";


/// Wire payload returned by a hosting PC when probed on the LAN.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanBeaconReply {
    pub peer_id: [u8; 16],
    pub device_name: String,
    pub quic_port: u16,
    pub pairing_active: bool,
}

/// Discovered host entry combining sender IP with its advertised QUIC port & metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredLanHost {
    pub peer_id: [u8; 16],
    pub device_name: String,
    pub addr: SocketAddr,
    pub pairing_active: bool,
}

/// Dynamic metadata published by a running `BeaconResponder`.
#[derive(Debug, Clone)]
pub struct BeaconState {
    pub peer_id: [u8; 16],
    pub device_name: String,
    pub quic_port: u16,
    pub pairing_active: bool,
}

/// Background LAN UDP beacon responder bound on `0.0.0.0:<beacon_port>`.
pub struct BeaconResponder {
    beacon_port: u16,
    state: Arc<RwLock<BeaconState>>,
    stop_tx: Option<oneshot::Sender<()>>,
}

impl BeaconResponder {
    pub fn beacon_port(&self) -> u16 {
        self.beacon_port
    }

    pub fn set_pairing_active(&self, active: bool) {
        if let Ok(mut s) = self.state.write() {
            s.pairing_active = active;
        }
    }

    pub fn set_quic_port(&self, port: u16) {
        if let Ok(mut s) = self.state.write() {
            s.quic_port = port;
        }
    }

    pub async fn spawn(
        bind_addr: SocketAddr,
        initial_state: BeaconState,
    ) -> Result<Self, NetError> {
        let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        let _ = sock.set_broadcast(true);
        sock.set_nonblocking(true)?;
        sock.bind(&bind_addr.into())?;
        let std_sock: std::net::UdpSocket = sock.into();
        let udp = UdpSocket::from_std(std_sock)?;
        let actual_port = udp.local_addr()?.port();

        let state = Arc::new(RwLock::new(initial_state));
        let st_task = Arc::clone(&state);
        let (stop_tx, mut stop_rx) = oneshot::channel();

        tokio::spawn(async move {
            let mut buf = [0u8; 256];
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    res = udp.recv_from(&mut buf) => {
                        let Ok((n, from)) = res else { continue };
                        if n < PROBE_MAGIC.len() || &buf[..PROBE_MAGIC.len()] != PROBE_MAGIC {
                            continue;
                        }
                        let reply = {
                            let Ok(s) = st_task.read() else { continue };
                            LanBeaconReply {
                                peer_id: s.peer_id,
                                device_name: s.device_name.clone(),
                                quic_port: s.quic_port,
                                pairing_active: s.pairing_active,

                            }
                        };
                        if let Ok(payload) = postcard::to_allocvec(&reply) {
                            let mut pkt = Vec::with_capacity(REPLY_MAGIC.len() + payload.len());
                            pkt.extend_from_slice(REPLY_MAGIC);
                            pkt.extend_from_slice(&payload);
                            let _ = udp.send_to(&pkt, from).await;
                        }
                    }
                }
            }
        });

        Ok(Self {
            beacon_port: actual_port,
            state,
            stop_tx: Some(stop_tx),
        })
    }

    pub fn stop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for BeaconResponder {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Broadcast a LAN discovery probe on `beacon_port` (plus loopback) and return all responding hosts.
pub async fn discover_lan_hosts(
    beacon_port: u16,
    timeout: Duration,
) -> Result<Vec<DiscoveredLanHost>, NetError> {
    let udp = UdpSocket::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))).await?;
    udp.set_broadcast(true)?;

    for ip in probe_targets() {
        let target = SocketAddr::V4(SocketAddrV4::new(ip, beacon_port));
        let _ = udp.send_to(PROBE_MAGIC, target).await;
    }

    let mut hosts: HashMap<[u8; 16], DiscoveredLanHost> = HashMap::new();
    let mut buf = [0u8; 1024];
    let deadline = tokio::time::Instant::now() + timeout;

    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, udp.recv_from(&mut buf)).await {
            Ok(Ok((n, from))) => {
                if n <= REPLY_MAGIC.len() || &buf[..REPLY_MAGIC.len()] != REPLY_MAGIC {
                    continue;
                }
                if let Ok(reply) = postcard::from_bytes::<LanBeaconReply>(&buf[REPLY_MAGIC.len()..n]) {
                    let entry = DiscoveredLanHost {
                        peer_id: reply.peer_id,
                        device_name: reply.device_name,
                        addr: SocketAddr::new(IpAddr::from(from.ip()), reply.quic_port),
                        pairing_active: reply.pairing_active,
                    };
                    // Prefer non-loopback LAN address when both reply from the same machine.
                    let replace = match hosts.get(&reply.peer_id) {
                        None => true,
                        Some(existing) => existing.addr.ip().is_loopback() && !entry.addr.ip().is_loopback(),
                    };
                    if replace {
                        hosts.insert(reply.peer_id, entry);
                    }
                }
            }
            // Windows reports an ICMP "port unreachable" (e.g. no host on loopback) as a receive
            // error on the next read. It says nothing about the other hosts, so keep listening.
            Ok(Err(_)) => tokio::time::sleep(Duration::from_millis(1)).await,
            Err(_) => break,
        }
    }

    let mut found: Vec<_> = hosts.into_values().collect();
    found.sort_by(|a, b| a.device_name.cmp(&b.device_name).then(a.peer_id.cmp(&b.peer_id)));
    Ok(found)
}

/// Every IPv4 address worth probing: the limited broadcast, loopback, and the directed broadcast
/// of each interface. The limited broadcast alone leaves through a single adapter, which is often
/// a VPN or Hyper-V one.
fn probe_targets() -> Vec<Ipv4Addr> {
    let mut targets = vec![Ipv4Addr::BROADCAST, Ipv4Addr::LOCALHOST];
    for iface in if_addrs::get_if_addrs().unwrap_or_default() {
        if let if_addrs::IfAddr::V4(v4) = iface.addr {
            if v4.ip.is_loopback() {
                continue;
            }
            let directed = Ipv4Addr::from(u32::from(v4.ip) | !u32::from(v4.netmask));
            if !targets.contains(&directed) {
                targets.push(directed);
            }
        }
    }
    targets
}

/// Hosts on the LAN that are currently showing a pairing code.
pub async fn hosts_in_pairing_mode(
    beacon_port: u16,
    timeout: Duration,
) -> Result<Vec<DiscoveredLanHost>, NetError> {
    let mut hosts = discover_lan_hosts(beacon_port, timeout).await?;
    hosts.retain(|h| h.pairing_active);
    Ok(hosts)
}

/// Find a specific saved peer on the LAN by its `PeerId` (for 1-click unattended reconnects
/// even after DHCP assigns the Host a brand-new IP address).
pub async fn resolve_peer_on_lan(
    peer_id: [u8; 16],
    beacon_port: u16,
    timeout: Duration,
) -> Result<Option<DiscoveredLanHost>, NetError> {
    let hosts = discover_lan_hosts(beacon_port, timeout).await?;
    Ok(hosts.into_iter().find(|h| h.peer_id == peer_id))
}
