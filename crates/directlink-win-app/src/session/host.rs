//! Serves this PC's screen, sound and input to other computers.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use directlink_core::{DisplayTopology, DynamicBitrateController, InputReceiver};
use directlink_crypto::{DeviceIdentity, PairingExchange, PeerBook, PeerId, PeerRecord, TrustPolicy};
use directlink_fec::{compute_parity_shards, FrameFecEncoder};
use directlink_files::{sanitize_jailed_path, StreamingFileReceiver};
use directlink_net::{
    make_quic_server_config, BeaconResponder, BeaconState, DirectLinkEndpoint, DirectLinkSession,
};
use directlink_proto::{
    Capabilities, ControlMessage, Datagram, InputEvent, P0CursorDatagram, P1AudioDatagram,
    VideoShardFlags, MAX_CLIPBOARD_TEXT_BYTES, MAX_HANDSHAKE_FRAME_BYTES, PROTOCOL_VERSION,
};
use directlink_win_audio::AudioThread;
use directlink_win_capture::{enumerate_dxgi_monitors, CapturedBgraFrame, DesktopFrame, HybridDesktopCapturer};
use directlink_win_codec::{picture_to_bgra, EncodedDctFrame, MfHardwareEncoder, RealtimeDctCodec};
use directlink_win_input::{CoopInputRouter, WindowsInputInjector};
use directlink_win_shell::ClipboardSync;
use rand::Rng;
use tokio::sync::{mpsc, oneshot, watch, Semaphore};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorInfo, LoadCursorW, CURSORINFO, CURSOR_SHOWING, IDC_APPSTARTING, IDC_ARROW, IDC_CROSS,
    IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE,
    IDC_SIZEWE, IDC_UPARROW, IDC_WAIT,
};

use super::*;

/// How long a pairing code stays valid.
pub const PAIRING_PIN_TTL: Duration = Duration::from_secs(300);
const MAX_PAIRING_ATTEMPTS: u8 = 5;
const MAX_SESSIONS: usize = 8;
/// Connections that have not been authorized yet.
const MAX_PENDING: usize = 32;
const TARGET_FPS: u32 = 60;
/// Data shards per frame up to which datagrams are used. Larger frames go on the stream.
const MAX_DATAGRAM_SHARDS: usize = 48;
const SHARD_BYTES: usize = 1100;
/// The single peer id used in each session's own input router.
const ROUTER_PEER: u64 = 1;

/// System cursors whose shape is mirrored to the client. The index is sent over the wire.
pub const CURSOR_SHAPES: [windows::core::PCWSTR; 14] = [
    IDC_ARROW,
    IDC_IBEAM,
    IDC_WAIT,
    IDC_CROSS,
    IDC_UPARROW,
    IDC_SIZENWSE,
    IDC_SIZENESW,
    IDC_SIZEWE,
    IDC_SIZENS,
    IDC_SIZEALL,
    IDC_NO,
    IDC_HAND,
    IDC_APPSTARTING,
    IDC_HELP,
];

/// What to do when a computer that is not in the peer book connects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownPeers {
    Reject,
    /// Ask the person at this PC.
    Ask,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    Deny,
    Once,
    Always,
}

#[derive(Clone)]
pub struct HostOptions {
    pub bind_addr: SocketAddr,
    pub beacon_port: u16,
    pub device_name: String,
    pub unknown_peers: UnknownPeers,
    pub permissions: Capabilities,
    pub peer_book: Arc<RwLock<PeerBook>>,
    pub peer_book_path: PathBuf,
    /// Test mode: generated picture, no real input, sound or clipboard.
    pub synthetic: bool,
}

struct PairingWindow {
    pin: String,
    expires_at: Instant,
    failed: u8,
}

impl PairingWindow {
    fn is_valid(&self) -> bool {
        self.failed < MAX_PAIRING_ATTEMPTS && Instant::now() < self.expires_at
    }
}

struct HostCtx {
    identity: DeviceIdentity,
    opts: HostOptions,
    shared: Arc<Shared>,
    pairing: Mutex<Option<PairingWindow>>,
    beacon: Mutex<Option<BeaconResponder>>,
    permissions: watch::Sender<Capabilities>,
    unknown_peers: Mutex<UnknownPeers>,
    sessions: Mutex<HashMap<u64, (PeerId, DirectLinkSession)>>,
    next_id: AtomicU64,
    /// Held while a question is on screen.
    approval_slot: tokio::sync::Mutex<()>,
    approval_reply: Mutex<Option<(u64, oneshot::Sender<Approval>)>>,
}

/// Locks plain data, which stays usable even if another thread panicked.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl HostCtx {
    fn set_pairing(&self, window: Option<PairingWindow>) {
        let active = window.is_some();
        *lock(&self.pairing) = window;
        if let Some(b) = lock(&self.beacon).as_ref() {
            b.set_pairing_active(active);
        }
    }

    fn edit_book(&self, f: impl FnOnce(&mut PeerBook)) {
        let mut book = self.opts.peer_book.write().unwrap_or_else(|e| e.into_inner());
        f(&mut book);
        let _ = book.save_to_file(&self.opts.peer_book_path);
    }

    fn allow_peer(&self, key: [u8; 32], id: PeerId, name: &str, secret: Option<[u8; 32]>) {
        self.edit_book(|book| {
            let old = book.get(id).cloned();
            book.upsert(PeerRecord {
                peer_id: *id.as_bytes(),
                public_key: key,
                label: name.to_owned(),
                trusted: true,
                unattended_allowed: true,
                shared_rendezvous_secret: secret
                    .or_else(|| old.as_ref().and_then(|o| o.shared_rendezvous_secret)),
                last_seen_unix: unix_now(),
                default_capabilities: Capabilities::TRUSTED_FULL,
                outbound: old.as_ref().is_some_and(|o| o.outbound),
                last_mac: old.as_ref().and_then(|o| o.last_mac),
                last_endpoints: old.map(|o| o.last_endpoints).unwrap_or_default(),
            });
        });
    }

    fn close_sessions(&self, which: impl Fn(u64, PeerId) -> bool) {
        for (&conn_id, (peer, session)) in lock(&self.sessions).iter() {
            if which(conn_id, *peer) {
                session.inner().close(CLOSE_REMOVED.into(), b"removed");
            }
        }
    }
}

/// Running host. Stops when dropped.
pub struct HostHandle {
    pub local_addr: SocketAddr,
    pub beacon_port: u16,
    ctx: Arc<HostCtx>,
    stop_tx: Option<oneshot::Sender<()>>,
}

impl HostHandle {
    /// Show a new pairing code. Returns six digits.
    pub fn open_pairing_window(&self) -> String {
        let pin = format!("{:06}", rand::thread_rng().gen_range(0..1_000_000u32));
        self.ctx.set_pairing(Some(PairingWindow {
            pin: pin.clone(),
            expires_at: Instant::now() + PAIRING_PIN_TTL,
            failed: 0,
        }));
        pin
    }

    pub fn close_pairing_window(&self) {
        self.ctx.set_pairing(None);
    }

    /// The code on display and the seconds it has left.
    pub fn active_pairing_pin(&self) -> Option<(String, u64)> {
        let current = lock(&self.ctx.pairing).as_ref().map(|w| {
            let left = w.expires_at.saturating_duration_since(Instant::now());
            w.is_valid().then(|| (w.pin.clone(), left.as_secs()))
        })?;
        if current.is_none() {
            self.close_pairing_window();
        }
        current
    }

    /// Apply to connected computers at once.
    pub fn set_permissions(&self, caps: Capabilities) {
        self.ctx.permissions.send_replace(caps);
    }

    pub fn set_unknown_peers(&self, policy: UnknownPeers) {
        *lock(&self.ctx.unknown_peers) = policy;
    }

    pub fn answer_approval(&self, id: u64, answer: Approval) {
        let mut slot = lock(&self.ctx.approval_reply);
        if slot.as_ref().is_some_and(|(i, _)| *i == id) {
            if let Some((_, tx)) = slot.take() {
                let _ = tx.send(answer);
            }
        }
    }

    pub fn disconnect(&self, conn_id: u64) {
        self.ctx.close_sessions(|c, _| c == conn_id);
    }

    /// End every session of a computer, for when its access is revoked.
    pub fn disconnect_peer(&self, peer: PeerId) {
        self.ctx.close_sessions(|_, p| p == peer);
    }

    pub fn stop(&mut self) {
        let Some(tx) = self.stop_tx.take() else { return };
        let _ = tx.send(());
        self.ctx.set_pairing(None);
        if let Some(mut b) = lock(&self.ctx.beacon).take() {
            b.stop();
        }
        self.ctx.shared.update(|s| {
            s.host = HostState::Off;
            s.host_peers.clear();
            s.approval = None;
        });
    }
}

impl Drop for HostHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Start listening. On failure the error is also stored in the shared state.
pub fn start_host(
    rt: &tokio::runtime::Handle,
    identity: DeviceIdentity,
    shared: Arc<Shared>,
    opts: HostOptions,
) -> Result<HostHandle, String> {
    let result = bind_host(rt, identity, Arc::clone(&shared), opts);
    if let Err(e) = &result {
        shared.update(|s| s.host = HostState::Error(e.clone()));
    }
    result
}

fn bind_host(
    rt: &tokio::runtime::Handle,
    identity: DeviceIdentity,
    shared: Arc<Shared>,
    opts: HostOptions,
) -> Result<HostHandle, String> {
    let _guard = rt.enter();
    let server_cfg =
        make_quic_server_config(&identity, Arc::clone(&opts.peer_book), TrustPolicy::PeerBookOrTofu)
            .map_err(|e| e.to_string())?;
    // A host that was just stopped may hold the port for a moment.
    let mut tries = 0;
    let endpoint = loop {
        match DirectLinkEndpoint::bind(opts.bind_addr, Some(server_cfg.clone())) {
            Ok(e) => break e,
            Err(_) if tries < 10 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                return Err(format!(
                    "Port {} is in use, perhaps by another copy of DirectLink. ({e})",
                    opts.bind_addr.port()
                ))
            }
        }
    };
    let local_addr = endpoint.local_addr();
    let link = make_link(&identity, local_addr.port())?;

    let beacon_ip = if local_addr.ip().is_loopback() {
        Ipv4Addr::LOCALHOST
    } else {
        Ipv4Addr::UNSPECIFIED
    };
    // Without the beacon, connecting by address still works.
    let beacon = rt
        .block_on(BeaconResponder::spawn(
            SocketAddr::new(IpAddr::V4(beacon_ip), opts.beacon_port),
            BeaconState {
                peer_id: *identity.peer_id().as_bytes(),
                device_name: opts.device_name.clone(),
                quic_port: local_addr.port(),
                pairing_active: false,
            },
        ))
        .ok();
    let beacon_port = beacon.as_ref().map_or(opts.beacon_port, BeaconResponder::beacon_port);

    shared.update(|s| {
        s.host = HostState::Running { addr: local_addr, link };
        s.host_peers.clear();
    });

    let ctx = Arc::new(HostCtx {
        identity,
        shared,
        pairing: Mutex::new(None),
        beacon: Mutex::new(beacon),
        permissions: watch::Sender::new(opts.permissions),
        unknown_peers: Mutex::new(opts.unknown_peers),
        sessions: Mutex::new(HashMap::new()),
        next_id: AtomicU64::new(1),
        approval_slot: tokio::sync::Mutex::new(()),
        approval_reply: Mutex::new(None),
        opts,
    });
    let (stop_tx, mut stop_rx) = oneshot::channel();
    let accept_ctx = Arc::clone(&ctx);
    rt.spawn(async move {
        let pending = Arc::new(Semaphore::new(MAX_PENDING));
        loop {
            let incoming = tokio::select! {
                _ = &mut stop_rx => break,
                i = endpoint.accept_incoming() => i,
            };
            let Some(incoming) = incoming else { break };
            let Ok(permit) = Arc::clone(&pending).try_acquire_owned() else {
                incoming.refuse();
                continue;
            };
            let ctx = Arc::clone(&accept_ctx);
            // Handshakes run on their own so that a slow peer cannot hold up the others.
            tokio::spawn(async move {
                if let Ok(session) =
                    DirectLinkEndpoint::handshake(incoming, Duration::from_secs(5)).await
                {
                    serve_peer(ctx, session, permit).await;
                }
            });
        }
        endpoint.close();
        // Lets the close message leave before the socket goes away.
        let _ = tokio::time::timeout(Duration::from_millis(300), endpoint.inner().wait_idle()).await;
    });

    Ok(HostHandle {
        local_addr,
        beacon_port,
        ctx,
        stop_tx: Some(stop_tx),
    })
}

async fn serve_peer(
    ctx: Arc<HostCtx>,
    session: DirectLinkSession,
    pending: tokio::sync::OwnedSemaphorePermit,
) {
    let Some((key, peer_id)) = remote_identity(&session) else {
        session.close();
        return;
    };
    let accepted = async {
        let (mut tx, mut rx) =
            tokio::time::timeout(HANDSHAKE_TIMEOUT, session.accept_control_stream())
                .await
                .ok()?
                .ok()?;
        let name = authorize(&ctx, &session, &mut tx, &mut rx, key, peer_id).await?;
        Some((tx, rx, name))
    }
    .await;
    let Some((tx, rx, name)) = accepted else {
        // Leave time for the reason to arrive before closing.
        let _ = tokio::time::timeout(Duration::from_secs(1), session.inner().closed()).await;
        session.close();
        return;
    };
    drop(pending);

    let conn_id = ctx.next_id.fetch_add(1, Ordering::Relaxed);
    {
        let mut sessions = lock(&ctx.sessions);
        if sessions.len() >= MAX_SESSIONS {
            session.close();
            return;
        }
        sessions.insert(conn_id, (peer_id, session.clone()));
    }
    ctx.shared.update(|s| {
        s.host_peers.push(HostPeer {
            conn_id,
            peer_id,
            name,
            stats: StreamStats::default(),
        });
    });
    run_session(&ctx, conn_id, peer_id, session, tx, rx).await;
    lock(&ctx.sessions).remove(&conn_id);
    ctx.shared.update(|s| s.host_peers.retain(|p| p.conn_id != conn_id));
}

async fn recv_handshake(rx: &mut quinn::RecvStream) -> Option<ControlMessage> {
    let msg = DirectLinkSession::recv_control_limited(rx, MAX_HANDSHAKE_FRAME_BYTES);
    tokio::time::timeout(HANDSHAKE_TIMEOUT, msg).await.ok()?.ok()
}

/// Decide whether to let the peer in. Returns its name if so.
async fn authorize(
    ctx: &HostCtx,
    session: &DirectLinkSession,
    tx: &mut quinn::SendStream,
    rx: &mut quinn::RecvStream,
    key: [u8; 32],
    peer_id: PeerId,
) -> Option<String> {
    match recv_handshake(rx).await? {
        ControlMessage::PairStart { pake, client_name, request_unattended } => {
            let name = clean_name(&client_name);
            let result = pair(ctx, tx, rx, &pake, key).await;
            let ack = ControlMessage::PairAck {
                accepted: result.is_ok(),
                reason: result.as_ref().err().cloned().unwrap_or_default(),
                host_name: ctx.opts.device_name.clone(),
                host_mac: None,
                confirm: result.as_ref().map(|k| k.0).unwrap_or_default(),
            };
            if let Ok((_, secret)) = &result {
                if request_unattended {
                    ctx.allow_peer(key, peer_id, &name, Some(*secret));
                }
            }
            DirectLinkSession::send_control(tx, &ack).await.ok()?;
            result.ok().map(|_| name)
        }
        ControlMessage::Hello { protocol_version, client_name, .. } => {
            let name = clean_name(&client_name);
            let verdict = if protocol_version != PROTOCOL_VERSION {
                Err("The two PCs run different versions of DirectLink. Update both.".to_owned())
            } else {
                check_known_or_ask(ctx, session, tx, key, peer_id, &name).await
            };
            let caps = effective_caps(ctx, peer_id, *ctx.permissions.borrow());
            let ack = ControlMessage::HelloAck {
                accepted: verdict.is_ok(),
                reason: verdict.as_ref().err().cloned().unwrap_or_default(),
                granted_capabilities: if verdict.is_ok() { caps } else { Capabilities::NONE },
                host_name: ctx.opts.device_name.clone(),
            };
            DirectLinkSession::send_control(tx, &ack).await.ok()?;
            verdict.ok().map(|()| name)
        }
        _ => None,
    }
}

/// Run the pairing exchange. Returns this side's proof and the shared secret.
async fn pair(
    ctx: &HostCtx,
    tx: &mut quinn::SendStream,
    rx: &mut quinn::RecvStream,
    client_pake: &[u8],
    client_key: [u8; 32],
) -> Result<([u8; 32], [u8; 32]), String> {
    const CLOSED: &str = "No pairing code is showing on that PC. Choose \"Show code\" there first.";
    const FAILED: &str = "Pairing was interrupted. Try again.";
    let pin = lock(&ctx.pairing)
        .as_ref()
        .filter(|w| w.is_valid())
        .map(|w| w.pin.clone())
        .ok_or(CLOSED)?;
    let (exchange, pake) =
        PairingExchange::host(&pin, &client_key, &ctx.identity.public_key_bytes());
    let keys = exchange.finish(client_pake).map_err(|_| FAILED)?;
    DirectLinkSession::send_control(tx, &ControlMessage::PairChallenge { pake })
        .await
        .map_err(|_| FAILED)?;
    let Some(ControlMessage::PairConfirm { confirm }) = recv_handshake(rx).await else {
        return Err(FAILED.into());
    };
    // Checked under the lock, so that parallel attempts cannot exceed the limit or reuse a code.
    let verdict = {
        let mut slot = lock(&ctx.pairing);
        match slot.as_mut().filter(|w| w.is_valid() && w.pin == pin) {
            None => Err(CLOSED),
            Some(_) if keys.verify_client(&confirm) => Ok(()),
            Some(w) => {
                w.failed += 1;
                Err("That code is not right. Check it and try again.")
            }
        }
    };
    verdict?;
    ctx.set_pairing(None);
    Ok((keys.host_confirm(), keys.rendezvous_secret))
}

async fn check_known_or_ask(
    ctx: &HostCtx,
    session: &DirectLinkSession,
    tx: &mut quinn::SendStream,
    key: [u8; 32],
    peer_id: PeerId,
    name: &str,
) -> Result<(), String> {
    let known = ctx
        .opts
        .peer_book
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .is_unattended_authorized(peer_id);
    if known {
        ctx.edit_book(|book| {
            if let Some(rec) = book.get_mut(peer_id) {
                rec.last_seen_unix = unix_now();
            }
        });
        return Ok(());
    }
    if *lock(&ctx.unknown_peers) == UnknownPeers::Reject {
        return Err("That PC does not know this one yet. Pair them with a code first.".into());
    }
    let Ok(_slot) = ctx.approval_slot.try_lock() else {
        return Err("That PC is busy with another request. Try again in a moment.".into());
    };
    let _ = DirectLinkSession::send_control(tx, &ControlMessage::ApprovalPending).await;
    let id = ctx.next_id.fetch_add(1, Ordering::Relaxed);
    let (reply_tx, reply_rx) = oneshot::channel();
    *lock(&ctx.approval_reply) = Some((id, reply_tx));
    ctx.shared.update(|s| {
        s.approval = Some(ApprovalRequest { id, name: name.to_owned(), peer_id });
    });
    let answer = tokio::select! {
        a = tokio::time::timeout(APPROVAL_TIMEOUT, reply_rx) => a.ok().and_then(Result::ok),
        _ = session.inner().closed() => None,
    };
    *lock(&ctx.approval_reply) = None;
    ctx.shared.update(|s| s.approval = None);
    match answer {
        Some(Approval::Once) => Ok(()),
        Some(Approval::Always) => {
            ctx.allow_peer(key, peer_id, name, None);
            Ok(())
        }
        Some(Approval::Deny) => Err("The request was declined.".into()),
        None => Err("Nobody answered the request on that PC.".into()),
    }
}

fn effective_caps(ctx: &HostCtx, peer: PeerId, global: Capabilities) -> Capabilities {
    let book = ctx.opts.peer_book.read().unwrap_or_else(|e| e.into_inner());
    match book.get(peer) {
        Some(rec) => global & rec.default_capabilities,
        None => global,
    }
}

/// Live stream parameters shared by the session's tasks and its capture thread.
struct StreamControl {
    stop: AtomicBool,
    paused: AtomicBool,
    keyframe: AtomicBool,
    monitor: AtomicU8,
    max_w: AtomicU32,
    max_h: AtomicU32,
    quality: AtomicU8,
    bitrate: AtomicU32,
    abr: Mutex<DynamicBitrateController>,
}

impl StreamControl {
    fn apply(&self, abr: &DynamicBitrateController) {
        self.quality.store(abr.current_quality(), Ordering::Relaxed);
        self.bitrate.store(abr.target_bitrate_bps(), Ordering::Relaxed);
    }
}

async fn run_session(
    ctx: &Arc<HostCtx>,
    conn_id: u64,
    peer_id: PeerId,
    session: DirectLinkSession,
    mut ctrl_tx: quinn::SendStream,
    ctrl_rx: quinn::RecvStream,
) {
    let synthetic = ctx.opts.synthetic;
    let mut permissions = ctx.permissions.subscribe();
    let first_caps = effective_caps(ctx, peer_id, *permissions.borrow_and_update());
    let (caps_tx, caps_rx) = watch::channel(first_caps);

    let (out_tx, mut out_rx) = mpsc::channel::<ControlMessage>(64);
    let monitors = enumerate_dxgi_monitors().unwrap_or_default();
    let primary = monitors.iter().find(|m| m.primary).map_or(0, |m| m.monitor_id);
    let (topology_tx, topology_rx) = watch::channel(DisplayTopology::new(monitors.clone()).ok());
    let _ = out_tx.send(ControlMessage::CapabilitiesUpdate { granted: first_caps }).await;
    let _ = out_tx.send(ControlMessage::DisplayTopology { monitors }).await;

    let abr = if is_local_lan_ip(session.remote_address().ip()) {
        DynamicBitrateController::new_local_native()
    } else {
        DynamicBitrateController::new(80.0)
    };
    let control = Arc::new(StreamControl {
        stop: AtomicBool::new(false),
        paused: AtomicBool::new(!first_caps.contains(Capabilities::VIEW_SCREEN)),
        keyframe: AtomicBool::new(true),
        monitor: AtomicU8::new(primary),
        max_w: AtomicU32::new(2560),
        max_h: AtomicU32::new(1440),
        quality: AtomicU8::new(abr.current_quality()),
        bitrate: AtomicU32::new(abr.target_bitrate_bps()),
        abr: Mutex::new(abr),
    });

    let (enc_tx, enc_rx) = mpsc::channel::<EncodedPacket>(2);
    let capture_control = Arc::clone(&control);
    let capture = std::thread::Builder::new()
        .name("dl-capture-encode".into())
        .spawn(move || capture_loop(&capture_control, &enc_tx, synthetic));

    let clipboard = (!synthetic)
        .then(|| {
            let (tx, caps) = (out_tx.clone(), caps_rx.clone());
            ClipboardSync::start(MAX_CLIPBOARD_TEXT_BYTES, move |text| {
                if caps.borrow().contains(Capabilities::CLIPBOARD_READ) {
                    let _ = tx.try_send(ControlMessage::ClipboardText { text });
                }
            })
            .ok()
        })
        .flatten();

    let (file_tx, file_rx) = mpsc::channel(64);
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if DirectLinkSession::send_control(&mut ctrl_tx, &msg).await.is_err() {
                break;
            }
        }
    });
    tasks.spawn(control_reader(
        ctrl_rx,
        Arc::clone(&control),
        topology_tx,
        out_tx.clone(),
        caps_rx.clone(),
        file_tx,
        clipboard,
    ));
    tasks.spawn(receive_files(
        Arc::clone(&ctx.shared),
        session.clone(),
        file_rx,
        out_tx.clone(),
        caps_rx.clone(),
    ));
    tasks.spawn(receive_input(
        Arc::clone(&ctx.shared),
        session.clone(),
        Arc::clone(&control),
        topology_rx,
        caps_rx.clone(),
        synthetic,
    ));
    tasks.spawn(send_video(
        Arc::clone(&ctx.shared),
        conn_id,
        session.clone(),
        Arc::clone(&control),
        enc_rx,
    ));
    if !synthetic {
        tasks.spawn(send_cursor(session.clone(), caps_rx.clone()));
    }

    let mut audio: Option<AudioThread> = None;
    loop {
        let caps = effective_caps(ctx, peer_id, *permissions.borrow_and_update());
        if *caps_tx.borrow() != caps {
            caps_tx.send_replace(caps);
            let _ = out_tx.send(ControlMessage::CapabilitiesUpdate { granted: caps }).await;
        }
        let may_view = caps.contains(Capabilities::VIEW_SCREEN);
        if control.paused.swap(!may_view, Ordering::AcqRel) && may_view {
            control.keyframe.store(true, Ordering::Release);
        }
        let want_audio = caps.contains(Capabilities::AUDIO_LISTEN) && !synthetic;
        if want_audio != audio.is_some() {
            audio = want_audio.then(|| start_audio(&session)).flatten();
        }
        tokio::select! {
            changed = permissions.changed() => if changed.is_err() { break },
            _ = session.inner().closed() => break,
        }
    }

    control.stop.store(true, Ordering::Release);
    // The input task releases held keys once the connection is closed, so let it finish.
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while tasks.join_next().await.is_some() {}
    })
    .await;
    tasks.abort_all();
    let _ = tokio::task::spawn_blocking(move || {
        drop(audio);
        if let Ok(t) = capture {
            let _ = t.join();
        }
    })
    .await;
}

fn start_audio(session: &DirectLinkSession) -> Option<AudioThread> {
    let session = session.clone();
    directlink_win_audio::start_loopback_capture(move |seq, packet| {
        let now = session.now_us();
        let _ = session.send_p1_audio(P1AudioDatagram {
            is_client_mic: false,
            seq,
            send_ts_us: now,
            pts_us: now,
            opus_payload: Bytes::from(packet),
        });
    })
    .ok()
}

struct IncomingFile {
    transfer_id: [u8; 16],
    name: String,
    size: u64,
    root: [u8; 32],
    chunks: u32,
}

async fn control_reader(
    mut rx: quinn::RecvStream,
    control: Arc<StreamControl>,
    topology: watch::Sender<Option<DisplayTopology>>,
    out: mpsc::Sender<ControlMessage>,
    caps: watch::Receiver<Capabilities>,
    files: mpsc::Sender<IncomingFile>,
    clipboard: Option<ClipboardSync>,
) {
    while let Ok(msg) = DirectLinkSession::recv_control(&mut rx).await {
        match msg {
            ControlMessage::StreamSettings {
                monitor_id,
                max_width,
                max_height,
                max_bitrate_mbps,
                request_keyframe,
                ..
            } => {
                control.max_w.store(u32::from(max_width).clamp(320, 3840), Ordering::Relaxed);
                control.max_h.store(u32::from(max_height).clamp(180, 2160), Ordering::Relaxed);
                {
                    let mut abr = lock(&control.abr);
                    abr.set_max_bitrate_mbps(f32::from(max_bitrate_mbps));
                    control.apply(&abr);
                }
                // Look the monitors up again, in case they were rearranged.
                if let Ok(monitors) = enumerate_dxgi_monitors() {
                    if monitors.iter().any(|m| m.monitor_id == monitor_id) {
                        control.monitor.store(monitor_id, Ordering::Relaxed);
                    }
                    let fresh = DisplayTopology::new(monitors.clone()).ok();
                    if *topology.borrow() != fresh {
                        topology.send_replace(fresh);
                        let _ = out.send(ControlMessage::DisplayTopology { monitors }).await;
                    }
                }
                if request_keyframe {
                    control.keyframe.store(true, Ordering::Release);
                }
            }
            ControlMessage::FileTransferManifest { transfer_id, entries, .. } => {
                if let Some(e) = entries.into_iter().next() {
                    let file = IncomingFile {
                        transfer_id,
                        name: e.relative_path,
                        size: e.size_bytes,
                        root: e.blake3_root,
                        chunks: e.chunk_count,
                    };
                    if files.try_send(file).is_err() {
                        break; // far more queued files than a real client sends
                    }
                }
            }
            ControlMessage::ClipboardText { text } => {
                let allowed = caps.borrow().contains(Capabilities::CLIPBOARD_WRITE);
                if allowed && text.len() <= MAX_CLIPBOARD_TEXT_BYTES {
                    if let Some(c) = &clipboard {
                        c.set(text);
                    }
                }
            }
            ControlMessage::Ping { nonce, send_ts_us } => {
                let _ = out
                    .send(ControlMessage::Pong { nonce, echo_send_ts_us: send_ts_us, host_ts_us: 0 })
                    .await;
            }
            _ => {}
        }
    }
}

async fn receive_files(
    shared: Arc<Shared>,
    session: DirectLinkSession,
    mut files: mpsc::Receiver<IncomingFile>,
    out: mpsc::Sender<ControlMessage>,
    caps: watch::Receiver<Capabilities>,
) {
    while let Some(file) = files.recv().await {
        // The sender opens one stream per manifest, in the same order.
        let Ok(mut stream) = session.accept_p4_stream().await else { return };
        let result = if caps.borrow().contains(Capabilities::FILE_SEND_TO_HOST) {
            receive_file(&shared, &mut stream, &file).await
        } else {
            Err("That PC does not accept files.".to_owned())
        };
        if result.is_err() {
            let _ = stream.stop(0u32.into());
        }
        let status = match &result {
            Ok(()) => TransferStatus::Done,
            Err(e) => TransferStatus::Failed(e.clone()),
        };
        shared.update(|s| {
            if let Some(t) = s.transfer_mut(&file.transfer_id) {
                t.status = status;
            }
        });
        let _ = out
            .send(ControlMessage::FileTransferResult {
                transfer_id: file.transfer_id,
                ok: result.is_ok(),
                message: result.err().unwrap_or_default(),
            })
            .await;
    }
}

async fn receive_file(
    shared: &Shared,
    stream: &mut quinn::RecvStream,
    file: &IncomingFile,
) -> Result<(), String> {
    let dest = sanitize_jailed_path(&shared.drop_dir, &file.name)
        .map_err(|_| "That file name is not allowed.".to_owned())?;
    let mut rx = StreamingFileReceiver::create(dest, file.size, file.root)
        .map_err(|e| format!("The file could not be saved: {e}"))?;
    shared.update(|s| {
        s.add_transfer(Transfer {
            id: file.transfer_id,
            name: clean_name(&file.name),
            incoming: true,
            status: TransferStatus::Preparing,
        });
    });
    let started = Instant::now();
    let mut reported = Instant::now();
    for _ in 0..file.chunks {
        let (header, data) = DirectLinkSession::recv_p4_chunk(stream)
            .await
            .map_err(|_| "The transfer was interrupted.".to_owned())?;
        // Disk writes can block.
        tokio::task::block_in_place(|| {
            rx.write_chunk(header.chunk_index, &header.blake3_chunk_hash, &data)
        })
        .map_err(|e| format!("The file could not be saved: {e}"))?;
        if reported.elapsed() > Duration::from_millis(100) {
            reported = Instant::now();
            let status = active_status(rx.received(), file.size, started);
            shared.update(|s| {
                if let Some(t) = s.transfer_mut(&file.transfer_id) {
                    t.status = status;
                }
            });
        }
    }
    tokio::task::block_in_place(|| rx.finalize())
        .map(|_| ())
        .map_err(|e| format!("The file did not arrive intact: {e}"))
}

pub(super) fn active_status(done: u64, total: u64, started: Instant) -> TransferStatus {
    TransferStatus::Active {
        progress: done as f32 / total.max(1) as f32,
        mb_per_s: done as f32 / 1e6 / started.elapsed().as_secs_f32().max(0.001),
    }
}

async fn receive_input(
    shared: Arc<Shared>,
    session: DirectLinkSession,
    control: Arc<StreamControl>,
    mut topology: watch::Receiver<Option<DisplayTopology>>,
    mut caps: watch::Receiver<Capabilities>,
    dry_run: bool,
) {
    let first = topology.borrow_and_update().clone();
    let injector = if dry_run {
        WindowsInputInjector::new_dry_run(first)
    } else {
        WindowsInputInjector::new(first)
    };
    let mut router = CoopInputRouter::new(injector);
    router.register_peer(ROUTER_PEER, *caps.borrow_and_update(), 0);
    let mut receiver = InputReceiver::new();
    let start = Instant::now();
    let mut watchdog = tokio::time::interval(Duration::from_millis(100));

    loop {
        let now_ms = start.elapsed().as_millis() as u64;
        tokio::select! {
            dgram = session.recv_datagram() => match dgram {
                Ok((Datagram::P0Input(p0), _)) => {
                    router.touch(ROUTER_PEER, now_ms);
                    let mut handled = 0;
                    for ev in receiver.accept(&p0) {
                        let ev = match ev {
                            // Keep the pointer on the monitor being watched.
                            InputEvent::MouseMoveAbs { norm_x, norm_y, .. } => InputEvent::MouseMoveAbs {
                                monitor_id: control.monitor.load(Ordering::Relaxed),
                                norm_x: norm_x.clamp(0.0, 1.0),
                                norm_y: norm_y.clamp(0.0, 1.0),
                            },
                            other => other,
                        };
                        handled += u64::from(router.dispatch(ROUTER_PEER, now_ms, &ev).unwrap_or(false));
                    }
                    shared.lock().host_input_count += handled;
                    if router.panic_triggered() {
                        session.inner().close(CLOSE_REMOVED.into(), b"panic");
                    }
                }
                Ok((Datagram::P2Feedback(fb), _)) => {
                    let lost = fb.lost_frame_id.is_some();
                    if lost {
                        control.keyframe.store(true, Ordering::Release);
                    }
                    let delay = i64::from(fb.owd_gradient_us);
                    // Id 0 asks for the first picture and does not mean loss.
                    let loss = fb.lost_frame_id.is_some_and(|id| id != 0);
                    let mut abr = lock(&control.abr);
                    abr.on_network_feedback(session.now_us(), delay, loss);
                    control.apply(&abr);
                }
                Ok(_) => {}
                Err(_) => break,
            },
            _ = watchdog.tick() => {
                let _ = router.poll_watchdog(now_ms);
            }
            Ok(()) = caps.changed() => {
                let _ = router.set_capabilities(ROUTER_PEER, *caps.borrow_and_update());
            }
            Ok(()) = topology.changed() => {
                if let Some(t) = topology.borrow_and_update().clone() {
                    router.injector_mut().set_topology(t);
                }
            }
        }
    }
    let _ = router.release_all();
}

/// Index in `CURSOR_SHAPES` of the pointer on screen, and whether it is visible.
fn cursor_shape() -> Option<(u8, bool)> {
    let mut info = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `cbSize` is set. System cursors are shared and must not be freed.
    unsafe {
        GetCursorInfo(&mut info).ok()?;
        let index = CURSOR_SHAPES
            .iter()
            .position(|&id| LoadCursorW(None, id).is_ok_and(|c| c == info.hCursor));
        // An application's own cursor is shown as an arrow.
        Some((index.unwrap_or(0) as u8, info.flags == CURSOR_SHOWING))
    }
}

async fn send_cursor(session: DirectLinkSession, caps: watch::Receiver<Capabilities>) {
    let mut tick = tokio::time::interval(Duration::from_millis(25));
    let mut last = None;
    let mut sent_at = Instant::now();
    let mut seq = 0u32;
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = session.inner().closed() => return,
        }
        if !caps.borrow().contains(Capabilities::VIEW_SCREEN) {
            continue;
        }
        let Some(now) = cursor_shape() else { continue };
        // Repeated now and then, because datagrams can be lost.
        if last == Some(now) && sent_at.elapsed() < Duration::from_millis(300) {
            continue;
        }
        last = Some(now);
        sent_at = Instant::now();
        seq = seq.wrapping_add(1);
        let _ = session.send_p0_cursor(P0CursorDatagram {
            seq,
            send_ts_us: session.now_us(),
            monitor_id: 0,
            visible: now.1,
            locked_relative: false,
            norm_x: 0.0,
            norm_y: 0.0,
            shape_hash_short: [now.0, 0, 0, 0, 0, 0, 0, 0],
        });
    }
}

struct EncodedPacket {
    frame: EncodedDctFrame,
    codec: String,
    capture_ms: f32,
    encode_ms: f32,
}

/// Turns sleeping displays on and keeps them on. Windows draws nothing while they are off, so an
/// unattended PC would otherwise show a frozen picture.
struct KeepAwake;

impl KeepAwake {
    fn new() -> Self {
        use windows::Win32::System::Power::{
            SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
        };
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT,
        };
        // Only input turns a display back on, so move the pointer one step and back.
        let step = |dx| INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dwFlags: MOUSEEVENTF_MOVE, ..Default::default() } },
        };
        // SAFETY: Plain calls with valid, correctly sized arguments.
        unsafe {
            SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
            SendInput(&[step(1), step(-1)], std::mem::size_of::<INPUT>() as i32);
        }
        Self
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS};
        // SAFETY: Clears this thread's request.
        unsafe {
            SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}

fn capture_loop(control: &StreamControl, out: &mpsc::Sender<EncodedPacket>, synthetic: bool) {
    // SAFETY: Balanced with timeEndPeriod below.
    unsafe {
        let _ = windows::Win32::Media::timeBeginPeriod(1);
    }
    let interval = Duration::from_micros(1_000_000 / u64::from(TARGET_FPS));
    let _awake = (!synthetic).then(KeepAwake::new);
    let mut capturer =
        (!synthetic).then(|| HybridDesktopCapturer::new(control.monitor.load(Ordering::Relaxed)));
    let mut encoder = Encoder::new(!synthetic);
    let mut last: Option<DesktopFrame> = None;
    let mut number = 0u64;

    while !control.stop.load(Ordering::Relaxed) && !out.is_closed() {
        let started = Instant::now();
        // When the network is behind, wait before capturing so that the next frame is fresh. A
        // frame dropped after encoding would break every frame that follows it.
        if control.paused.load(Ordering::Relaxed) || out.capacity() == 0 {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        let (max_w, max_h) =
            (control.max_w.load(Ordering::Relaxed), control.max_h.load(Ordering::Relaxed));
        let mut keyframe = control.keyframe.swap(false, Ordering::AcqRel);
        let fresh = match &mut capturer {
            Some(cap) => {
                let wanted = control.monitor.load(Ordering::Relaxed);
                if cap.monitor_id() != wanted {
                    cap.set_monitor(wanted);
                    last = None;
                    keyframe = true;
                }
                cap.acquire_frame(16, max_w, max_h, encoder.gpu_input)
            }
            None => {
                number += 1;
                Some(DesktopFrame::Cpu(CapturedBgraFrame::synthetic_test_pattern(640, 360, number)))
            }
        };
        let capture_ms = started.elapsed().as_secs_f32() * 1000.0;
        let is_new = fresh.is_some();
        if let Some(f) = fresh {
            let old = last.replace(f);
            if let (Some(cap), Some(DesktopFrame::Cpu(old))) = (&mut capturer, old) {
                cap.recycle(old.bgra);
            }
        }

        let encode_started = Instant::now();
        let quality = control.quality.load(Ordering::Relaxed);
        let encoded = match &last {
            Some(f) if is_new || keyframe => {
                encoder.encode(f, control.bitrate.load(Ordering::Relaxed), quality, keyframe)
            }
            None if keyframe => {
                control.keyframe.store(true, Ordering::Release); // nothing captured yet
                None
            }
            _ => encoder.poll(quality),
        };
        if let Some(frame) = encoded {
            let packet = EncodedPacket {
                frame,
                codec: encoder.label(),
                capture_ms,
                encode_ms: encode_started.elapsed().as_secs_f32() * 1000.0,
            };
            if out.blocking_send(packet).is_err() {
                break;
            }
        }
        if let Some(rest) = interval.checked_sub(started.elapsed()) {
            std::thread::sleep(rest);
        }
    }
    // SAFETY: Matches timeBeginPeriod above.
    unsafe {
        let _ = windows::Win32::Media::timeEndPeriod(1);
    }
}

/// GPU encoder with the software codec as fallback.
struct Encoder {
    hw: Option<MfHardwareEncoder>,
    hw_failures: u8,
    /// Take pictures straight from video memory. Cleared when the GPU showing the desktop cannot encode.
    gpu_input: bool,
    sw: RealtimeDctCodec,
    /// The next software frame starts a new chain.
    sw_restart: bool,
}

impl Encoder {
    /// After this many failures the software codec is used for the rest of the session.
    const MAX_FAILURES: u8 = 3;

    fn new(allow_hw: bool) -> Self {
        Self {
            hw: None,
            hw_failures: if allow_hw { 0 } else { Self::MAX_FAILURES },
            gpu_input: allow_hw,
            sw: RealtimeDctCodec::new(),
            sw_restart: true,
        }
    }

    fn encode(
        &mut self,
        frame: &DesktopFrame,
        bitrate: u32,
        quality: u8,
        keyframe: bool,
    ) -> Option<EncodedDctFrame> {
        let picture = match frame {
            DesktopFrame::Cpu(f) => return self.encode_bgra(f.width, f.height, &f.bgra, bitrate, quality, keyframe),
            DesktopFrame::Gpu(p) => p,
        };
        if self.gpu_input {
            // Another monitor can mean another GPU, and then a new encoder.
            let fresh = !self.hw.as_ref().is_some_and(|hw| hw.accepts(picture));
            if fresh {
                self.hw = None;
                self.hw = MfHardwareEncoder::new_on(picture.gpu(), picture.width(), picture.height(), TARGET_FPS, bitrate).ok();
            }
            if let Some(hw) = &mut self.hw {
                if !fresh {
                    hw.set_bitrate_bps(bitrate);
                }
                if let Ok(out) = hw.encode_picture(picture, keyframe || fresh, quality) {
                    self.sw_restart = true;
                    return out;
                }
            }
            self.hw = None;
            self.gpu_input = false;
        }
        let mut bgra = Vec::new();
        if !picture_to_bgra(picture, &mut bgra) {
            return None;
        }
        self.encode_bgra(picture.width(), picture.height(), &bgra, bitrate, quality, keyframe)
    }

    /// Encode a picture from main memory.
    fn encode_bgra(
        &mut self,
        width: u32,
        height: u32,
        bgra: &[u8],
        bitrate: u32,
        quality: u8,
        keyframe: bool,
    ) -> Option<EncodedDctFrame> {
        while self.hw_failures < Self::MAX_FAILURES {
            let fresh = self.hw.is_none();
            if fresh {
                self.hw = MfHardwareEncoder::new(width, height, TARGET_FPS, bitrate).ok();
            }
            if let Some(hw) = &mut self.hw {
                if !fresh {
                    hw.set_bitrate_bps(bitrate);
                }
                if let Ok(out) = hw.encode_bgra(width, height, bgra, keyframe || fresh, quality) {
                    self.sw_restart = true;
                    return out;
                }
            }
            self.hw = None;
            self.hw_failures += 1;
        }
        let key = keyframe || std::mem::take(&mut self.sw_restart);
        self.sw.encode_bgra(width, height, bgra, key, quality)
    }

    /// A frame the GPU finished late.
    fn poll(&mut self, quality: u8) -> Option<EncodedDctFrame> {
        self.hw.as_mut()?.poll_output(quality).ok().flatten()
    }

    fn label(&self) -> String {
        self.hw.as_ref().map_or_else(|| "Software".into(), |h| h.encoder_label().to_owned())
    }
}

async fn send_video(
    shared: Arc<Shared>,
    conn_id: u64,
    session: DirectLinkSession,
    control: Arc<StreamControl>,
    mut frames: mpsc::Receiver<EncodedPacket>,
) {
    let Ok(mut stream) = session.inner().open_uni().await else { return };
    // Files use the default priority, so video goes first.
    let _ = stream.set_priority(1);
    let fec = FrameFecEncoder::new(SHARD_BYTES);
    let mut frame_id = 0u32;
    let mut idle_marked = true;
    let mut rate = RateMeter::default();

    loop {
        // Once the screen goes still, tell the client which frame was the last. Otherwise it could
        // not notice losing that one.
        let packet = tokio::select! {
            p = frames.recv() => match p {
                Some(p) => p,
                None => return,
            },
            _ = tokio::time::sleep(Duration::from_millis(50)), if !idle_marked => {
                idle_marked = true;
                if stream.write_all(&record_header(0, frame_id, 0)).await.is_err() {
                    return;
                }
                continue;
            }
        };
        frame_id += 1;
        idle_marked = false;
        let started = Instant::now();
        let data = &packet.frame.bytes;
        let key = packet.frame.is_keyframe;
        let shards = (data.len() + 4).div_ceil(SHARD_BYTES);
        if !key && shards <= MAX_DATAGRAM_SHARDS {
            let parity = compute_parity_shards(shards, 0.03, 1.0);
            let now = session.now_us();
            if let Ok(list) = fec.encode_frame(0, frame_id, 0, VideoShardFlags(0), now, data, parity) {
                for shard in list {
                    let _ = session.send_p2_video_shard(shard);
                }
            }
        } else {
            let flags = if key { VIDEO_FLAG_KEYFRAME } else { 0 };
            let header = record_header(data.len() as u32, frame_id, flags);
            if stream.write_all(&header).await.is_err() || stream.write_all(data).await.is_err() {
                return;
            }
        }
        let send_us = started.elapsed().as_micros() as u64;
        {
            let mut abr = lock(&control.abr);
            let rtt_us = session.rtt().as_micros() as u64;
            abr.on_frame_sent(session.now_us(), data.len(), send_us, rtt_us, false);
            control.apply(&abr);
        }
        if let Some((fps, mbps)) = rate.add(data.len()) {
            let stats = StreamStats {
                fps,
                mbps,
                rtt_ms: session.rtt().as_secs_f32() * 1000.0,
                capture_ms: packet.capture_ms,
                encode_ms: packet.encode_ms,
                decode_ms: 0.0,
                codec: packet.codec,
                width: packet.frame.width,
                height: packet.frame.height,
                frames: u64::from(frame_id),
            };
            shared.update(|s| {
                if let Some(p) = s.host_peers.iter_mut().find(|p| p.conn_id == conn_id) {
                    p.stats = stats;
                }
            });
        }
    }
}

fn record_header(len: u32, frame_id: u32, flags: u8) -> [u8; VIDEO_RECORD_HEADER] {
    let mut h = [0u8; VIDEO_RECORD_HEADER];
    h[..4].copy_from_slice(&len.to_le_bytes());
    h[4..8].copy_from_slice(&frame_id.to_le_bytes());
    h[8] = flags;
    h
}

/// Frames and bytes per second, reported about twice a second.
pub(super) struct RateMeter {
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
    pub(super) fn add(&mut self, bytes: usize) -> Option<(f32, f32)> {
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
