//! A stand-in for the Windows host, for tests and for trying the viewer without a PC.
//!
//! It speaks the real protocol but shares a generated picture and only records what it is sent.
//! It always accepts its one code and is in no way a secure host.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::Duration;

use directlink_core::InputReceiver;
use directlink_crypto::{extract_and_verify_ed25519_cert, DeviceIdentity, PairingExchange, PeerBook, PeerId, TrustPolicy};
use directlink_fec::{compute_parity_shards, FrameFecEncoder};
use directlink_files::{hash_file_merkle, StreamingFileReceiver, CHUNK_SIZE_BYTES};
use directlink_mac_media::encoder::VideoToolboxEncoder;
use directlink_mac_media::DLHW_CODEC_H264;
use directlink_media::{LowDelayAudioCodec, CHANNELS, FRAME_SAMPLES_5MS, SAMPLE_RATE};
use directlink_net::{
    make_quic_server_config, BeaconResponder, BeaconState, DirectLinkEndpoint, DirectLinkSession,
};
use directlink_proto::{
    Capabilities, ControlMessage, Datagram, FileManifestEntry, InputEvent, MonitorDescriptor, P0CursorDatagram,
    P1AudioDatagram, P4ChunkHeader, VideoShardFlags, PROTOCOL_VERSION,
};

const SHARD_BYTES: usize = 1100;
const MAX_DATAGRAM_SHARDS: usize = 48;

pub struct TestHostOptions {
    /// 0 picks a free one.
    pub port: u16,
    pub beacon_port: Option<u16>,
    pub size: (u32, u32),
    pub codec: u8,
    /// Play a quiet tone.
    pub tone: bool,
    pub drop_dir: PathBuf,
    /// What a viewer gets when it asks for files.
    pub file_to_send: Option<PathBuf>,
}

impl Default for TestHostOptions {
    fn default() -> Self {
        Self {
            port: 0,
            beacon_port: None,
            size: (640, 360),
            codec: DLHW_CODEC_H264,
            tone: false,
            drop_dir: std::env::temp_dir(),
            file_to_send: None,
        }
    }
}

/// What viewers have sent.
#[derive(Debug, Default)]
pub struct Received {
    pub input: Vec<InputEvent>,
    pub control: Vec<ControlMessage>,
    pub files: Vec<PathBuf>,
    pub paired: Vec<PeerId>,
}

struct State {
    identity: DeviceIdentity,
    options: TestHostOptions,
    pin: String,
    received: Mutex<Received>,
}

pub struct TestHost {
    pub addr: SocketAddr,
    pub pin: String,
    state: Arc<State>,
    task: tokio::task::JoinHandle<()>,
    _beacon: Option<BeaconResponder>,
}

impl Drop for TestHost {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl TestHost {
    pub async fn start(options: TestHostOptions) -> Result<Self, String> {
        let identity = DeviceIdentity::generate();
        let book = Arc::new(RwLock::new(PeerBook::new()));
        let server = make_quic_server_config(&identity, book, TrustPolicy::PeerBookOrTofu)
            .map_err(|e| e.to_string())?;
        let endpoint = DirectLinkEndpoint::bind(SocketAddr::from(([0, 0, 0, 0], options.port)), Some(server))
            .map_err(|e| e.to_string())?;
        let addr = SocketAddr::from(([127, 0, 0, 1], endpoint.local_addr().port()));
        let mut beacon = None;
        if let Some(port) = options.beacon_port {
            let state = BeaconState {
                peer_id: *identity.peer_id().as_bytes(),
                device_name: "Test PC".into(),
                quic_port: addr.port(),
                pairing_active: true,
            };
            beacon = BeaconResponder::spawn(SocketAddr::from(([0, 0, 0, 0], port)), state).await.ok();
        }
        let pin = "482917".to_owned();
        let state = Arc::new(State { identity, options, pin: pin.clone(), received: Mutex::default() });
        let shared = Arc::clone(&state);
        let task = tokio::spawn(async move {
            let mut sessions = tokio::task::JoinSet::new();
            while let Some(incoming) = endpoint.accept_incoming().await {
                let state = Arc::clone(&shared);
                sessions.spawn(async move {
                    if let Ok(session) = DirectLinkEndpoint::handshake(incoming, Duration::from_secs(5)).await {
                        let _ = serve(&state, session).await;
                    }
                });
            }
        });
        Ok(Self { addr, pin, state, task, _beacon: beacon })
    }

    pub fn received(&self) -> MutexGuard<'_, Received> {
        self.state.received()
    }

    pub fn peer_id(&self) -> PeerId {
        self.state.identity.peer_id()
    }
}

impl State {
    fn received(&self) -> MutexGuard<'_, Received> {
        self.received.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// `None` when the viewer is gone or was turned away.
async fn serve(state: &Arc<State>, session: DirectLinkSession) -> Option<()> {
    let certs = session.inner().peer_identity()?.downcast::<Vec<rustls_pki_types::CertificateDer<'static>>>().ok()?;
    let (key, peer) = extract_and_verify_ed25519_cert(certs.first()?).ok()?;
    let (mut tx, mut rx) = session.accept_control_stream().await.ok()?;
    match DirectLinkSession::recv_control(&mut rx).await.ok()? {
        ControlMessage::PairStart { pake, .. } => {
            let (exchange, answer) = PairingExchange::host(&state.pin, &key, &state.identity.public_key_bytes());
            let keys = exchange.finish(&pake).ok()?;
            DirectLinkSession::send_control(&mut tx, &ControlMessage::PairChallenge { pake: answer }).await.ok()?;
            let ControlMessage::PairConfirm { confirm } = DirectLinkSession::recv_control(&mut rx).await.ok()? else {
                return None;
            };
            let accepted = keys.verify_client(&confirm);
            let ack = ControlMessage::PairAck {
                accepted,
                reason: if accepted { String::new() } else { "That code is not right. Check it and try again.".into() },
                host_name: "Test PC".into(),
                host_mac: None,
                confirm: if accepted { keys.host_confirm() } else { [0; 32] },
            };
            DirectLinkSession::send_control(&mut tx, &ack).await.ok()?;
            if !accepted {
                session.inner().closed().await;
                return None;
            }
            state.received().paired.push(peer);
        }
        ControlMessage::Hello { protocol_version, .. } => {
            let accepted = protocol_version == PROTOCOL_VERSION && state.received().paired.contains(&peer);
            let ack = ControlMessage::HelloAck {
                accepted,
                reason: if accepted { String::new() } else { "This computer is not paired.".into() },
                granted_capabilities: if accepted { Capabilities::TRUSTED_FULL } else { Capabilities::NONE },
                host_name: "Test PC".into(),
            };
            DirectLinkSession::send_control(&mut tx, &ack).await.ok()?;
            if !accepted {
                session.inner().closed().await;
                return None;
            }
        }
        _ => return None,
    }

    let (width, height) = state.options.size;
    let monitors = (0..2)
        .map(|i| MonitorDescriptor {
            monitor_id: i,
            name: format!("Display {i}"),
            left: i32::from(i) * width as i32,
            top: 0,
            width,
            height,
            dpi: 96,
            refresh_hz_millihz: 60_000,
            hdr_capable: false,
            primary: i == 0,
            virtual_display: false,
        })
        .collect();
    DirectLinkSession::send_control(&mut tx, &ControlMessage::CapabilitiesUpdate { granted: Capabilities::TRUSTED_FULL })
        .await
        .ok()?;
    DirectLinkSession::send_control(&mut tx, &ControlMessage::DisplayTopology { monitors }).await.ok()?;

    let keyframe = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(send_video(Arc::clone(state), session.clone(), Arc::clone(&keyframe)));
    tasks.spawn(send_pointer(session.clone()));
    if state.options.tone {
        tasks.spawn(send_tone(session.clone()));
    }
    tasks.spawn(receive_datagrams(Arc::clone(state), session.clone(), Arc::clone(&keyframe)));
    // Ends when the viewer leaves, which drops `tasks` and so stops them.
    while let Ok(message) = DirectLinkSession::recv_control(&mut rx).await {
        match &message {
            ControlMessage::StreamSettings { .. } => keyframe.store(true, std::sync::atomic::Ordering::Relaxed),
            // Sent back changed, so that both directions can be tested.
            ControlMessage::ClipboardText { text } => {
                let text = format!("{text} (from the PC)");
                DirectLinkSession::send_control(&mut tx, &ControlMessage::ClipboardText { text }).await.ok()?;
            }
            ControlMessage::FileTransferManifest { transfer_id, entries, total_bytes, .. } => {
                let entry = entries.first()?;
                let path = state.options.drop_dir.join(&entry.relative_path);
                let mut file = StreamingFileReceiver::create(path, *total_bytes, entry.blake3_root).ok()?;
                let mut stream = session.accept_p4_stream().await.ok()?;
                for _ in 0..entry.chunk_count {
                    let (header, data) = DirectLinkSession::recv_p4_chunk(&mut stream).await.ok()?;
                    file.write_chunk(header.chunk_index, &header.blake3_chunk_hash, &data).ok()?;
                }
                let saved = file.finalize();
                let result = ControlMessage::FileTransferResult {
                    transfer_id: *transfer_id,
                    ok: saved.is_ok(),
                    message: String::new(),
                };
                state.received().files.extend(saved);
                DirectLinkSession::send_control(&mut tx, &result).await.ok()?;
            }
            // Sent at once. A real host lets its user choose.
            ControlMessage::RequestFiles => {
                if let Some(path) = &state.options.file_to_send {
                    send_file(&session, &mut tx, path).await?;
                }
            }
            _ => {}
        }
        state.received().control.push(message);
    }
    Some(())
}

async fn send_file(session: &DirectLinkSession, tx: &mut quinn::SendStream, path: &std::path::Path) -> Option<()> {
    let manifest = hash_file_merkle(path, CHUNK_SIZE_BYTES).ok()?;
    let data = std::fs::read(path).ok()?;
    let transfer_id = [7; 16];
    let entry = FileManifestEntry {
        relative_path: path.file_name()?.to_string_lossy().into_owned(),
        size_bytes: manifest.file_size,
        blake3_root: manifest.merkle_root,
        chunk_count: manifest.chunk_hashes.len() as u32,
    };
    let message = ControlMessage::FileTransferManifest {
        transfer_id,
        entries: vec![entry],
        total_bytes: manifest.file_size,
        chunk_size_bytes: CHUNK_SIZE_BYTES as u32,
    };
    DirectLinkSession::send_control(tx, &message).await.ok()?;
    let (mut stream, _) = session.inner().open_bi().await.ok()?;
    for (i, (chunk, hash)) in data.chunks(CHUNK_SIZE_BYTES).zip(&manifest.chunk_hashes).enumerate() {
        let header = P4ChunkHeader {
            transfer_id,
            file_index: 0,
            chunk_index: i as u32,
            chunk_len: chunk.len() as u32,
            blake3_chunk_hash: *hash,
        };
        session.send_p4_chunk_paced(&mut stream, &header, chunk).await.ok()?;
    }
    stream.finish().ok()
}

async fn receive_datagrams(
    state: Arc<State>,
    session: DirectLinkSession,
    keyframe: Arc<std::sync::atomic::AtomicBool>,
) -> Option<()> {
    let mut input = InputReceiver::new();
    while let Ok((datagram, _)) = session.recv_datagram().await {
        match datagram {
            Datagram::P0Input(d) => state.received().input.extend(input.accept(&d)),
            Datagram::P2Feedback(f) if f.lost_frame_id.is_some() => {
                keyframe.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            _ => {}
        }
    }
    None
}

/// Small frames go out as datagrams and large ones on a stream, like on Windows.
async fn send_video(state: Arc<State>, session: DirectLinkSession, keyframe: Arc<std::sync::atomic::AtomicBool>) -> Option<()> {
    let (width, height) = state.options.size;
    let mut encoder = VideoToolboxEncoder::new(state.options.codec, width, height, 20_000_000)?;
    let fec = FrameFecEncoder::new(SHARD_BYTES);
    let mut stream = session.inner().open_uni().await.ok()?;
    let mut tick = tokio::time::interval(Duration::from_micros(16_667));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    for frame_id in 1u32.. {
        tick.tick().await;
        let key = keyframe.swap(false, std::sync::atomic::Ordering::Relaxed);
        let data = tokio::task::block_in_place(|| {
            encoder.encode_bgra(&test_picture(width as usize, height as usize, frame_id as usize), key)
        })?;
        let shards = (data.len() + 4).div_ceil(SHARD_BYTES);
        if !key && shards <= MAX_DATAGRAM_SHARDS {
            let parity = compute_parity_shards(shards, 0.03, 1.0);
            for shard in fec.encode_frame(0, frame_id, 0, VideoShardFlags(0), session.now_us(), &data, parity).ok()? {
                let _ = session.send_p2_video_shard(shard);
            }
        } else {
            let mut record = (data.len() as u32).to_le_bytes().to_vec();
            record.extend(frame_id.to_le_bytes());
            record.push(u8::from(key));
            record.extend(data);
            stream.write_all(&record).await.ok()?;
        }
    }
    None
}

/// Goes through all pointer shapes, one each second.
async fn send_pointer(session: DirectLinkSession) -> Option<()> {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    for seq in 0u32.. {
        tick.tick().await;
        let _ = session.send_p0_cursor(P0CursorDatagram {
            seq,
            send_ts_us: session.now_us(),
            monitor_id: 0,
            visible: true,
            locked_relative: false,
            norm_x: 0.0,
            norm_y: 0.0,
            shape_hash_short: [(seq % 14) as u8, 0, 0, 0, 0, 0, 0, 0],
        });
    }
    None
}

async fn send_tone(session: DirectLinkSession) -> Option<()> {
    let mut codec = LowDelayAudioCodec::new(FRAME_SAMPLES_5MS).ok()?;
    let mut tick = tokio::time::interval(Duration::from_millis(5));
    for seq in 0u32.. {
        tick.tick().await;
        let pcm: Vec<f32> = (0..FRAME_SAMPLES_5MS * CHANNELS)
            .map(|i| {
                let t = (u64::from(seq) * FRAME_SAMPLES_5MS as u64 + (i / CHANNELS) as u64) % u64::from(SAMPLE_RATE);
                (t as f32 * 440.0 * std::f32::consts::TAU / SAMPLE_RATE as f32).sin() * 0.05
            })
            .collect();
        let _ = session.send_p1_audio(P1AudioDatagram {
            is_client_mic: false,
            seq,
            send_ts_us: session.now_us(),
            pts_us: 0,
            opus_payload: codec.encode(&pcm).ok()?.into(),
        });
    }
    None
}

/// BGRA: a grey gradient with colour bars, fine lines and a moving square.
pub fn test_picture(w: usize, h: usize, t: usize) -> Vec<u8> {
    const BARS: [[u8; 4]; 6] =
        [[40, 40, 230, 255], [40, 200, 230, 255], [60, 190, 60, 255], [220, 190, 40, 255], [230, 80, 60, 255], [200, 60, 190, 255]];
    let mut out = Vec::with_capacity(w * h * 4);
    let (square, side) = (t * 6 % w, h / 6);
    for y in 0..h {
        for x in 0..w {
            out.extend(if y < h / 8 {
                BARS[x * BARS.len() / w]
            } else if (h / 2..h / 2 + side).contains(&y) && (x + w - square) % w < side {
                [255, 255, 255, 255]
            } else if y > h * 3 / 4 && x % 8 == 0 {
                [200, 200, 200, 255]
            } else {
                let v = (30 + x * 60 / w + y * 40 / h) as u8;
                [v.saturating_add(20), v, v, 255]
            });
        }
    }
    out
}
