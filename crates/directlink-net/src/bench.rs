use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use directlink_crypto::{DeviceIdentity, PeerBook, TrustPolicy};
use directlink_proto::{
    Datagram, InputEvent, P0InputDatagram, P1AudioDatagram, P2FeedbackDatagram, P2VideoShard,
    P2VideoShardHeader, P4ChunkHeader, VideoShardFlags,
};
use smallvec::smallvec;
use tokio::net::UdpSocket;

use crate::error::NetError;
use crate::mux::{make_quic_client_config, make_quic_server_config, DirectLinkEndpoint};

/// Results from the 5-lane QUIC priority & bufferbloat benchmark.
#[derive(Debug, Clone)]
pub struct NetBenchReport {
    pub p0_sent: usize,
    pub p0_received: usize,
    pub p0_p50_us: u64,
    pub p0_p99_us: u64,
    pub p1_received: usize,
    pub p2_received: usize,
    pub p4_bytes_transferred: usize,
    pub elapsed: Duration,
    pub sas_match: bool,
}

/// Optional artificial delay / rate-limiting UDP proxy between client and host
/// to prove P0–P2 stay responsive while P4 transfers bulk data.
pub struct DelayProxy {
    client_facing_addr: SocketAddr,
    stop_tx: tokio::sync::oneshot::Sender<()>,
}

impl DelayProxy {
    pub fn addr(&self) -> SocketAddr {
        self.client_facing_addr
    }

    pub async fn spawn(upstream_host: SocketAddr, extra_delay: Duration) -> Result<Self, NetError> {
        let client_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
        let upstream_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
        let client_facing_addr = client_sock.local_addr()?;
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel();
        let last_client: Arc<tokio::sync::RwLock<Option<SocketAddr>>> =
            Arc::new(tokio::sync::RwLock::new(None));

        let c_in = Arc::clone(&client_sock);
        let u_out = Arc::clone(&upstream_sock);
        let lc = Arc::clone(&last_client);

        let u_in = Arc::clone(&upstream_sock);
        let c_out = Arc::clone(&client_sock);
        let lc2 = Arc::clone(&last_client);

        tokio::spawn(async move {
            let mut cbuf = [0u8; 2048];
            let mut ubuf = [0u8; 2048];
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    res = c_in.recv_from(&mut cbuf) => {
                        if let Ok((n, from)) = res {
                            *lc.write().await = Some(from);
                            if !extra_delay.is_zero() {
                                let data = cbuf[..n].to_vec();
                                let uo = Arc::clone(&u_out);
                                tokio::spawn(async move {
                                    tokio::time::sleep(extra_delay).await;
                                    let _ = uo.send_to(&data, upstream_host).await;
                                });
                            } else {
                                let _ = u_out.send_to(&cbuf[..n], upstream_host).await;
                            }
                        }
                    }
                    res = u_in.recv_from(&mut ubuf) => {
                        if let Ok((n, _from)) = res {
                            if let Some(dst) = *lc2.read().await {
                                if !extra_delay.is_zero() {
                                    let data = ubuf[..n].to_vec();
                                    let co = Arc::clone(&c_out);
                                    tokio::spawn(async move {
                                        tokio::time::sleep(extra_delay).await;
                                        let _ = co.send_to(&data, dst).await;
                                    });
                                } else {
                                    let _ = c_out.send_to(&ubuf[..n], dst).await;
                                }
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            client_facing_addr,
            stop_tx,
        })
    }

    pub fn stop(self) {
        let _ = self.stop_tx.send(());
    }
}

/// Run an automated end-to-end 5-lane mutual-TLS 1.3 QUIC benchmark (`P0` + `P1` + `P2` + `P4`).
pub async fn run_five_lane_benchmark(
    p0_count: usize,
    p4_total_bytes: usize,
    proxy_delay: Duration,
) -> Result<NetBenchReport, NetError> {
    let host_id = DeviceIdentity::generate();
    let client_id = DeviceIdentity::generate();

    let host_book = Arc::new(RwLock::new(PeerBook::new()));
    let client_book = Arc::new(RwLock::new(PeerBook::new()));

    let srv_cfg = make_quic_server_config(&host_id, host_book, TrustPolicy::Pinned(client_id.peer_id()))?;
    let cli_cfg = make_quic_client_config(&client_id, client_book, TrustPolicy::Pinned(host_id.peer_id()))?;

    let host_ep = DirectLinkEndpoint::bind("127.0.0.1:0".parse().expect("loopback"), Some(srv_cfg))?;
    let client_ep = DirectLinkEndpoint::bind("127.0.0.1:0".parse().expect("loopback"), None)?;

    let proxy = if !proxy_delay.is_zero() {
        Some(DelayProxy::spawn(host_ep.local_addr(), proxy_delay).await?)
    } else {
        None
    };
    let dial_addr = proxy.as_ref().map_or_else(|| host_ep.local_addr(), DelayProxy::addr);

    let host_task = tokio::spawn(async move { host_ep.accept().await });
    let client_sess = client_ep.connect(dial_addr, cli_cfg).await?;
    let host_sess = host_task
        .await
        .map_err(|e| NetError::QuicConfig(e.to_string()))??;

    let client_sas = client_sess.derive_sas(&client_id.public_key_bytes(), &host_id.public_key_bytes())?;
    let host_sas = host_sess.derive_sas(&host_id.public_key_bytes(), &client_id.public_key_bytes())?;
    let sas_match = client_sas == host_sas;

    let start = Instant::now();
    let shared_epoch = Instant::now();
    let chunk_size = 64 * 1024usize;
    let p4_chunks = p4_total_bytes.div_ceil(chunk_size);
    let p4_payload = vec![0x5Au8; chunk_size];
    let p4_hash = *blake3::hash(&p4_payload).as_bytes();

    // Host receiver task draining P0, P1, P2 datagrams, measuring true one-way latency on shared epoch,
    // and feeding live OWD reports back to the client's LEDBAT++ P4 pacer.
    let recv_sess = host_sess.clone();
    let expected_p0 = p0_count;
    let dgram_recv_task = tokio::spawn(async move {
        let mut p0_delays: Vec<u64> = Vec::with_capacity(expected_p0);
        let mut p1_rx = 0usize;
        let mut p2_rx = 0usize;
        let mut fb_counter = 0u32;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while p0_delays.len() < expected_p0 && tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(500), recv_sess.recv_datagram()).await {
                Ok(Ok((dgram, owd))) => {
                    fb_counter = fb_counter.wrapping_add(1);
                    if owd >= 2_000 || fb_counter % 8 == 0 {
                        let _ = recv_sess.send_p2_feedback(P2FeedbackDatagram {
                            send_ts_us: shared_epoch.elapsed().as_micros() as u64,
                            echo_host_ts_us: 0,
                            owd_gradient_us: owd.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
                            acked_ltr_mask: 0,
                            lost_frame_id: None,
                            nack_shards: smallvec![],
                        });
                    }
                    match dgram {
                        Datagram::P0Input(p0) => {
                            let arrival = shared_epoch.elapsed().as_micros() as u64;
                            p0_delays.push(arrival.saturating_sub(p0.send_ts_us));
                        }
                        Datagram::P1Audio(_) => p1_rx += 1,
                        Datagram::P2Video(_) => p2_rx += 1,
                        _ => {}
                    }
                }
                _ => break,
            }
        }
        (p0_delays, p1_rx, p2_rx)
    });

    // Client feedback task applying live OWD reports into LedbatPacer
    let fb_sess = client_sess.clone();
    let client_fb_task = tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(200), fb_sess.recv_datagram()).await {
                Ok(Ok((Datagram::P2Feedback(fb), _))) => {
                    fb_sess
                        .on_congestion_feedback(i64::from(fb.owd_gradient_us), false, false)
                        .await;
                }
                Ok(Ok(_)) => {}
                _ => break,
            }
        }
    });

    // Host P4 receiver task
    let p4_recv_sess = host_sess.clone();
    let p4_recv_task = tokio::spawn(async move {
        let mut received_bytes = 0usize;
        if let Ok(mut stream) = p4_recv_sess.accept_p4_stream().await {
            for _ in 0..p4_chunks {
                match directlink_net_recv_p4_helper(&mut stream).await {
                    Ok((_, data)) => received_bytes += data.len(),
                    Err(_) => break,
                }
            }
        }
        received_bytes
    });

    // Client P4 bulk sender task (LEDBAT++ paced in 8 KiB micro-chunks)
    let p4_send_sess = client_sess.clone();
    let p4_send_task = tokio::spawn(async move {
        let mut stream = p4_send_sess.open_p4_stream().await?;
        for idx in 0..p4_chunks {
            let hdr = P4ChunkHeader {
                transfer_id: [0x22; 16],
                file_index: 0,
                chunk_index: idx as u32,
                chunk_len: chunk_size as u32,
                blake3_chunk_hash: p4_hash,
            };
            p4_send_sess
                .send_p4_chunk_paced(&mut stream, &hdr, &p4_payload)
                .await?;
        }
        let _ = stream.finish();
        Ok::<(), NetError>(())
    });

    // Client concurrent P0 (1000 Hz) + P1 (every 5th tick) + P2 burst sender
    let mut ticker = tokio::time::interval(Duration::from_millis(1));
    for i in 0..p0_count {
        ticker.tick().await;
        let ts = shared_epoch.elapsed().as_micros() as u64;
        let _ = client_sess.send_p0_input(P0InputDatagram {
            seq: i as u32,
            send_ts_us: ts,
            prev_delta_count: 1,
            events: smallvec![InputEvent::MouseMoveRel { dx: 1, dy: 0 }],
        });
        if i % 5 == 0 {
            let _ = client_sess.send_p1_audio(P1AudioDatagram {
                is_client_mic: false,
                seq: (i / 5) as u32,
                send_ts_us: ts,
                pts_us: ts,
                opus_payload: Bytes::from_static(&[0x11; 160]),
            });
        }
        if i % 8 == 0 {
            let _ = client_sess.send_p2_video_shard(P2VideoShard {
                header: P2VideoShardHeader {
                    track_id: 0,
                    frame_id: (i / 8) as u32,
                    ltr_slot: 0,
                    flags: VideoShardFlags(0),
                    shard_idx: 0,
                    data_shards_k: 1,
                    total_shards_n: 1,
                    send_ts_us: ts,
                },
                payload: Bytes::from_static(&[0x22; 1100]),
            });
        }
    }

    // Video bursts complete -> signal 0-FPS idle so LEDBAT++ lets P4 saturate to finish cleanly.
    client_sess.on_congestion_feedback(0, false, true).await;

    let _ = p4_send_task.await;
    let p4_bytes_transferred = p4_recv_task.await.unwrap_or(0);
    let (mut p0_delays, p1_received, p2_received) = dgram_recv_task
        .await
        .unwrap_or_else(|_| (Vec::new(), 0, 0));
    client_fb_task.abort();

    let p0_received = p0_delays.len();
    p0_delays.sort_unstable();
    let p0_p50_us = p0_delays
        .get(p0_received / 2)
        .copied()
        .unwrap_or(0);
    let p0_p99_us = p0_delays
        .get((p0_received.saturating_mul(99)) / 100)
        .copied()
        .unwrap_or(0);

    client_sess.close();
    host_sess.close();
    if let Some(p) = proxy {
        p.stop();
    }

    Ok(NetBenchReport {
        p0_sent: p0_count,
        p0_received,
        p0_p50_us,
        p0_p99_us,
        p1_received,
        p2_received,
        p4_bytes_transferred,
        elapsed: start.elapsed(),
        sas_match,
    })
}

async fn directlink_net_recv_p4_helper(
    stream: &mut quinn::RecvStream,
) -> Result<(P4ChunkHeader, Vec<u8>), NetError> {
    crate::mux::DirectLinkSession::recv_p4_chunk(stream).await
}
