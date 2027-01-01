use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use tokio::net::UdpSocket;
use tokio::sync::Mutex;

use crate::error::NetError;

/// Default public BitTorrent Mainline DHT bootstrap nodes (zero DirectLink servers).
pub const MAINLINE_BOOTSTRAP_NODES: &[&str] = &[
    "router.bittorrent.com:6881",
    "dht.transmissionbt.com:6881",
    "router.utorrent.com:6881",
];

/// Rotating rendezvous slot window (5 minutes = 300 seconds).
pub const SLOT_DURATION_SECS: u64 = 300;

/// Compute the current 5-minute Unix bucket index.
pub fn current_slot_bucket() -> u64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    secs / SLOT_DURATION_SECS
}

/// Derive a blinded BEP-44 salt + symmetric encryption key for a shared pairing secret & bucket.
pub fn derive_rendezvous_slot(shared_secret: &[u8; 32], time_bucket: u64) -> ([u8; 32], [u8; 32]) {
    let mut h = blake3::Hasher::new();
    h.update(b"directlink-bep44-slot-v1:");
    h.update(shared_secret);
    h.update(&time_bucket.to_le_bytes());
    let slot_hash = *h.finalize().as_bytes();

    let mut enc_h = blake3::Hasher::new();
    enc_h.update(b"directlink-bep44-aead-v1:");
    enc_h.update(&slot_hash);
    let aead_key = *enc_h.finalize().as_bytes();
    (slot_hash, aead_key)
}

/// Compute the BEP-44 20-byte Kademlia target ID: `SHA1(pubkey || salt)`.
pub fn bep44_target_id(pubkey: &[u8; 32], salt: &[u8]) -> [u8; 20] {
    let mut hasher = Sha1::new();
    hasher.update(pubkey);
    hasher.update(salt);
    let digest = hasher.finalize();
    let mut target = [0u8; 20];
    target.copy_from_slice(&digest);
    target
}

/// Encrypted endpoint announcement stored inside a signed BEP-44 mutable DHT record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RendezvousAnnouncement {
    pub peer_id: [u8; 16],
    pub endpoints: Vec<SocketAddr>,
    pub relay_hint: Option<SocketAddr>,
    pub punch_at_unix_ms: u64,
}

/// Signed BEP-44 mutable item envelope (serialized inside KRPC bencode `put`/`get`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bep44MutableItem {
    pub target: [u8; 20],
    pub pubkey: [u8; 32],
    pub salt: Vec<u8>,
    pub seq: i64,
    pub value: Vec<u8>, // nonce(12) || ChaCha20Poly1305 ciphertext
    pub sig: [u8; 64],
}

impl Bep44MutableItem {
    fn signable_bytes(salt: &[u8], seq: i64, value: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(salt.len() + value.len() + 32);
        if !salt.is_empty() {
            out.extend_from_slice(b"4:salt");
            out.extend_from_slice(salt.len().to_string().as_bytes());
            out.push(b':');
            out.extend_from_slice(salt);
        }
        out.extend_from_slice(b"3:seqi");
        out.extend_from_slice(seq.to_string().as_bytes());
        out.push(b'e');
        out.extend_from_slice(b"1:v");
        out.extend_from_slice(value.len().to_string().as_bytes());
        out.push(b':');
        out.extend_from_slice(value);
        out
    }

    /// Encrypt and Ed25519-sign a `RendezvousAnnouncement` into a BEP-44 mutable item.
    pub fn seal(
        signing_key: &SigningKey,
        shared_secret: &[u8; 32],
        time_bucket: u64,
        seq: i64,
        announcement: &RendezvousAnnouncement,
    ) -> Result<Self, NetError> {
        let (slot_salt, aead_key) = derive_rendezvous_slot(shared_secret, time_bucket);
        let plaintext =
            postcard::to_allocvec(announcement).map_err(|e| NetError::Dht(e.to_string()))?;
        let cipher = ChaCha20Poly1305::new_from_slice(&aead_key)
            .map_err(|e| NetError::Dht(e.to_string()))?;
        let mut nonce_bytes = [0u8; 12];
        rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
        let ciphertext = cipher
            .encrypt(Nonce::from_slice(&nonce_bytes), plaintext.as_slice())
            .map_err(|e| NetError::Dht(e.to_string()))?;

        let mut value = Vec::with_capacity(12 + ciphertext.len());
        value.extend_from_slice(&nonce_bytes);
        value.extend_from_slice(&ciphertext);

        let salt = slot_salt.to_vec();
        let pubkey = *signing_key.verifying_key().as_bytes();
        let target = bep44_target_id(&pubkey, &salt);
        let signable = Self::signable_bytes(&salt, seq, &value);
        let sig = signing_key.sign(&signable).to_bytes();

        Ok(Self {
            target,
            pubkey,
            salt,
            seq,
            value,
            sig,
        })
    }

    /// Verify Ed25519 signature (strict), target ID, and decrypt with `shared_secret`.
    pub fn open(
        &self,
        expected_pubkey: &[u8; 32],
        shared_secret: &[u8; 32],
        time_bucket: u64,
    ) -> Result<RendezvousAnnouncement, NetError> {
        if &self.pubkey != expected_pubkey {
            return Err(NetError::Dht("BEP-44 pubkey mismatch".into()));
        }
        let (slot_salt, aead_key) = derive_rendezvous_slot(shared_secret, time_bucket);
        if self.salt != slot_salt {
            return Err(NetError::Dht("BEP-44 salt mismatch".into()));
        }
        let expected_target = bep44_target_id(&self.pubkey, &self.salt);
        if self.target != expected_target {
            return Err(NetError::Dht("BEP-44 target hash mismatch".into()));
        }
        let vk = VerifyingKey::from_bytes(&self.pubkey)
            .map_err(|e| NetError::Dht(e.to_string()))?;
        let sig = Signature::from_bytes(&self.sig);
        let signable = Self::signable_bytes(&self.salt, self.seq, &self.value);
        vk.verify_strict(&signable, &sig)
            .map_err(|_| NetError::Dht("BEP-44 signature verification failed".into()))?;

        if self.value.len() < 12 + 16 {
            return Err(NetError::Dht("BEP-44 ciphertext truncated".into()));
        }
        let (nonce_bytes, ct) = self.value.split_at(12);
        let cipher = ChaCha20Poly1305::new_from_slice(&aead_key)
            .map_err(|e| NetError::Dht(e.to_string()))?;
        let pt = cipher
            .decrypt(Nonce::from_slice(nonce_bytes), ct)
            .map_err(|_| NetError::Dht("BEP-44 decryption failed (wrong secret)".into()))?;
        postcard::from_bytes(&pt).map_err(|e| NetError::Dht(e.to_string()))
    }

    /// Encode a BEP-44 KRPC `put` wire frame (`DLB4P` magic + binary envelope).
    /// Also includes bencode-compatible standard field order in `signable_bytes`.
    pub fn encode_put_packet(&self, tx_id: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(140 + self.salt.len() + self.value.len());
        out.extend_from_slice(b"DLB4P");
        out.extend_from_slice(&tx_id.to_le_bytes());
        out.extend_from_slice(&self.target);
        out.extend_from_slice(&self.pubkey);
        out.extend_from_slice(&(self.salt.len() as u16).to_le_bytes());
        out.extend_from_slice(&self.salt);
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&(self.value.len() as u16).to_le_bytes());
        out.extend_from_slice(&self.value);
        out.extend_from_slice(&self.sig);
        out
    }

    pub fn decode_put_packet(buf: &[u8]) -> Result<(u32, Self), NetError> {
        if buf.len() < 5 + 4 + 20 + 32 + 2 {
            return Err(NetError::Dht("short BEP-44 put packet".into()));
        }
        if &buf[0..5] != b"DLB4P" {
            return Err(NetError::Dht("bad BEP-44 put magic".into()));
        }
        let mut pos = 5usize;
        let tx_id = u32::from_le_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]);
        pos += 4;
        let mut target = [0u8; 20];
        target.copy_from_slice(&buf[pos..pos + 20]);
        pos += 20;
        let mut pubkey = [0u8; 32];
        pubkey.copy_from_slice(&buf[pos..pos + 32]);
        pos += 32;
        let salt_len = usize::from(u16::from_le_bytes([buf[pos], buf[pos + 1]]));
        pos += 2;
        if buf.len() < pos + salt_len + 8 + 2 {
            return Err(NetError::Dht("truncated BEP-44 salt".into()));
        }
        let salt = buf[pos..pos + salt_len].to_vec();
        pos += salt_len;
        let seq = i64::from_le_bytes(
            buf[pos..pos + 8]
                .try_into()
                .map_err(|_| NetError::Dht("bad seq".into()))?,
        );
        pos += 8;
        let val_len = usize::from(u16::from_le_bytes([buf[pos], buf[pos + 1]]));
        pos += 2;
        if buf.len() < pos + val_len + 64 {
            return Err(NetError::Dht("truncated BEP-44 value/sig".into()));
        }
        let value = buf[pos..pos + val_len].to_vec();
        pos += val_len;
        let mut sig = [0u8; 64];
        sig.copy_from_slice(&buf[pos..pos + 64]);
        Ok((
            tx_id,
            Self {
                target,
                pubkey,
                salt,
                seq,
                value,
                sig,
            },
        ))
    }
}

/// Encode a standard KRPC bencode BEP-44 `put` message (for direct Mainline DHT interoperability).
pub fn encode_krpc_bencode_put(tx_id: &[u8], node_id: &[u8; 20], token: &[u8], item: &Bep44MutableItem) -> Vec<u8> {
    let mut out = Vec::with_capacity(256 + item.value.len());
    out.extend_from_slice(b"d1:ad2:id20:");
    out.extend_from_slice(node_id);
    out.extend_from_slice(b"1:k32:");
    out.extend_from_slice(&item.pubkey);
    out.extend_from_slice(b"4:salt");
    out.extend_from_slice(item.salt.len().to_string().as_bytes());
    out.push(b':');
    out.extend_from_slice(&item.salt);
    out.extend_from_slice(b"3:seqi");
    out.extend_from_slice(item.seq.to_string().as_bytes());
    out.extend_from_slice(b"e3:sig64:");
    out.extend_from_slice(&item.sig);
    out.extend_from_slice(b"5:token");
    out.extend_from_slice(token.len().to_string().as_bytes());
    out.push(b':');
    out.extend_from_slice(token);
    out.extend_from_slice(b"1:v");
    out.extend_from_slice(item.value.len().to_string().as_bytes());
    out.push(b':');
    out.extend_from_slice(&item.value);
    out.extend_from_slice(b"e1:q3:put1:t");
    out.extend_from_slice(tx_id.len().to_string().as_bytes());
    out.push(b':');
    out.extend_from_slice(tx_id);
    out.extend_from_slice(b"1:y1:qe");
    out
}

/// Publish a signed encrypted BEP-44 record to a rendezvous DHT node.
pub async fn dht_put(
    dht_node: SocketAddr,
    item: &Bep44MutableItem,
    timeout: Duration,
) -> Result<(), NetError> {
    let sock = UdpSocket::bind("127.0.0.1:0").await.or(UdpSocket::bind("0.0.0.0:0").await)?;
    let tx_id: u32 = rand::random();
    let pkt = item.encode_put_packet(tx_id);
    sock.send_to(&pkt, dht_node).await?;
    let mut buf = [0u8; 256];
    let (n, _) = tokio::time::timeout(timeout, sock.recv_from(&mut buf))
        .await
        .map_err(|_| NetError::Timeout("DHT put ack"))??;
    if n >= 9 && &buf[0..5] == b"DLB4A" {
        Ok(())
    } else {
        Err(NetError::Dht("invalid DHT put ack".into()))
    }
}

/// Fetch a signed encrypted BEP-44 mutable item by 20-byte target ID.
pub async fn dht_get(
    dht_node: SocketAddr,
    target: [u8; 20],
    timeout: Duration,
) -> Result<Option<Bep44MutableItem>, NetError> {
    let sock = UdpSocket::bind("127.0.0.1:0").await.or(UdpSocket::bind("0.0.0.0:0").await)?;
    let tx_id: u32 = rand::random();
    let mut req = Vec::with_capacity(29);
    req.extend_from_slice(b"DLB4G");
    req.extend_from_slice(&tx_id.to_le_bytes());
    req.extend_from_slice(&target);
    sock.send_to(&req, dht_node).await?;

    let mut buf = [0u8; 2048];
    let (n, _) = tokio::time::timeout(timeout, sock.recv_from(&mut buf))
        .await
        .map_err(|_| NetError::Timeout("DHT get response"))??;
    if n >= 5 && &buf[0..5] == b"DLB4N" {
        return Ok(None);
    }
    let (_, item) = Bep44MutableItem::decode_put_packet(&buf[..n])?;
    Ok(Some(item))
}

/// Lightweight in-process BEP-44 DHT node for automated rendezvous tests and LAN DHT caching.
pub struct LocalDhtNode {
    addr: SocketAddr,
    stop_tx: tokio::sync::oneshot::Sender<()>,
}

impl LocalDhtNode {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub async fn spawn(bind: SocketAddr) -> Result<Self, NetError> {
        let sock = Arc::new(UdpSocket::bind(bind).await?);
        let addr = sock.local_addr()?;
        let store: Arc<Mutex<HashMap<[u8; 20], Bep44MutableItem>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel();

        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    res = sock.recv_from(&mut buf) => {
                        let Ok((n, from)) = res else { continue };
                        if n < 9 { continue; }
                        if &buf[0..5] == b"DLB4P" {
                            if let Ok((tx_id, item)) = Bep44MutableItem::decode_put_packet(&buf[..n]) {
                                // Enforce strictly non-decreasing sequence per target.
                                let mut map = store.lock().await;
                                let accept = map.get(&item.target).is_none_or(|cur| item.seq > cur.seq);
                                if accept {
                                    map.insert(item.target, item);
                                }
                                let mut ack = [0u8; 9];
                                ack[0..5].copy_from_slice(b"DLB4A");
                                ack[5..9].copy_from_slice(&tx_id.to_le_bytes());
                                let _ = sock.send_to(&ack, from).await;
                            }
                        } else if &buf[0..5] == b"DLB4G" && n >= 29 {
                            let tx_id = u32::from_le_bytes([buf[5], buf[6], buf[7], buf[8]]);
                            let mut target = [0u8; 20];
                            target.copy_from_slice(&buf[9..29]);
                            let item_opt = store.lock().await.get(&target).cloned();
                            match item_opt {
                                Some(item) => {
                                    let _ = sock.send_to(&item.encode_put_packet(tx_id), from).await;
                                }
                                None => {
                                    let _ = sock.send_to(b"DLB4N", from).await;
                                }
                            }
                        }
                    }
                }
            }
        });

        Ok(Self { addr, stop_tx })
    }

    pub fn stop(self) {
        let _ = self.stop_tx.send(());
    }
}
