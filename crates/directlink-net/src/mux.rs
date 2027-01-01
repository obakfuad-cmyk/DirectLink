use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use directlink_core::{LedbatPacer, OwdEstimator, MICRO_CHUNK_BYTES};
use directlink_crypto::{
    build_client_config, build_server_config, derive_sas_words, DeviceIdentity, PeerBook,
    TrustPolicy, SAS_EXPORTER_LABEL,
};
use directlink_proto::{
    decode_control_frame, encode_control_frame, ControlMessage, Datagram, P0CursorDatagram,
    P0InputDatagram, P1AudioDatagram, P2FeedbackDatagram, P2VideoShard, P4ChunkHeader,
    P4_CHUNK_HEADER_LEN,
};
use quinn::congestion::BbrConfig;
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{ClientConfig, Connection, Endpoint, EndpointConfig, RecvStream, SendStream, ServerConfig, TransportConfig, VarInt};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::sync::Mutex;

use crate::error::NetError;

/// Minimum pinned QUIC datagram payload floor enforced by DPLPMTUD.
pub const MIN_MTU_FLOOR: u16 = 1200;

/// Maximum DPLPMTUD target payload size.
pub const MAX_MTU_TARGET: u16 = 1400;

/// Create a tuned dual-mode UDP socket with generous OS buffers and DSCP EF/CS4 QoS marking.
pub fn bind_tuned_udp_socket(bind: SocketAddr) -> Result<std::net::UdpSocket, NetError> {
    let domain = if bind.is_ipv6() {
        Domain::IPV6
    } else {
        Domain::IPV4
    };
    let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = sock.set_send_buffer_size(4 * 1024 * 1024);
    let _ = sock.set_recv_buffer_size(4 * 1024 * 1024);
    // DSCP CS4 (32 << 2 = 0x80) best-effort interactive media QoS hint (may be ignored by Windows).
    if bind.is_ipv4() {
        let _ = sock.set_tos(0x80);
    }
    sock.set_nonblocking(true)?;
    sock.bind(&bind.into())?;
    Ok(sock.into())
}

/// Build DirectLink's low-latency QUIC `TransportConfig`:
/// - BBR congestion controller (immune to single-packet loss collapses)
/// - DPLPMTUD pinned to a 1200-byte minimum floor (never fragments media datagrams)
/// - Bounded stream receive windows so P4 never starves P0–P2
pub fn build_transport_config() -> Arc<TransportConfig> {
    let mut tc = TransportConfig::default();
    tc.congestion_controller_factory(Arc::new(BbrConfig::default()));
    tc.initial_mtu(MIN_MTU_FLOOR);
    tc.min_mtu(MIN_MTU_FLOOR);
    let mut mtu_disc = quinn::MtuDiscoveryConfig::default();
    mtu_disc.upper_bound(MAX_MTU_TARGET);
    tc.mtu_discovery_config(Some(mtu_disc));
    tc.datagram_send_buffer_size(1024 * 1024);
    tc.datagram_receive_buffer_size(Some(1024 * 1024));
    tc.stream_receive_window(VarInt::from_u32(4 * 1024 * 1024));
    tc.receive_window(VarInt::from_u32(8 * 1024 * 1024));
    tc.keep_alive_interval(Some(Duration::from_secs(2)));
    tc.max_idle_timeout(Some(VarInt::from_u32(10_000).into()));
    Arc::new(tc)
}

/// Build a mutual-TLS 1.3 `quinn::ServerConfig`.
pub fn make_quic_server_config(
    identity: &DeviceIdentity,
    peer_book: Arc<RwLock<PeerBook>>,
    policy: TrustPolicy,
) -> Result<ServerConfig, NetError> {
    let tls_cfg = build_server_config(identity, peer_book, policy)?;
    let quic_crypto = QuicServerConfig::try_from(tls_cfg)
        .map_err(|e| NetError::QuicConfig(e.to_string()))?;
    let mut srv = ServerConfig::with_crypto(Arc::new(quic_crypto));
    srv.transport_config(build_transport_config());
    Ok(srv)
}

/// Build a mutual-TLS 1.3 `quinn::ClientConfig`.
pub fn make_quic_client_config(
    identity: &DeviceIdentity,
    peer_book: Arc<RwLock<PeerBook>>,
    policy: TrustPolicy,
) -> Result<ClientConfig, NetError> {
    let tls_cfg = build_client_config(identity, peer_book, policy)?;
    let quic_crypto = QuicClientConfig::try_from(tls_cfg)
        .map_err(|e| NetError::QuicConfig(e.to_string()))?;
    let mut cli = ClientConfig::new(Arc::new(quic_crypto));
    cli.transport_config(build_transport_config());
    Ok(cli)
}

/// Single-socket QUIC endpoint hosting both incoming Host connections and outgoing Client dials.
pub struct DirectLinkEndpoint {
    endpoint: Endpoint,
    local_addr: SocketAddr,
}

impl DirectLinkEndpoint {
    /// Wrap an already-bound (and optionally hole-punched!) `std::net::UdpSocket`.
    pub fn from_udp_socket(
        socket: std::net::UdpSocket,
        server_config: Option<ServerConfig>,
    ) -> Result<Self, NetError> {
        let local_addr = socket.local_addr()?;
        let runtime = quinn::default_runtime()
            .ok_or_else(|| NetError::QuicConfig("no Tokio async runtime found".into()))?;
        let endpoint = Endpoint::new(EndpointConfig::default(), server_config, socket, runtime)?;
        Ok(Self {
            endpoint,
            local_addr,
        })
    }

    /// Bind a tuned UDP socket and create a `DirectLinkEndpoint`.
    pub fn bind(bind_addr: SocketAddr, server_config: Option<ServerConfig>) -> Result<Self, NetError> {
        let sock = bind_tuned_udp_socket(bind_addr)?;
        Self::from_udp_socket(sock, server_config)
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn inner(&self) -> &Endpoint {
        &self.endpoint
    }

    /// Accept the next incoming mutual-TLS 1.3 peer connection.
    pub async fn accept(&self) -> Result<DirectLinkSession, NetError> {
        let incoming = self
            .endpoint
            .accept()
            .await
            .ok_or_else(|| NetError::QuicConfig("endpoint closed".into()))?;
        let conn = incoming.await?;
        Ok(DirectLinkSession::new(conn))
    }

    /// Wait for the next connection attempt without running its handshake, so a slow or silent
    /// peer cannot hold up the accept loop. Returns `None` once the endpoint is closed.
    pub async fn accept_incoming(&self) -> Option<quinn::Incoming> {
        self.endpoint.accept().await
    }

    /// Complete the handshake for an attempt returned by [`Self::accept_incoming`].
    pub async fn handshake(
        incoming: quinn::Incoming,
        timeout: Duration,
    ) -> Result<DirectLinkSession, NetError> {
        let conn = tokio::time::timeout(timeout, incoming)
            .await
            .map_err(|_| NetError::QuicConfig("handshake timed out".into()))??;
        Ok(DirectLinkSession::new(conn))
    }

    /// Dial a remote peer over QUIC mutual TLS 1.3.
    pub async fn connect(
        &self,
        remote_addr: SocketAddr,
        client_config: ClientConfig,
    ) -> Result<DirectLinkSession, NetError> {
        let conn = self
            .endpoint
            .connect_with(client_config, remote_addr, "directlink.local")?
            .await?;
        Ok(DirectLinkSession::new(conn))
    }

    pub fn close(&self) {
        self.endpoint.close(VarInt::from_u32(0), b"shutdown");
    }
}

/// Active single-socket QUIC session enforcing the 5 strict priority lanes (`P0`–`P4`).
#[derive(Clone)]
pub struct DirectLinkSession {
    conn: Connection,
    origin: Instant,
    owd: Arc<Mutex<OwdEstimator>>,
    pacer: Arc<Mutex<LedbatPacer>>,
}

impl DirectLinkSession {
    pub fn new(conn: Connection) -> Self {
        Self {
            conn,
            origin: Instant::now(),
            owd: Arc::new(Mutex::new(OwdEstimator::default())),
            pacer: Arc::new(Mutex::new(LedbatPacer::new())),
        }
    }

    pub fn inner(&self) -> &Connection {
        &self.conn
    }

    pub fn remote_address(&self) -> SocketAddr {
        self.conn.remote_address()
    }

    pub fn rtt(&self) -> Duration {
        self.conn.rtt()
    }

    /// Monotonic microsecond clock anchored to session start.
    pub fn now_us(&self) -> u64 {
        self.origin.elapsed().as_micros() as u64
    }

    /// Derive the MITM-proof 6-word SAS code bound directly to this QUIC TLS 1.3 session.
    pub fn derive_sas(
        &self,
        local_pubkey: &[u8; 32],
        remote_pubkey: &[u8; 32],
    ) -> Result<[&'static str; 6], NetError> {
        let mut exporter = [0u8; 32];
        self.conn
            .export_keying_material(&mut exporter, SAS_EXPORTER_LABEL, &[])
            .map_err(|_| NetError::QuicConfig("TLS keying material export failed".into()))?;
        Ok(derive_sas_words(&exporter, local_pubkey, remote_pubkey)?)
    }

    // ---- Lane P0: Input & Hardware Cursor (Unreliable Datagram) ----

    pub fn send_p0_input(&self, msg: P0InputDatagram) -> Result<(), NetError> {
        let mut buf = BytesMut::with_capacity(128);
        Datagram::P0Input(msg).encode(&mut buf)?;
        self.conn.send_datagram(buf.freeze())?;
        Ok(())
    }

    pub fn send_p0_cursor(&self, msg: P0CursorDatagram) -> Result<(), NetError> {
        let mut buf = BytesMut::with_capacity(32);
        Datagram::P0Cursor(msg).encode(&mut buf)?;
        self.conn.send_datagram(buf.freeze())?;
        Ok(())
    }

    // ---- Lane P1: Real-Time Audio (Unreliable Datagram) ----

    pub fn send_p1_audio(&self, msg: P1AudioDatagram) -> Result<(), NetError> {
        let mut buf = BytesMut::with_capacity(32 + msg.opus_payload.len());
        Datagram::P1Audio(msg).encode(&mut buf)?;
        self.conn.send_datagram(buf.freeze())?;
        Ok(())
    }

    // ---- Lane P2: Video Shards & Feedback (Unreliable Datagram) ----

    pub fn send_p2_video_shard(&self, shard: P2VideoShard) -> Result<(), NetError> {
        let mut buf = BytesMut::with_capacity(24 + shard.payload.len());
        Datagram::P2Video(shard).encode(&mut buf)?;
        self.conn.send_datagram(buf.freeze())?;
        Ok(())
    }

    pub fn send_p2_feedback(&self, fb: P2FeedbackDatagram) -> Result<(), NetError> {
        let mut buf = BytesMut::with_capacity(64 + fb.nack_shards.len() * 6);
        Datagram::P2Feedback(fb).encode(&mut buf)?;
        self.conn.send_datagram(buf.freeze())?;
        Ok(())
    }

    /// Receive the next unreliable datagram (`P0`–`P2`), updating the OWD estimator on timestamped lanes.
    pub async fn recv_datagram(&self) -> Result<(Datagram, i64), NetError> {
        // Only connection loss ends the receive loop. A datagram that fails to parse is skipped.
        let (dgram, recv_ts) = loop {
            let raw = self.conn.read_datagram().await?;
            if let Ok(d) = Datagram::decode(&raw) {
                break (d, self.now_us());
            }
        };

        let sender_ts = match &dgram {
            Datagram::P0Input(p) => Some(p.send_ts_us),
            Datagram::P0Cursor(c) => Some(c.send_ts_us),
            Datagram::P1Audio(a) => Some(a.send_ts_us),
            Datagram::P2Video(v) => Some(v.header.send_ts_us),
            Datagram::P2Feedback(_) => None,
        };

        let queuing_delay_us = if let Some(ts) = sender_ts {
            self.owd.lock().await.on_packet(ts, recv_ts).queuing_delay_us
        } else {
            0
        };

        Ok((dgram, queuing_delay_us))
    }

    /// Feed receiver-computed OWD gradient & video loss signals into the LEDBAT++ P4 pacer.
    pub async fn on_congestion_feedback(
        &self,
        queuing_delay_us: i64,
        video_loss_detected: bool,
        video_idle: bool,
    ) {
        let now = self.now_us();
        self.pacer
            .lock()
            .await
            .on_feedback(now, queuing_delay_us, video_loss_detected, video_idle);
    }

    pub async fn is_p4_paused(&self) -> bool {
        self.pacer.lock().await.is_paused()
    }

    // ---- Lane P3: Reliable Control Stream ----

    pub async fn open_control_stream(&self) -> Result<(SendStream, RecvStream), NetError> {
        Ok(self.conn.open_bi().await?)
    }

    pub async fn accept_control_stream(&self) -> Result<(SendStream, RecvStream), NetError> {
        Ok(self.conn.accept_bi().await?)
    }

    pub async fn send_control(send: &mut SendStream, msg: &ControlMessage) -> Result<(), NetError> {
        let frame = encode_control_frame(msg)?;
        send.write_all(&frame).await?;
        Ok(())
    }

    pub async fn recv_control(recv: &mut RecvStream) -> Result<ControlMessage, NetError> {
        Self::recv_control_limited(recv, directlink_proto::MAX_CONTROL_FRAME_BYTES).await
    }

    /// Like [`Self::recv_control`] with a caller-chosen size cap, for peers not yet authorized.
    pub async fn recv_control_limited(
        recv: &mut RecvStream,
        max_bytes: usize,
    ) -> Result<ControlMessage, NetError> {
        let mut len_buf = [0u8; 4];
        recv.read_exact(&mut len_buf).await?;
        let payload_len = u32::from_le_bytes(len_buf) as usize;
        if payload_len > max_bytes {
            return Err(NetError::Proto(directlink_proto::ProtoError::PayloadTooLarge {
                len: payload_len,
                max: max_bytes,
            }));
        }
        let mut full = Vec::with_capacity(4 + payload_len);
        full.extend_from_slice(&len_buf);
        full.resize(4 + payload_len, 0);
        recv.read_exact(&mut full[4..]).await?;
        let (msg, _) = decode_control_frame(&full)?;
        Ok(msg)
    }

    // ---- Lane P4: Scavenger Reliable Streams (LEDBAT++ 8 KiB micro-chunk paced) ----

    pub async fn open_p4_stream(&self) -> Result<SendStream, NetError> {
        Ok(self.conn.open_uni().await?)
    }

    pub async fn accept_p4_stream(&self) -> Result<RecvStream, NetError> {
        Ok(self.conn.accept_uni().await?)
    }

    /// Write a P4 file chunk strictly in **8 KiB micro-chunks** paced by `LedbatPacer`.
    /// Never dumps large buffers into `quinn::SendStream`.
    pub async fn send_p4_chunk_paced(
        &self,
        stream: &mut SendStream,
        header: &P4ChunkHeader,
        payload: &[u8],
    ) -> Result<(), NetError> {
        let hdr_bytes = header.encode()?;
        stream.write_all(&hdr_bytes).await?;

        let mut offset = 0usize;
        while offset < payload.len() {
            let allow = {
                let now = self.now_us();
                let mut pacer = self.pacer.lock().await;
                let budget = pacer.poll_send_budget(now);
                if budget == 0 {
                    0
                } else {
                    let take = (payload.len() - offset).min(MICRO_CHUNK_BYTES).min(budget);
                    pacer.on_bytes_sent(now, take);
                    take
                }
            };

            if allow == 0 {
                // Yield immediately to P0–P2 while waiting for congestion delay to clear.
                tokio::time::sleep(Duration::from_millis(1)).await;
                continue;
            }

            stream.write_all(&payload[offset..offset + allow]).await?;
            let now = self.now_us();
            self.pacer.lock().await.on_bytes_acked(now, allow);
            offset += allow;
        }
        Ok(())
    }

    /// Read a single P4 chunk header + payload from a unidirectional stream.
    pub async fn recv_p4_chunk(stream: &mut RecvStream) -> Result<(P4ChunkHeader, Vec<u8>), NetError> {
        let mut hdr_buf = [0u8; P4_CHUNK_HEADER_LEN];
        stream.read_exact(&mut hdr_buf).await?;
        let header = P4ChunkHeader::decode(&hdr_buf)?;
        let mut data = vec![0u8; header.chunk_len as usize];
        stream.read_exact(&mut data).await?;
        Ok((header, data))
    }

    pub fn close(&self) {
        self.conn.close(VarInt::from_u32(0), b"bye");
    }
}
