//! Host and client session runtime.
//!
//! `host` serves this PC's screen to paired computers and `client` views another PC. Both report
//! through [`Shared`], which the UI reads.

pub mod client;
mod files;
#[cfg(any(windows, target_os = "macos"))]
pub mod host;

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use directlink_crypto::{extract_and_verify_ed25519_cert, DeviceIdentity, PeerBook, PeerId};
use directlink_net::{discover_lan_hosts, DirectLinkSession, DEFAULT_BEACON_PORT};
use directlink_proto::{Capabilities, ConnectionTicket, MonitorDescriptor, TicketKind, TICKET_VERSION};
use rustls_pki_types::CertificateDer;

use crate::platform::{GpuPicture, THIS_COMPUTER};

pub const DEFAULT_QUIC_PORT: u16 = 44330;
/// Longest wait for the other side during the handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the person at the host has to answer a connection request.
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(30);
/// Host-to-client video stream record: length (4), frame id (4), flags (1). A record of length 0
/// says that `frame id` is the newest frame.
const VIDEO_RECORD_HEADER: usize = 9;
const VIDEO_FLAG_KEYFRAME: u8 = 1;
const MAX_VIDEO_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// `StreamSettings::monitor_id` value that keeps the current monitor.
const KEEP_MONITOR: u8 = u8::MAX;
/// Connection close codes, so that the other side can explain what happened.
const CLOSE_REMOVED: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostState {
    Off,
    Running { addr: SocketAddr, link: String },
    Error(String),
}

/// A computer connected to this PC.
#[derive(Debug, Clone)]
pub struct HostPeer {
    pub conn_id: u64,
    pub peer_id: PeerId,
    pub name: String,
    pub stats: StreamStats,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    Deny,
    Once,
    Always,
}

/// An unknown computer waiting for the person at this PC to decide.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub id: u64,
    pub name: String,
    pub peer_id: PeerId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientState {
    Idle,
    Connecting { name: String, step: String },
    Connected { name: String },
    Failed(String),
}

/// Measured stream numbers. Zero means not measured.
#[derive(Debug, Clone, Default)]
pub struct StreamStats {
    pub fps: f32,
    pub mbps: f32,
    pub rtt_ms: f32,
    pub capture_ms: f32,
    pub encode_ms: f32,
    pub decode_ms: f32,
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub frames: u64,
}

#[derive(Debug)]
pub enum Pixels {
    Bgra(Vec<u8>),
    /// In video memory, on the device given in `ClientOptions::gpu`.
    Gpu(Arc<GpuPicture>),
}

/// Decoded remote picture.
#[derive(Debug)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub pixels: Pixels,
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TransferStatus {
    Preparing,
    Active { progress: f32, mb_per_s: f32 },
    /// Verified by the receiver.
    Done,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Transfer {
    pub id: [u8; 16],
    pub name: String,
    pub incoming: bool,
    pub status: TransferStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NearbyPc {
    pub peer_id: PeerId,
    pub name: String,
    pub addr: SocketAddr,
    pub pairing_active: bool,
}

/// State shown by the UI.
#[derive(Debug)]
pub struct SessionState {
    pub host: HostState,
    pub host_peers: Vec<HostPeer>,
    pub approval: Option<ApprovalRequest>,
    pub host_input_count: u64,
    /// Connection whose user wants to choose files on this PC.
    pub file_request: Option<u64>,
    pub client: ClientState,
    /// Identifies the newest client attempt. Older ones may no longer write here.
    client_generation: u64,
    pub client_stats: StreamStats,
    pub client_caps: Capabilities,
    pub monitors: Vec<MonitorDescriptor>,
    pub active_monitor: u8,
    /// Shape of the remote pointer (see `host::cursor_shape`) and whether it is visible.
    pub remote_cursor: (u8, bool),
    pub frame: Option<Arc<DecodedFrame>>,
    pub transfers: Vec<Transfer>,
    pub nearby: Vec<NearbyPc>,
}

impl SessionState {
    pub fn transfer_mut(&mut self, id: &[u8; 16]) -> Option<&mut Transfer> {
        self.transfers.iter_mut().find(|t| &t.id == id)
    }

    fn add_transfer(&mut self, t: Transfer) {
        self.transfers.push(t);
        if self.transfers.len() > 50 {
            self.transfers.remove(0);
        }
    }
}

type Wake = Box<dyn Fn() + Send + Sync>;

/// State shared between the session tasks and the UI.
pub struct Shared {
    state: Mutex<SessionState>,
    wake: OnceLock<Wake>,
    pub drop_dir: PathBuf,
}

impl Shared {
    pub fn new(drop_dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(SessionState {
                host: HostState::Off,
                host_peers: Vec::new(),
                approval: None,
                host_input_count: 0,
                file_request: None,
                client: ClientState::Idle,
                client_generation: 0,
                client_stats: StreamStats::default(),
                client_caps: Capabilities::NONE,
                monitors: Vec::new(),
                active_monitor: 0,
                remote_cursor: (0, true),
                frame: None,
                transfers: Vec::new(),
                nearby: Vec::new(),
            }),
            wake: OnceLock::new(),
            drop_dir,
        })
    }

    /// Called after every change, from any thread.
    pub fn set_wake(&self, f: impl Fn() + Send + Sync + 'static) {
        let _ = self.wake.set(Box::new(f));
    }

    pub fn lock(&self) -> MutexGuard<'_, SessionState> {
        // A panic elsewhere cannot leave this plain data in a broken state.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Change the state and wake the UI.
    pub fn update<R>(&self, f: impl FnOnce(&mut SessionState) -> R) -> R {
        let r = f(&mut self.lock());
        if let Some(wake) = self.wake.get() {
            wake();
        }
        r
    }

    /// Like `update`, but does nothing when a newer client attempt has started.
    fn update_client(&self, generation: u64, f: impl FnOnce(&mut SessionState)) {
        self.update(|s| {
            if s.client_generation == generation {
                f(s);
            }
        });
    }
}

/// Folder for settings, identity and known computers.
#[cfg(target_os = "macos")]
pub fn config_dir() -> PathBuf {
    home_dir().join("Library/Application Support/DirectLink")
}

/// Folder for received files.
#[cfg(target_os = "macos")]
pub fn default_drop_dir() -> PathBuf {
    home_dir().join("Downloads/DirectLink")
}

/// Never a temporary folder: losing the identity would lose every pairing.
#[cfg(target_os = "macos")]
fn home_dir() -> PathBuf {
    std::env::home_dir().filter(|p| p.is_absolute()).expect("the user has a home folder")
}

/// Folder for settings, identity and known computers.
#[cfg(not(target_os = "macos"))]
pub fn config_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(|p| PathBuf::from(p).join("DirectLink"))
        .unwrap_or_else(|| std::env::temp_dir().join("DirectLink"))
}

pub fn default_peer_book_path() -> PathBuf {
    config_dir().join("peerbook.json")
}

/// Folder for received files.
#[cfg(not(target_os = "macos"))]
pub fn default_drop_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(|p| PathBuf::from(p).join("Downloads").join("DirectLink"))
        .unwrap_or_else(|| std::env::temp_dir().join("DirectLinkDownloads"))
}

/// Load this PC's identity, creating it on first run. Fails rather than using a temporary one:
/// with a different identity, every paired computer would turn this PC away.
pub fn load_identity() -> Result<DeviceIdentity, String> {
    let path = config_dir().join("identity.dlid");
    DeviceIdentity::load_or_generate(&path)
        .map_err(|e| format!("Could not read this {THIS_COMPUTER}'s identity from {}: {e}", path.display()))
}

/// Load the known computers. An unreadable file is kept under another name, because the next save
/// would overwrite it.
pub fn load_peer_book(path: &Path) -> PeerBook {
    PeerBook::load_from_file(path).unwrap_or_else(|_| {
        let _ = std::fs::rename(path, path.with_extension("unreadable.json"));
        PeerBook::new()
    })
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn is_local_lan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unicast_link_local()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

/// This PC's address on the network it reaches the internet through. Sends nothing.
pub fn detect_local_lan_ip() -> IpAddr {
    UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("8.8.8.8:80")?;
            s.local_addr()
        })
        .map(|a| a.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
}

/// Connection link (`dl1://...`) for this PC, valid for a day.
pub fn make_link(identity: &DeviceIdentity, port: u16) -> Result<String, String> {
    ConnectionTicket {
        version: TICKET_VERSION,
        kind: TicketKind::Offer,
        peer_id: *identity.peer_id().as_bytes(),
        public_key: identity.public_key_bytes(),
        rendezvous_nonce: rand::random(),
        endpoints: vec![SocketAddr::new(detect_local_lan_ip(), port)],
        relay_hint: None,
        guest_token: None,
        expires_at_unix: unix_now() + 24 * 60 * 60,
    }
    .encode_uri()
    .map_err(|e| e.to_string())
}

/// Where a typed address leads.
#[derive(Debug, PartialEq, Eq)]
enum Address {
    Fixed(Vec<SocketAddr>, Option<PeerId>),
    /// Needs a name lookup.
    Host(String),
}

/// Parse an IP, `IP:port`, host name or `dl1://` link.
fn parse_address(input: &str) -> Result<Address, String> {
    let text = input.trim();
    if text.to_ascii_lowercase().starts_with("dl1://") {
        let ticket = ConnectionTicket::decode_uri(text)
            .map_err(|_| "That link is incomplete or damaged. Copy it again.".to_owned())?;
        if ticket.expires_at_unix < unix_now() {
            return Err("That link has expired. Copy a new one on the other PC.".into());
        }
        if ticket.endpoints.is_empty() {
            return Err("That link has no address in it.".into());
        }
        return Ok(Address::Fixed(ticket.endpoints, Some(PeerId(ticket.peer_id))));
    }
    if let Ok(addr) = text.parse::<SocketAddr>() {
        return Ok(Address::Fixed(vec![addr], None));
    }
    if let Ok(ip) = text.parse::<IpAddr>() {
        return Ok(Address::Fixed(vec![SocketAddr::new(ip, DEFAULT_QUIC_PORT)], None));
    }
    let (host, port) = match text.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok()),
        None => (text, Some(DEFAULT_QUIC_PORT)),
    };
    let valid = !host.is_empty()
        && host.chars().all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_'));
    match port {
        Some(port) if valid => Ok(Address::Host(format!("{host}:{port}"))),
        _ => Err(format!("\"{text}\" is not an address or a DirectLink link.")),
    }
}

/// The remote peer's verified key from the TLS handshake.
fn remote_identity(session: &DirectLinkSession) -> Option<([u8; 32], PeerId)> {
    let certs = session
        .inner()
        .peer_identity()?
        .downcast::<Vec<CertificateDer<'static>>>()
        .ok()?;
    extract_and_verify_ed25519_cert(certs.first()?).ok()
}

/// Remote names are shown in the UI, so keep them short and printable.
pub fn clean_name(name: &str) -> String {
    let s: String = name.chars().filter(|c| !c.is_control()).take(40).collect();
    let s = s.trim();
    if s.is_empty() { "Unnamed PC".into() } else { s.into() }
}

fn active_status(done: u64, total: u64, started: Instant) -> TransferStatus {
    TransferStatus::Active {
        progress: done as f32 / total.max(1) as f32,
        mb_per_s: done as f32 / 1e6 / started.elapsed().as_secs_f32().max(0.001),
    }
}

/// Frames and bytes per second, reported about twice a second.
struct RateMeter {
    since: Instant,
    frames: u32,
    bytes: usize,
}

impl Default for RateMeter {
    fn default() -> Self {
        Self { since: Instant::now(), frames: 0, bytes: 0 }
    }
}

impl RateMeter {
    fn add(&mut self, bytes: usize) -> Option<(f32, f32)> {
        self.frames += 1;
        self.bytes += bytes;
        let secs = self.since.elapsed().as_secs_f32();
        if secs < 0.5 {
            return None;
        }
        let out = (self.frames as f32 / secs, self.bytes as f32 * 8.0 / secs / 1e6);
        *self = Self::default();
        Some(out)
    }
}

/// Keep the list of computers on this network current while the launcher is visible.
pub async fn scan_network(shared: Arc<Shared>, me: PeerId, enabled: Arc<AtomicBool>) {
    // A computer stays listed through a few lost replies, so that the list does not flicker.
    let mut seen: Vec<(NearbyPc, Instant)> = Vec::new();
    let mut tick = tokio::time::interval(Duration::from_secs(3));
    loop {
        tick.tick().await;
        if !enabled.load(Ordering::Relaxed) {
            continue;
        }
        let hosts = discover_lan_hosts(DEFAULT_BEACON_PORT, Duration::from_millis(400))
            .await
            .unwrap_or_default();
        let now = Instant::now();
        for h in hosts.into_iter().filter(|h| PeerId(h.peer_id) != me) {
            let pc = NearbyPc {
                peer_id: PeerId(h.peer_id),
                name: clean_name(&h.device_name),
                addr: h.addr,
                pairing_active: h.pairing_active,
            };
            match seen.iter_mut().find(|(p, _)| p.peer_id == pc.peer_id) {
                Some(entry) => *entry = (pc, now),
                None => seen.push((pc, now)),
            }
        }
        seen.retain(|(_, at)| now.duration_since(*at) < Duration::from_secs(10));
        seen.sort_by(|a, b| a.0.name.cmp(&b.0.name));
        let list: Vec<NearbyPc> = seen.iter().map(|(p, _)| p.clone()).collect();
        if shared.lock().nearby != list {
            shared.update(|s| s.nearby = list);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_addresses() {
        let fixed = |s: &str| Address::Fixed(vec![s.parse().expect("addr")], None);
        assert_eq!(parse_address(" 10.0.0.5 "), Ok(fixed("10.0.0.5:44330")));
        assert_eq!(parse_address("10.0.0.5:9000"), Ok(fixed("10.0.0.5:9000")));
        assert_eq!(parse_address("desk.local"), Ok(Address::Host("desk.local:44330".into())));
        assert_eq!(parse_address("desk:9000"), Ok(Address::Host("desk:9000".into())));
        for bad in ["", "my desk", "desk:port", "dl1://XYZ"] {
            assert!(parse_address(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn link_round_trips_and_pins_the_host() {
        let id = DeviceIdentity::generate();
        let link = make_link(&id, 1234).expect("link");
        let Ok(Address::Fixed(addrs, peer)) = parse_address(&link) else {
            panic!("not parsed");
        };
        assert_eq!((addrs[0].port(), peer), (1234, Some(id.peer_id())));
    }
}
