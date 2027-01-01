use std::collections::BTreeMap;

use bytes::Bytes;
use directlink_proto::{P2VideoShard, P2VideoShardHeader, VideoShardFlags};
use reed_solomon_erasure::galois_8::ReedSolomon;

use crate::error::FecError;

/// Default maximum payload bytes per P2 video shard (safe below 1200B QUIC datagram floor).
pub const DEFAULT_MAX_SHARD_PAYLOAD: usize = 1150;

/// Maximum total shards per frame supported by `GF(2^8)` Reed-Solomon.
pub const MAX_RS_SHARDS: usize = 255;

/// Compute adaptive parity shard count (`5%..=35%` overhead, clamped to `k + m <= 255`).
pub fn compute_parity_shards(data_shards_k: usize, loss_rate: f32, jitter_ms: f32) -> usize {
    if data_shards_k == 0 || data_shards_k >= MAX_RS_SHARDS {
        return 0;
    }
    let loss = loss_rate.clamp(0.0, 1.0);
    let jitter_boost = (jitter_ms.clamp(0.0, 50.0) / 50.0) * 0.10;
    let ratio = (0.05 + loss * 1.5 + jitter_boost).clamp(0.05, 0.35);
    let mut parity = (data_shards_k as f32 * ratio).ceil() as usize;
    if loss > 0.0 || data_shards_k >= 4 {
        parity = parity.max(1);
    }
    parity.min(MAX_RS_SHARDS - data_shards_k)
}

/// Systematic `GF(2^8)` Reed-Solomon per-frame shard encoder.
pub struct FrameFecEncoder {
    max_shard_payload: usize,
}

impl Default for FrameFecEncoder {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_SHARD_PAYLOAD)
    }
}

impl FrameFecEncoder {
    pub fn new(max_shard_payload: usize) -> Self {
        Self { max_shard_payload }
    }

    /// Encode a single compressed video frame into `k` data shards + `m` parity shards.
    #[allow(clippy::too_many_arguments)]
    pub fn encode_frame(
        &self,
        track_id: u8,
        frame_id: u32,
        ltr_slot: u8,
        flags: VideoShardFlags,
        send_ts_us: u64,
        frame_bytes: &[u8],
        parity_shards_m: usize,
    ) -> Result<Vec<P2VideoShard>, FecError> {
        if frame_bytes.is_empty() {
            return Err(FecError::EmptyFrame);
        }
        if self.max_shard_payload <= 4 {
            return Err(FecError::InvalidShardPayloadSize(self.max_shard_payload));
        }

        // Prefix original frame length (u32 LE) so padding on the final data shard is stripped cleanly.
        let total_data_len = 4usize + frame_bytes.len();
        let data_shards_k = total_data_len.div_ceil(self.max_shard_payload);
        let shard_size = if data_shards_k == 1 {
            total_data_len
        } else {
            total_data_len.div_ceil(data_shards_k)
        };

        let clamped_m = parity_shards_m.min(MAX_RS_SHARDS.saturating_sub(data_shards_k));
        let total_shards_n = data_shards_k + clamped_m;
        if total_shards_n > MAX_RS_SHARDS {
            return Err(FecError::TooManyShards {
                needed: total_shards_n,
            });
        }

        let mut shards: Vec<Vec<u8>> = vec![vec![0u8; shard_size]; total_shards_n];

        let len_prefix = (frame_bytes.len() as u32).to_le_bytes();
        let mut src_pos = 0usize;
        for shard in shards.iter_mut().take(data_shards_k) {
            let mut dst_pos = 0usize;
            while dst_pos < shard_size && src_pos < total_data_len {
                if src_pos < 4 {
                    shard[dst_pos] = len_prefix[src_pos];
                    src_pos += 1;
                    dst_pos += 1;
                } else {
                    let frame_offset = src_pos - 4;
                    let copy_len = (shard_size - dst_pos).min(frame_bytes.len() - frame_offset);
                    shard[dst_pos..dst_pos + copy_len]
                        .copy_from_slice(&frame_bytes[frame_offset..frame_offset + copy_len]);
                    src_pos += copy_len;
                    dst_pos += copy_len;
                }
            }
        }

        if clamped_m > 0 {
            let rs = ReedSolomon::new(data_shards_k, clamped_m)
                .map_err(|e| FecError::ReedSolomon(e.to_string()))?;
            rs.encode(&mut shards)
                .map_err(|e| FecError::ReedSolomon(e.to_string()))?;
        }

        let mut out = Vec::with_capacity(total_shards_n);
        for (idx, shard) in shards.into_iter().enumerate() {
            let mut shard_flags = flags;
            if idx + 1 == total_shards_n {
                shard_flags.0 |= VideoShardFlags::LAST_SHARD;
            }
            out.push(P2VideoShard {
                header: P2VideoShardHeader {
                    track_id,
                    frame_id,
                    ltr_slot,
                    flags: shard_flags,
                    shard_idx: idx as u16,
                    data_shards_k: data_shards_k as u16,
                    total_shards_n: total_shards_n as u16,
                    send_ts_us,
                },
                payload: Bytes::from(shard),
            });
        }
        Ok(out)
    }
}

/// Completed video frame returned by `FrameReassembler`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReassembledFrame {
    pub track_id: u8,
    pub frame_id: u32,
    pub ltr_slot: u8,
    pub flags: VideoShardFlags,
    pub recovered_via_fec: bool,
    pub data: Bytes,
}

struct PendingFrame {
    track_id: u8,
    ltr_slot: u8,
    flags: VideoShardFlags,
    data_shards_k: usize,
    total_shards_n: usize,
    shard_len: usize,
    received_count: usize,
    data_received_count: usize,
    shards: Vec<Option<Vec<u8>>>,
}

impl PendingFrame {
    fn new(header: P2VideoShardHeader, shard_len: usize) -> Self {
        let k = usize::from(header.data_shards_k);
        let n = usize::from(header.total_shards_n);
        Self {
            track_id: header.track_id,
            ltr_slot: header.ltr_slot,
            flags: VideoShardFlags(header.flags.0 & !VideoShardFlags::LAST_SHARD),
            data_shards_k: k,
            total_shards_n: n,
            shard_len,
            received_count: 0,
            data_received_count: 0,
            shards: vec![None; n],
        }
    }

    fn insert(&mut self, shard_idx: usize, payload: &[u8]) -> Result<(), FecError> {
        if shard_idx >= self.total_shards_n {
            return Err(FecError::InvalidShardMeta("shard_idx out of bounds"));
        }
        if payload.len() != self.shard_len {
            return Err(FecError::ShardLengthMismatch {
                expected: self.shard_len,
                actual: payload.len(),
            });
        }
        if self.shards[shard_idx].is_none() {
            self.shards[shard_idx] = Some(payload.to_vec());
            self.received_count += 1;
            if shard_idx < self.data_shards_k {
                self.data_received_count += 1;
            }
        }
        Ok(())
    }

    fn missing_data_shards(&self) -> Vec<u16> {
        self.shards[..self.data_shards_k]
            .iter()
            .enumerate()
            .filter_map(|(i, s)| if s.is_none() { Some(i as u16) } else { None })
            .collect()
    }

    fn try_reassemble(&mut self, frame_id: u32) -> Result<Option<ReassembledFrame>, FecError> {
        if self.received_count < self.data_shards_k {
            return Ok(None);
        }

        let recovered_via_fec = self.data_received_count < self.data_shards_k;
        if recovered_via_fec {
            let parity_m = self.total_shards_n - self.data_shards_k;
            let rs = ReedSolomon::new(self.data_shards_k, parity_m)
                .map_err(|e| FecError::ReedSolomon(e.to_string()))?;
            rs.reconstruct_data(&mut self.shards)
                .map_err(|e| FecError::ReedSolomon(e.to_string()))?;
        }

        let total_capacity = self.data_shards_k * self.shard_len;
        if total_capacity < 4 {
            return Err(FecError::CorruptFrameLength {
                declared: 4,
                available: total_capacity,
            });
        }

        let mut linear = Vec::with_capacity(total_capacity);
        for slot in self.shards.iter().take(self.data_shards_k) {
            let shard = slot
                .as_deref()
                .ok_or(FecError::InvalidShardMeta("missing data shard after decode"))?;
            linear.extend_from_slice(shard);
        }

        let declared_len = u32::from_le_bytes([linear[0], linear[1], linear[2], linear[3]]) as usize;
        if declared_len > linear.len() - 4 {
            return Err(FecError::CorruptFrameLength {
                declared: declared_len,
                available: linear.len() - 4,
            });
        }

        Ok(Some(ReassembledFrame {
            track_id: self.track_id,
            frame_id,
            ltr_slot: self.ltr_slot,
            flags: self.flags,
            recovered_via_fec,
            data: Bytes::copy_from_slice(&linear[4..4 + declared_len]),
        }))
    }
}

/// Wrap-aware comparison: returns true if `a` is strictly newer than `b`.
#[inline]
pub fn frame_id_gt(a: u32, b: u32) -> bool {
    a != b && a.wrapping_sub(b) < (1u32 << 31)
}

/// How far behind the newest frame an out-of-order frame may complete.
const COMPLETED_MEMORY: u32 = 64;

/// Receiver-side per-frame Reed-Solomon shard reassembler with stale-frame eviction.
pub struct FrameReassembler {
    max_pending_frames: usize,
    last_completed_frame: Option<u32>,
    /// `Some` keeps older frames assembling after a newer one completes, and remembers which
    /// recent frames are done. Inter-coded video needs every frame, in whatever order they finish.
    completed: Option<std::collections::BTreeSet<u32>>,
    pending: BTreeMap<u32, PendingFrame>,
}

impl Default for FrameReassembler {
    fn default() -> Self {
        Self::new(8)
    }
}

impl FrameReassembler {
    pub fn new(max_pending_frames: usize) -> Self {
        Self {
            max_pending_frames: max_pending_frames.max(1),
            last_completed_frame: None,
            completed: None,
            pending: BTreeMap::new(),
        }
    }

    /// A reassembler that delivers every frame it can, including ones overtaken by newer frames.
    /// Use it with a sequencer that restores the order.
    pub fn new_out_of_order(max_pending_frames: usize) -> Self {
        Self {
            completed: Some(std::collections::BTreeSet::new()),
            ..Self::new(max_pending_frames)
        }
    }
    pub fn last_completed_frame(&self) -> Option<u32> {
        self.last_completed_frame
    }

    /// Push a received `P2VideoShard`; returns `Some(ReassembledFrame)` the instant the frame
    /// completes (either directly or via Reed-Solomon recovery).
    pub fn push_shard(&mut self, shard: P2VideoShard) -> Result<Option<ReassembledFrame>, FecError> {
        let header = shard.header;
        header
            .validate()
            .map_err(|_| FecError::InvalidShardMeta("header validation failed"))?;

        // Ignore duplicate/late shards for frames already completed or superseded.
        if let Some(done) = &self.completed {
            let too_old = self
                .last_completed_frame
                .is_some_and(|last| last.saturating_sub(header.frame_id) > COMPLETED_MEMORY);
            if too_old || done.contains(&header.frame_id) {
                return Ok(None);
            }
        } else if let Some(last) = self.last_completed_frame {
            if header.frame_id == last || frame_id_gt(last, header.frame_id) {
                return Ok(None);
            }
        }

        let frame = self
            .pending
            .entry(header.frame_id)
            .or_insert_with(|| PendingFrame::new(header, shard.payload.len()));

        if frame.data_shards_k != usize::from(header.data_shards_k)
            || frame.total_shards_n != usize::from(header.total_shards_n)
        {
            return Err(FecError::InvalidShardMeta("inconsistent RS parameters"));
        }

        frame.insert(usize::from(header.shard_idx), &shard.payload)?;
        if let Some(completed) = frame.try_reassemble(header.frame_id)? {
            self.pending.remove(&header.frame_id);
            if let Some(done) = &mut self.completed {
                done.insert(header.frame_id);
                let newest = self.last_completed_frame.unwrap_or(0).max(header.frame_id);
                self.last_completed_frame = Some(newest);
                *done = done.split_off(&newest.saturating_sub(COMPLETED_MEMORY));
            } else {
                self.last_completed_frame = Some(header.frame_id);
                // Evict any older incomplete frames (zero head-of-line blocking).
                self.pending.retain(|&fid, _| frame_id_gt(fid, header.frame_id));
            }
            return Ok(Some(completed));
        }

        // Bound memory if packets drop continuously.
        while self.pending.len() > self.max_pending_frames {
            let oldest = self
                .pending
                .keys()
                .copied()
                .find(|&a| self.pending.keys().all(|&b| a == b || frame_id_gt(b, a)));
            if let Some(id) = oldest {
                self.pending.remove(&id);
            } else {
                break;
            }
        }

        Ok(None)
    }

    /// Return missing data shard indices for currently incomplete frames (to feed `ClientNackDecider`).
    pub fn missing_data_shards(&self) -> Vec<(u32, u16)> {
        let mut out = Vec::new();
        for (&frame_id, pending) in &self.pending {
            for shard_idx in pending.missing_data_shards() {
                out.push((frame_id, shard_idx));
            }
        }
        out
    }
}
