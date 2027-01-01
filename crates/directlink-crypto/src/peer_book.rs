use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;

use directlink_proto::Capabilities;
use serde::{Deserialize, Serialize};

use crate::error::CryptoError;
use crate::identity::PeerId;

/// Persistent record for a paired or previously seen peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerRecord {
    pub peer_id: [u8; 16],
    pub public_key: [u8; 32],
    pub label: String,
    pub trusted: bool,
    #[serde(default)]
    pub unattended_allowed: bool,
    #[serde(default)]
    pub shared_rendezvous_secret: Option<[u8; 32]>,
    #[serde(default)]
    pub last_seen_unix: u64,
    pub default_capabilities: Capabilities,
    /// This PC may connect to the peer. Separate from unattended_allowed, which lets the peer
    /// connect here, because pairing only grants access in one direction. Records written before
    /// this field existed were mutual.
    #[serde(default = "default_outbound")]
    pub outbound: bool,
    pub last_mac: Option<[u8; 6]>,
    pub last_endpoints: Vec<SocketAddr>,
}

fn default_outbound() -> bool {
    true
}

impl PeerRecord {
    pub fn peer_id(&self) -> PeerId {
        PeerId(self.peer_id)
    }
}

/// Trust enforcement policy used by the mutual TLS 1.3 certificate verifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustPolicy {
    /// Require the peer's public key to hash to this exact `PeerId` (and match if in PeerBook).
    Pinned(PeerId),
    /// Accept known peers only if keys match; allow new peers under TOFU pending SAS confirmation.
    PeerBookOrTofu,
    /// Accept only peers already marked `trusted == true` in the PeerBook.
    TrustedOnly,
}

/// Local persistent peer book for TOFU verification, unattended access, and WoL.
/// Keys are Crockford Base32 `PeerId` strings so `peerbook.json` is human-readable and JSON-valid.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct PeerBook {
    peers: BTreeMap<String, PeerRecord>,
}

impl PeerBook {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn upsert(&mut self, record: PeerRecord) {
        self.peers.insert(record.peer_id().to_base32(), record);
    }

    pub fn get(&self, peer_id: PeerId) -> Option<&PeerRecord> {
        self.peers.get(&peer_id.to_base32())
    }

    pub fn get_mut(&mut self, peer_id: PeerId) -> Option<&mut PeerRecord> {
        self.peers.get_mut(&peer_id.to_base32())
    }

    pub fn remove(&mut self, peer_id: PeerId) -> Option<PeerRecord> {
        self.peers.remove(&peer_id.to_base32())
    }

    pub fn iter(&self) -> impl Iterator<Item = &PeerRecord> {
        self.peers.values()
    }

    /// Return `true` iff this peer is explicitly trusted AND authorized for silent unattended access.
    pub fn is_unattended_authorized(&self, peer_id: PeerId) -> bool {
        self.get(peer_id)
            .is_some_and(|rec| rec.trusted && rec.unattended_allowed)
    }

    /// Verify a presented Ed25519 public key against this PeerBook and `TrustPolicy`.
    pub fn verify_peer_key(
        &self,
        presented_pubkey: &[u8; 32],
        policy: TrustPolicy,
    ) -> Result<PeerId, CryptoError> {
        let derived_id = PeerId::from_public_key(presented_pubkey);

        if let Some(existing) = self.get(derived_id) {
            if &existing.public_key != presented_pubkey {
                return Err(CryptoError::PeerKeyMismatch {
                    peer_id: derived_id,
                });
            }
        }

        match policy {
            TrustPolicy::Pinned(expected_id) => {
                if derived_id != expected_id {
                    return Err(CryptoError::PeerKeyMismatch {
                        peer_id: expected_id,
                    });
                }
                Ok(derived_id)
            }
            TrustPolicy::PeerBookOrTofu => Ok(derived_id),
            TrustPolicy::TrustedOnly => match self.get(derived_id) {
                Some(rec) if rec.trusted => Ok(derived_id),
                _ => Err(CryptoError::UntrustedPeer {
                    peer_id: derived_id,
                }),
            },
        }
    }

    pub fn save_to_file(&self, path: &Path) -> Result<(), CryptoError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let json = serde_json::to_vec_pretty(self)?;
        let tmp = path.with_extension("peerbook.tmp");
        crate::write_private(&tmp, &json)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn load_from_file(path: &Path) -> Result<Self, CryptoError> {
        if !path.exists() {
            return Ok(Self::new());
        }
        let raw = std::fs::read(path)?;
        Ok(serde_json::from_slice(&raw)?)
    }
}
