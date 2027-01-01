use std::collections::HashMap;

use directlink_core::EncodedFrame;
use directlink_fec::{compute_parity_shards, FrameFecEncoder, HostShardCache};
use directlink_proto::{P2FeedbackDatagram, P2VideoShard, VideoShardFlags};

use crate::error::CodecError;

/// Maximum simultaneous guests sharing a single GPU encode in Co-Op Party Mode.
pub const MAX_FANOUT_PEERS: usize = 4;

/// Per-peer video recovery & LTR tracking state.
#[derive(Debug, Clone)]
pub struct PeerTrackState {
    pub peer_id: u64,
    pub acked_ltr_mask: u16,
    pub estimated_loss_rate: f32,
    pub jitter_ms: f32,
    pub last_lost_frame_id: Option<u32>,
}

/// Encode-Once Multi-Peer Fan-Out broadcaster ("Party Mode").
///
/// Captures and hardware-encodes once on the GPU, then shards with systematic Reed-Solomon FEC,
/// caches shards for Micro-NACK retransmission, and tracks per-peer LTR ACKs across up to 4 guests.
pub struct MultiPeerVideoBroadcaster {
    fec_encoder: FrameFecEncoder,
    shard_cache: HostShardCache,
    peers: HashMap<u64, PeerTrackState>,
}

impl Default for MultiPeerVideoBroadcaster {
    fn default() -> Self {
        Self::new()
    }
}

impl MultiPeerVideoBroadcaster {
    pub fn new() -> Self {
        Self {
            fec_encoder: FrameFecEncoder::default(),
            shard_cache: HostShardCache::new(16),
            peers: HashMap::new(),
        }
    }

    pub fn add_peer(&mut self, peer_id: u64) {
        if self.peers.len() < MAX_FANOUT_PEERS {
            self.peers.insert(
                peer_id,
                PeerTrackState {
                    peer_id,
                    acked_ltr_mask: 0,
                    estimated_loss_rate: 0.0,
                    jitter_ms: 0.0,
                    last_lost_frame_id: None,
                },
            );
        }
    }

    pub fn remove_peer(&mut self, peer_id: u64) {
        self.peers.remove(&peer_id);
    }

    pub fn peer_count(&self) -> usize {
        self.peers.len()
    }

    /// Shard a single GPU-encoded frame once using the worst-case loss/jitter across active peers,
    /// cache it for Micro-NACKs, and return the fan-out shard batch.
    pub fn broadcast_frame(&mut self, frame: &EncodedFrame) -> Result<Vec<P2VideoShard>, CodecError> {
        let worst_loss = self
            .peers
            .values()
            .map(|p| p.estimated_loss_rate)
            .fold(0.0f32, f32::max);
        let worst_jitter = self
            .peers
            .values()
            .map(|p| p.jitter_ms)
            .fold(0.0f32, f32::max);

        let k_est = (frame.data.len() + 4).div_ceil(directlink_fec::DEFAULT_MAX_SHARD_PAYLOAD);
        let parity_m = compute_parity_shards(k_est, worst_loss, worst_jitter);

        let mut flags = VideoShardFlags(0);
        if frame.is_keyframe {
            flags.0 |= VideoShardFlags::KEYFRAME;
        }
        if frame.is_intra_refresh {
            flags.0 |= VideoShardFlags::INTRA_REFRESH;
        }

        let shards = self.fec_encoder.encode_frame(
            frame.track_id,
            frame.frame_id,
            frame.ltr_slot,
            flags,
            frame.timestamp_us,
            &frame.data,
            parity_m,
        )?;
        self.shard_cache.insert_frame(frame.frame_id, shards.clone());
        Ok(shards)
    }

    /// Process a peer's `P2FeedbackDatagram`, returning any cached Micro-NACK shards to retransmit.
    pub fn handle_feedback(
        &mut self,
        peer_id: u64,
        fb: &P2FeedbackDatagram,
    ) -> Result<Vec<P2VideoShard>, CodecError> {
        let state = self
            .peers
            .get_mut(&peer_id)
            .ok_or(CodecError::UnknownPeer(peer_id))?;
        state.acked_ltr_mask = fb.acked_ltr_mask;
        state.last_lost_frame_id = fb.lost_frame_id;
        if fb.lost_frame_id.is_some() {
            state.estimated_loss_rate = (state.estimated_loss_rate * 0.7 + 0.3 * 0.15).min(0.35);
        } else {
            state.estimated_loss_rate *= 0.9;
        }

        let mut retransmits = Vec::with_capacity(fb.nack_shards.len());
        for &(frame_id, shard_idx) in &fb.nack_shards {
            if let Some(shard) = self.shard_cache.get_shard(frame_id, shard_idx) {
                retransmits.push(shard.clone());
            }
        }
        Ok(retransmits)
    }

    /// Compute the common LTR slot acknowledged by ALL connected peers (for zero-spike RFI recovery).
    pub fn common_acked_ltr_slot(&self) -> Option<u8> {
        if self.peers.is_empty() {
            return None;
        }
        let mask = self
            .peers
            .values()
            .fold(u16::MAX, |acc, p| acc & p.acked_ltr_mask);
        if mask == 0 {
            None
        } else {
            Some(mask.trailing_zeros() as u8)
        }
    }
}
