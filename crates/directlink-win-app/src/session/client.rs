//! Connects to another PC and shows its screen.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use directlink_core::{FrameSequencer, InputSender};
use directlink_crypto::{DeviceIdentity, PairingExchange, PeerBook, PeerId, PeerRecord, TrustPolicy};
use directlink_fec::FrameReassembler;
use directlink_files::{hash_file_merkle, CHUNK_SIZE_BYTES};
use directlink_net::{
    hosts_in_pairing_mode, make_quic_client_config, resolve_peer_on_lan, DirectLinkEndpoint,
    DirectLinkSession,
};
use directlink_proto::{
    Capabilities, ControlMessage, Datagram, FileManifestEntry, InputEvent, P0InputDatagram,
    P2FeedbackDatagram, P4ChunkHeader, VideoShardFlags, MAX_CLIPBOARD_TEXT_BYTES, PROTOCOL_VERSION,
};
use directlink_win_audio::AudioPlayer;
use directlink_win_codec::{DecodedPicture, UnifiedVideoDecoder, DLHW_CODEC_HEVC};
use directlink_win_gpu::D3d11DeviceManager;
use directlink_win_shell::ClipboardSync;
use smallvec::smallvec;
use tokio::io::AsyncReadExt;
use tokio::sync::{mpsc, oneshot};

use super::host::{active_status, RateMeter};
use super::*;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
/// Attempts to get a dropped connection back.
const RECONNECT_TRIES: u32 = 5;

/// What to connect to.
#[derive(Debug, Clone)]
pub enum Target {
    /// A computer in the peer book.
    Saved(PeerId),
    /// Typed address or link.
    Address(String),
    /// First contact using the code shown on the other PC. Without an address, the local network
    /// is searched.
    Pair { pin: String, address: Option<String> },
}

/// Picture limits sent to the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamPrefs {
    pub max_width: u16,
    pub max_height: u16,
    pub max_bitrate_mbps: u16,
}

#[derive(Clone)]
pub struct ClientOptions {
    pub identity: DeviceIdentity,
    pub peer_book: Arc<RwLock<PeerBook>>,
    pub peer_book_path: PathBuf,
    pub beacon_port: u16,
    pub device_name: String,
    pub prefs: StreamPrefs,
    pub play_audio: bool,
    pub sync_clipboard: bool,
    /// Use this PC's speakers and clipboard. Off in tests.
    pub use_devices: bool,
    /// GPU to decode on, if any. Pictures stay in its memory, so it must be the one that shows them.
    pub gpu: Option<D3d11DeviceManager>,
}

enum Command {
    Input(Vec<InputEvent>),
    ReleaseInput,
    Control(ControlMessage),
    File(PathBuf),
}

/// Running connection. Disconnects when dropped.
pub struct ClientHandle {
    cmd_tx: mpsc::UnboundedSender<Command>,
    toggles: Arc<Toggles>,
    shared: Arc<Shared>,
    generation: u64,
    stop_tx: Option<oneshot::Sender<()>>,
}

struct Toggles {
    audio: AtomicBool,
    clipboard: AtomicBool,
}

impl ClientHandle {
    pub fn send_input(&self, events: Vec<InputEvent>) {
        let _ = self.cmd_tx.send(Command::Input(events));
    }

    /// Let go of everything held, for example when the window loses focus.
    pub fn release_input(&self) {
        let _ = self.cmd_tx.send(Command::ReleaseInput);
    }

    pub fn send_file(&self, path: PathBuf) {
        let _ = self.cmd_tx.send(Command::File(path));
    }

    /// Change picture limits, and the monitor if given.
    pub fn set_stream(&self, prefs: StreamPrefs, monitor: Option<u8>) {
        if let Some(m) = monitor {
            self.shared.update_client(self.generation, |s| s.active_monitor = m);
        }
        let _ = self.cmd_tx.send(Command::Control(settings_message(prefs, monitor)));
    }

    pub fn set_audio(&self, on: bool) {
        self.toggles.audio.store(on, Ordering::Relaxed);
    }

    pub fn set_clipboard(&self, on: bool) {
        self.toggles.clipboard.store(on, Ordering::Relaxed);
    }

    /// Disconnect, or give up connecting.
    pub fn stop(&mut self) {
        let Some(tx) = self.stop_tx.take() else { return };
        let _ = tx.send(());
        self.shared.update_client(self.generation, |s| {
            s.client_generation += 1; // the ending task must not write any more
            s.client = ClientState::Idle;
            s.frame = None;
            fail_open_transfers(s);
        });
    }
}

impl Drop for ClientHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn settings_message(prefs: StreamPrefs, monitor: Option<u8>) -> ControlMessage {
    ControlMessage::StreamSettings {
        monitor_id: monitor.unwrap_or(KEEP_MONITOR),
        max_width: prefs.max_width,
        max_height: prefs.max_height,
        quality: 92,
        max_bitrate_mbps: prefs.max_bitrate_mbps,
        request_keyframe: true,
    }
}

fn fail_open_transfers(s: &mut SessionState) {
    for t in s.transfers.iter_mut().filter(|t| !t.incoming) {
        if matches!(t.status, TransferStatus::Preparing | TransferStatus::Active { .. }) {
            t.status = TransferStatus::Failed("Disconnected.".into());
        }
    }
}

struct Ctx {
    opts: ClientOptions,
    shared: Arc<Shared>,
    generation: u64,
    toggles: Arc<Toggles>,
}

impl Ctx {
    fn step(&self, name: &str, step: &str) {
        self.shared.update_client(self.generation, |s| {
            s.client = ClientState::Connecting { name: name.into(), step: step.into() };
        });
    }
}

pub fn start_client(
    rt: &tokio::runtime::Handle,
    shared: Arc<Shared>,
    opts: ClientOptions,
    target: Target,
) -> ClientHandle {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let generation = shared.update(|s| {
        s.client_generation += 1;
        s.client = ClientState::Connecting { name: String::new(), step: "Connecting…".into() };
        s.client_stats = StreamStats::default();
        s.client_caps = Capabilities::NONE;
        s.monitors.clear();
        s.frame = None;
        s.client_generation
    });
    let toggles = Arc::new(Toggles {
        audio: AtomicBool::new(opts.play_audio),
        clipboard: AtomicBool::new(opts.sync_clipboard),
    });
    let ctx = Ctx {
        opts,
        shared: Arc::clone(&shared),
        generation,
        toggles: Arc::clone(&toggles),
    };
    rt.spawn(async move {
        let endpoint = match DirectLinkEndpoint::bind(SocketAddr::from(([0, 0, 0, 0], 0)), None) {
            Ok(e) => e,
            Err(e) => {
                ctx.shared.update_client(generation, |s| s.client = ClientState::Failed(e.to_string()));
                return;
            }
        };
        tokio::select! {
            _ = stop_rx => {}
            message = run(&ctx, &endpoint, target, &mut cmd_rx) => {
                ctx.shared.update_client(generation, |s| {
                    s.client = ClientState::Failed(message);
                    s.frame = None;
                    fail_open_transfers(s);
                });
            }
        }
        endpoint.close();
        let _ = tokio::time::timeout(Duration::from_millis(300), endpoint.inner().wait_idle()).await;
    });
    ClientHandle {
        cmd_tx,
        toggles,
        shared,
        generation,
        stop_tx: Some(stop_tx),
    }
}

/// Connect and stay connected. Returns why it ended.
async fn run(
    ctx: &Ctx,
    endpoint: &DirectLinkEndpoint,
    mut target: Target,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> String {
    let mut retries_left = 0;
    let mut name = String::new();
    loop {
        let link = match connect(ctx, endpoint, &target).await {
            Ok(link) => link,
            Err(e) if retries_left == 0 => return e,
            Err(_) => {
                retries_left -= 1;
                ctx.step(&name, "Connection lost. Reconnecting…");
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        name.clone_from(&link.host_name);
        // The code is used up. From here on the peer book knows the host.
        target = Target::Saved(link.host_id);
        retries_left = RECONNECT_TRIES;
        match stream(ctx, link, commands).await {
            quinn::ConnectionError::ApplicationClosed(c) => {
                return if c.error_code == CLOSE_REMOVED.into() {
                    format!("{name} ended the session.")
                } else {
                    format!("{name} stopped sharing.")
                };
            }
            _ => ctx.step(&name, "Connection lost. Reconnecting…"),
        }
    }
}

struct Link {
    session: DirectLinkSession,
    ctrl_tx: quinn::SendStream,
    ctrl_rx: quinn::RecvStream,
    host_name: String,
    host_id: PeerId,
}

async fn connect(ctx: &Ctx, endpoint: &DirectLinkEndpoint, target: &Target) -> Result<Link, String> {
    let (addrs, expected, label) = resolve(ctx, target).await?;
    ctx.step(&label, "Connecting…");
    let policy = expected.map_or(TrustPolicy::PeerBookOrTofu, TrustPolicy::Pinned);
    let tls = make_quic_client_config(&ctx.opts.identity, Arc::clone(&ctx.opts.peer_book), policy)
        .map_err(|e| e.to_string())?;
    let mut found = None;
    for addr in addrs {
        let attempt = endpoint.connect(addr, tls.clone());
        if let Ok(Ok(session)) = tokio::time::timeout(CONNECT_TIMEOUT, attempt).await {
            found = Some((session, addr));
            break;
        }
    }
    let (session, addr) = found.ok_or_else(|| {
        let who = if label.is_empty() { "That PC" } else { &label };
        format!("{who} did not answer. Check that it is on and sharing in DirectLink.")
    })?;
    let (key, host_id) =
        remote_identity(&session).ok_or("The other PC's identity could not be verified.")?;
    let (mut ctrl_tx, mut ctrl_rx) =
        session.open_control_stream().await.map_err(|e| e.to_string())?;

    let (host_name, secret) = match target {
        Target::Pair { pin, .. } => {
            let (name, secret) = pair(ctx, &mut ctrl_tx, &mut ctrl_rx, pin, &key).await?;
            (name, Some(secret))
        }
        _ => (hello(ctx, &label, &mut ctrl_tx, &mut ctrl_rx).await?, None),
    };
    let host_name = clean_name(&host_name);
    remember_host(ctx, key, host_id, &host_name, secret, addr);
    Ok(Link { session, ctrl_tx, ctrl_rx, host_name, host_id })
}

/// Addresses to try, the identity to expect, and a name to show.
async fn resolve(
    ctx: &Ctx,
    target: &Target,
) -> Result<(Vec<SocketAddr>, Option<PeerId>, String), String> {
    let port = ctx.opts.beacon_port;
    match target {
        Target::Saved(id) => {
            let record = ctx
                .opts
                .peer_book
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(*id)
                .cloned();
            let (label, known) = record.map(|r| (r.label, r.last_endpoints)).unwrap_or_default();
            ctx.step(&label, "Looking for the computer…");
            // Ask the network first, because the address may have changed.
            let live = resolve_peer_on_lan(*id.as_bytes(), port, Duration::from_millis(400)).await;
            let mut addrs: Vec<SocketAddr> = live.ok().flatten().map(|h| h.addr).into_iter().collect();
            addrs.extend(known.into_iter().filter(|a| !addrs.contains(a)).collect::<Vec<_>>());
            if addrs.is_empty() {
                return Err(format!("{label} was not found on this network."));
            }
            Ok((addrs, Some(*id), label))
        }
        Target::Address(text) | Target::Pair { address: Some(text), .. } => {
            match parse_address(text)? {
                Address::Fixed(addrs, id) => Ok((addrs, id, String::new())),
                Address::Host(name) => {
                    let found: Vec<_> = tokio::net::lookup_host(&name)
                        .await
                        .map_err(|_| format!("No computer named \"{text}\" was found."))?
                        .filter(SocketAddr::is_ipv4)
                        .collect();
                    Ok((found, None, text.clone()))
                }
            }
        }
        Target::Pair { address: None, .. } => {
            ctx.step("", "Looking for the computer…");
            let hosts = hosts_in_pairing_mode(port, Duration::from_millis(800))
                .await
                .unwrap_or_default();
            match hosts.as_slice() {
                [one] => Ok((vec![one.addr], Some(PeerId(one.peer_id)), one.device_name.clone())),
                [] => Err("No PC on this network is showing a code. Show one on the other PC, or enter its address.".into()),
                _ => Err("More than one PC is showing a code. Pick yours under Nearby.".into()),
            }
        }
    }
}

async fn recv(rx: &mut quinn::RecvStream, wait: Duration) -> Result<ControlMessage, String> {
    match tokio::time::timeout(wait, DirectLinkSession::recv_control(rx)).await {
        Ok(Ok(msg)) => Ok(msg),
        // An older version drops the connection on messages it cannot read.
        Ok(Err(_)) => Err("The other PC closed the connection. Check that both run the same version of DirectLink.".into()),
        Err(_) => Err("The other PC stopped answering.".into()),
    }
}

async fn pair(
    ctx: &Ctx,
    tx: &mut quinn::SendStream,
    rx: &mut quinn::RecvStream,
    pin: &str,
    host_key: &[u8; 32],
) -> Result<(String, [u8; 32]), String> {
    let (exchange, pake) =
        PairingExchange::client(pin, &ctx.opts.identity.public_key_bytes(), host_key);
    let start = ControlMessage::PairStart {
        pake,
        client_name: ctx.opts.device_name.clone(),
        request_unattended: true,
    };
    DirectLinkSession::send_control(tx, &start).await.map_err(|e| e.to_string())?;
    let pake = match recv(rx, HANDSHAKE_TIMEOUT).await? {
        ControlMessage::PairChallenge { pake } => pake,
        ControlMessage::PairAck { reason, .. } => return Err(reason),
        _ => return Err("The other PC sent an unexpected reply.".into()),
    };
    let keys = exchange.finish(&pake).map_err(|e| e.to_string())?;
    let confirm = ControlMessage::PairConfirm { confirm: keys.client_confirm() };
    DirectLinkSession::send_control(tx, &confirm).await.map_err(|e| e.to_string())?;
    match recv(rx, HANDSHAKE_TIMEOUT).await? {
        ControlMessage::PairAck { accepted: true, host_name, confirm, .. } => {
            // Proves that the host knows the code too, so this is not an impostor.
            if keys.verify_host(&confirm) {
                Ok((host_name, keys.rendezvous_secret))
            } else {
                Err("The other PC could not prove that it knows the code. Not connected.".into())
            }
        }
        ControlMessage::PairAck { reason, .. } => Err(reason),
        _ => Err("The other PC sent an unexpected reply.".into()),
    }
}

async fn hello(
    ctx: &Ctx,
    label: &str,
    tx: &mut quinn::SendStream,
    rx: &mut quinn::RecvStream,
) -> Result<String, String> {
    let msg = ControlMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
        peer_id: *ctx.opts.identity.peer_id().as_bytes(),
        client_name: ctx.opts.device_name.clone(),
        guest_token: None,
        supports_hdr: false,
        supports_yuv444: false,
        supported_codecs: vec!["H264".into(), "DLV2".into()],
    };
    DirectLinkSession::send_control(tx, &msg).await.map_err(|e| e.to_string())?;
    let mut wait = HANDSHAKE_TIMEOUT;
    loop {
        match recv(rx, wait).await? {
            ControlMessage::ApprovalPending => {
                ctx.step(label, "Waiting for someone to accept on the other PC…");
                wait = APPROVAL_TIMEOUT + Duration::from_secs(5);
            }
            ControlMessage::HelloAck { accepted: true, host_name, granted_capabilities, .. } => {
                ctx.shared.update_client(ctx.generation, |s| s.client_caps = granted_capabilities);
                return Ok(host_name);
            }
            ControlMessage::HelloAck { reason, .. } => return Err(reason),
            _ => return Err("The other PC sent an unexpected reply.".into()),
        }
    }
}

/// Save the host under "Computers". This does not let the host connect to this PC.
fn remember_host(
    ctx: &Ctx,
    key: [u8; 32],
    id: PeerId,
    name: &str,
    secret: Option<[u8; 32]>,
    addr: SocketAddr,
) {
    let mut book = ctx.opts.peer_book.write().unwrap_or_else(|e| e.into_inner());
    let mut rec = book.get(id).cloned().unwrap_or(PeerRecord {
        peer_id: *id.as_bytes(),
        public_key: key,
        label: String::new(),
        trusted: false,
        unattended_allowed: false,
        shared_rendezvous_secret: None,
        last_seen_unix: 0,
        default_capabilities: Capabilities::TRUSTED_FULL,
        outbound: true,
        last_mac: None,
        last_endpoints: Vec::new(),
    });
    rec.label = name.to_owned();
    rec.outbound = true;
    rec.shared_rendezvous_secret = secret.or(rec.shared_rendezvous_secret);
    rec.last_seen_unix = unix_now();
    rec.last_endpoints = vec![addr];
    book.upsert(rec);
    let _ = book.save_to_file(&ctx.opts.peer_book_path);
}

enum VideoInput {
    Frame { id: u32, keyframe: bool, data: Bytes },
    /// The host's newest frame so far.
    Latest(u32),
}

/// Run one connection until it closes.
async fn stream(
    ctx: &Ctx,
    link: Link,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> quinn::ConnectionError {
    let Link { session, mut ctrl_tx, ctrl_rx, host_name, .. } = link;
    ctx.shared.update_client(ctx.generation, |s| {
        s.client = ClientState::Connected { name: host_name };
        s.client_stats = StreamStats::default();
    });
    let _ = DirectLinkSession::send_control(&mut ctrl_tx, &settings_message(ctx.opts.prefs, None)).await;

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<ControlMessage>();
    let clipboard = ctx.opts.use_devices.then(|| {
        let (tx, toggles) = (out_tx.clone(), Arc::clone(&ctx.toggles));
        ClipboardSync::start(MAX_CLIPBOARD_TEXT_BYTES, move |text| {
            if toggles.clipboard.load(Ordering::Relaxed) {
                let _ = tx.send(ControlMessage::ClipboardText { text });
            }
        })
        .ok()
    });

    // Decoding takes milliseconds of CPU time, so it gets its own thread. The thread ends when the
    // senders below are dropped.
    let (video_tx, video_rx) = std_mpsc::channel();
    let decoder = (Arc::clone(&ctx.shared), ctx.generation, session.clone());
    let gpu = ctx.opts.gpu.clone();
    let _ = std::thread::Builder::new()
        .name("dl-decode".into())
        .spawn(move || decode_loop(&decoder.0, decoder.1, &decoder.2, &video_rx, gpu));

    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(read_control(
        ctrl_rx,
        Arc::clone(&ctx.shared),
        ctx.generation,
        Arc::clone(&ctx.toggles),
        clipboard.flatten(),
    ));
    tasks.spawn(read_video_stream(session.clone(), video_tx.clone()));
    tasks.spawn(read_datagrams(
        session.clone(),
        Arc::clone(&ctx.shared),
        ctx.generation,
        Arc::clone(&ctx.toggles),
        ctx.opts.use_devices,
        video_tx,
    ));
    let (file_tx, file_rx) = mpsc::unbounded_channel();
    tasks.spawn(send_files(session.clone(), Arc::clone(&ctx.shared), out_tx.clone(), file_rx));
    tasks.spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if DirectLinkSession::send_control(&mut ctrl_tx, &msg).await.is_err() {
                break;
            }
        }
    });

    let mut input = InputSender::new();
    let mut tick = tokio::time::interval(Duration::from_millis(8));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let send = |list: Vec<P0InputDatagram>| {
        for d in list {
            let _ = session.send_p0_input(d);
        }
    };
    // Dropping `tasks` on return, or when the caller cancels, aborts all of them.
    loop {
        tokio::select! {
            biased;
            reason = session.inner().closed() => return reason,
            Some(cmd) = commands.recv() => match cmd {
                Command::Input(events) => {
                    send(input.push(events, Instant::now(), session.now_us()));
                }
                Command::ReleaseInput => {
                    let events = input.release_events();
                    send(input.push(events, Instant::now(), session.now_us()));
                }
                Command::Control(msg) => {
                    let _ = out_tx.send(msg);
                }
                Command::File(path) => {
                    let _ = file_tx.send(path);
                }
            },
            _ = tick.tick() => send(input.poll(Instant::now(), session.now_us()).into_iter().collect()),
        }
    }
}

async fn read_control(
    mut rx: quinn::RecvStream,
    shared: Arc<Shared>,
    generation: u64,
    toggles: Arc<Toggles>,
    clipboard: Option<ClipboardSync>,
) {
    while let Ok(msg) = DirectLinkSession::recv_control(&mut rx).await {
        match msg {
            ControlMessage::DisplayTopology { monitors } => shared.update_client(generation, |s| {
                if !monitors.iter().any(|m| m.monitor_id == s.active_monitor) || s.monitors.is_empty() {
                    s.active_monitor = monitors.iter().find(|m| m.primary).map_or(0, |m| m.monitor_id);
                }
                s.monitors = monitors;
            }),
            ControlMessage::CapabilitiesUpdate { granted } => {
                shared.update_client(generation, |s| s.client_caps = granted);
            }
            ControlMessage::ClipboardText { text } => {
                if let Some(c) = clipboard.as_ref().filter(|_| toggles.clipboard.load(Ordering::Relaxed)) {
                    c.set(text);
                }
            }
            ControlMessage::FileTransferResult { transfer_id, ok, message } => {
                shared.update_client(generation, |s| {
                    if let Some(t) = s.transfer_mut(&transfer_id) {
                        t.status = if ok {
                            TransferStatus::Done
                        } else {
                            TransferStatus::Failed(message)
                        };
                    }
                });
            }
            _ => {}
        }
    }
}

async fn read_video_stream(session: DirectLinkSession, out: std_mpsc::Sender<VideoInput>) {
    while let Ok(mut stream) = session.inner().accept_uni().await {
        let mut header = [0u8; VIDEO_RECORD_HEADER];
        while stream.read_exact(&mut header).await.is_ok() {
            let len = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
            let id = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
            let item = if len == 0 {
                VideoInput::Latest(id)
            } else if len > MAX_VIDEO_FRAME_BYTES {
                break;
            } else {
                let mut data = vec![0u8; len];
                if stream.read_exact(&mut data).await.is_err() {
                    break;
                }
                let keyframe = header[8] & VIDEO_FLAG_KEYFRAME != 0;
                VideoInput::Frame { id, keyframe, data: data.into() }
            };
            if out.send(item).is_err() {
                return;
            }
        }
    }
}

fn feedback(session: &DirectLinkSession, echo_us: u64, delay_us: i64, lost: Option<u32>) {
    let _ = session.send_p2_feedback(P2FeedbackDatagram {
        send_ts_us: session.now_us(),
        echo_host_ts_us: echo_us,
        owd_gradient_us: delay_us.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        acked_ltr_mask: 1,
        lost_frame_id: lost,
        nack_shards: smallvec![],
    });
}

async fn read_datagrams(
    session: DirectLinkSession,
    shared: Arc<Shared>,
    generation: u64,
    toggles: Arc<Toggles>,
    use_audio: bool,
    out: std_mpsc::Sender<VideoInput>,
) {
    let mut reassembler = FrameReassembler::new_out_of_order(16);
    let mut shards = 0u32;
    let mut player: Option<AudioPlayer> = None;
    let mut player_retry = Instant::now();
    while let Ok((dgram, delay_us)) = session.recv_datagram().await {
        match dgram {
            Datagram::P2Video(shard) => {
                shards = shards.wrapping_add(1);
                if delay_us >= 2_000 || shards % 10 == 0 {
                    feedback(&session, shard.header.send_ts_us, delay_us, None);
                }
                if let Ok(Some(f)) = reassembler.push_shard(shard) {
                    let keyframe = f.flags.contains(VideoShardFlags::KEYFRAME);
                    if out.send(VideoInput::Frame { id: f.frame_id, keyframe, data: f.data }).is_err() {
                        return;
                    }
                }
            }
            Datagram::P1Audio(a) if use_audio => {
                if player.is_none() && player_retry <= Instant::now() {
                    player_retry = Instant::now() + Duration::from_secs(5);
                    player = AudioPlayer::start().ok();
                }
                if let Some(p) = &mut player {
                    p.set_muted(!toggles.audio.load(Ordering::Relaxed));
                    p.push(a.seq, &a.opus_payload);
                }
            }
            Datagram::P0Cursor(c) => {
                let cursor = (c.shape_hash_short[0], c.visible);
                if shared.lock().remote_cursor != cursor {
                    shared.update_client(generation, |s| s.remote_cursor = cursor);
                }
            }
            _ => {}
        }
    }
}

/// Puts frames in order, decodes them and hands the newest picture to the UI.
fn decode_loop(
    shared: &Shared,
    generation: u64,
    session: &DirectLinkSession,
    input: &std_mpsc::Receiver<VideoInput>,
    gpu: Option<D3d11DeviceManager>,
) {
    let mut order = FrameSequencer::new(Instant::now());
    let mut decoder = UnifiedVideoDecoder::with_gpu(gpu);
    let mut rate = RateMeter::default();
    let mut shown = 0u64;
    let mut failures = 0u32;
    let mut spare: Option<Vec<u8>> = None;

    loop {
        let mut ready: Vec<Bytes> = Vec::new();
        let mut add = |item, order: &mut FrameSequencer| {
            let now = Instant::now();
            match item {
                VideoInput::Frame { id, keyframe, data } => ready.extend(order.push(id, keyframe, data, now)),
                VideoInput::Latest(id) => order.on_latest(id, now),
            }
        };
        match input.recv_timeout(Duration::from_millis(10)) {
            Ok(item) => {
                add(item, &mut order);
                while let Ok(item) = input.try_recv() {
                    add(item, &mut order);
                }
            }
            Err(std_mpsc::RecvTimeoutError::Timeout) => {}
            Err(std_mpsc::RecvTimeoutError::Disconnected) => return,
        }

        let count = ready.len();
        for (i, data) in ready.into_iter().enumerate() {
            let started = Instant::now();
            let Some(picture) = decoder.decode(&data) else {
                // A hardware decoder may hold back a frame or two. More than that means trouble.
                failures += 1;
                if failures >= 5 {
                    failures = 0;
                    order.on_decode_error();
                    break;
                }
                continue;
            };
            failures = 0;
            let rates = rate.add(data.len());
            shown += 1;
            let on_gpu = matches!(picture, DecodedPicture::Gpu(_));
            let (width, height) = match &picture {
                DecodedPicture::Bgra { width, height, .. } => (*width, *height),
                DecodedPicture::Gpu(p) => (p.width(), p.height()),
            };
            // Only the newest picture is worth showing.
            let frame = (i + 1 == count).then(|| {
                let pixels = match picture {
                    DecodedPicture::Gpu(p) => Pixels::Gpu(p),
                    DecodedPicture::Bgra { pixels, .. } => {
                        let mut bgra = spare.take().unwrap_or_default();
                        bgra.clear();
                        bgra.extend_from_slice(pixels);
                        Pixels::Bgra(bgra)
                    }
                };
                Arc::new(DecodedFrame { width, height, pixels, seq: shown })
            });
            let decode_ms = started.elapsed().as_secs_f32() * 1000.0;
            let hardware = data.starts_with(directlink_win_codec::MAGIC_DLHW);
            let mut old = None;
            let apply = |s: &mut SessionState| {
                let st = &mut s.client_stats;
                st.frames = shown;
                st.decode_ms = decode_ms;
                (st.width, st.height) = (width, height);
                if let Some((fps, mbps)) = rates {
                    (st.fps, st.mbps) = (fps, mbps);
                    st.rtt_ms = session.rtt().as_secs_f32() * 1000.0;
                    st.codec = match (hardware, on_gpu) {
                        (false, _) => "Software".into(),
                        (true, gpu) => {
                            let name = if data[4] == DLHW_CODEC_HEVC { "HEVC" } else { "H.264" };
                            format!("{name} ({})", if gpu { "GPU" } else { "CPU" })
                        }
                    };
                }
                if let Some(f) = frame {
                    old = s.frame.replace(f);
                }
            };
            shared.update_client(generation, apply);
            // Reuse the buffer unless the UI is still drawing from it.
            if let Some(DecodedFrame { pixels: Pixels::Bgra(b), .. }) = old.and_then(|a| Arc::try_unwrap(a).ok()) {
                spare = Some(b);
            }
        }

        // Allow for one more round trip of jitter before declaring a frame lost.
        let gap = session.rtt().mul_f32(0.5) + Duration::from_millis(25);
        order.set_gap_timeout(gap.clamp(Duration::from_millis(30), Duration::from_millis(200)));
        if let Some(lost) = order.poll_keyframe_request(Instant::now()) {
            feedback(session, 0, 0, Some(lost));
        }
    }
}

async fn send_files(
    session: DirectLinkSession,
    shared: Arc<Shared>,
    out: mpsc::UnboundedSender<ControlMessage>,
    mut files: mpsc::UnboundedReceiver<PathBuf>,
) {
    while let Some(path) = files.recv().await {
        let id: [u8; 16] = rand::random();
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        shared.update(|s| {
            s.add_transfer(Transfer {
                id,
                name: name.clone(),
                incoming: false,
                status: TransferStatus::Preparing,
            });
        });
        if let Err(e) = send_file(&session, &shared, &out, &path, name, id).await {
            shared.update(|s| {
                // The host's own explanation, if it has arrived, is better than ours.
                if let Some(t) = s.transfer_mut(&id) {
                    if !matches!(t.status, TransferStatus::Failed(_)) {
                        t.status = TransferStatus::Failed(e);
                    }
                }
            });
        }
    }
}

async fn send_file(
    session: &DirectLinkSession,
    shared: &Shared,
    out: &mpsc::UnboundedSender<ControlMessage>,
    path: &Path,
    name: String,
    transfer_id: [u8; 16],
) -> Result<(), String> {
    let interrupted = |_| "The transfer was interrupted.".to_owned();
    let unreadable = |e: std::io::Error| format!("The file could not be read: {e}");
    if tokio::fs::metadata(path).await.map_err(unreadable)?.is_dir() {
        return Err("Folders can't be sent. Zip it first.".into());
    }
    let hash_path = path.to_owned();
    let manifest = tokio::task::spawn_blocking(move || hash_file_merkle(&hash_path, CHUNK_SIZE_BYTES))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("The file could not be read: {e}"))?;
    let total = manifest.file_size;
    // Opened before announcing it, because the host then waits for the data.
    let mut file = tokio::fs::File::open(path).await.map_err(unreadable)?;
    let _ = out.send(ControlMessage::FileTransferManifest {
        transfer_id,
        entries: vec![FileManifestEntry {
            relative_path: name,
            size_bytes: total,
            blake3_root: manifest.merkle_root,
            chunk_count: manifest.chunk_hashes.len() as u32,
        }],
        total_bytes: total,
        chunk_size_bytes: CHUNK_SIZE_BYTES as u32,
    });
    let mut stream = session.open_p4_stream().await.map_err(interrupted)?;
    let started = Instant::now();
    let mut reported = Instant::now();
    let mut sent = 0u64;
    let mut chunk = vec![0u8; CHUNK_SIZE_BYTES];
    for (index, hash) in manifest.chunk_hashes.iter().enumerate() {
        let len = (total - sent).min(CHUNK_SIZE_BYTES as u64) as usize;
        file.read_exact(&mut chunk[..len]).await.map_err(unreadable)?;
        let header = P4ChunkHeader {
            transfer_id,
            file_index: 0,
            chunk_index: index as u32,
            chunk_len: len as u32,
            blake3_chunk_hash: *hash,
        };
        session
            .send_p4_chunk_paced(&mut stream, &header, &chunk[..len])
            .await
            .map_err(interrupted)?;
        sent += len as u64;
        if reported.elapsed() > Duration::from_millis(100) {
            reported = Instant::now();
            let status = active_status(sent, total, started);
            shared.update(|s| {
                if let Some(t) = s.transfer_mut(&transfer_id) {
                    t.status = status;
                }
            });
        }
    }
    let _ = stream.finish();
    // The host reports back once it has checked the file. Until then it counts as in progress.
    let _ = stream.stopped().await;
    Ok(())
}
