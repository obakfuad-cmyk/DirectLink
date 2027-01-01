use std::collections::{HashMap, VecDeque};

use directlink_proto::{P2VideoShard, MAX_NACK_SHARDS};
use smallvec::SmallVec;

/// Sender-side ring buffer caching recent encoded shards for immediate Micro-NACK retransmission.
pub struct HostShardCache {
    max_frames: usize,
    order: VecDeque<u32>,
    frames: HashMap<u32, Vec<P2VideoShard>>,
}

impl Default for HostShardCache {
    fn default() -> Self {
        Self::new(16)
    }
}

impl HostShardCache {
    pub fn new(max_frames: usize) -> Self {
        Self {
            max_frames: max_frames.max(1),
            order: VecDeque::new(),
            frames: HashMap::new(),
        }
    }

    /// Store all shards for a newly transmitted frame.
    pub fn insert_frame(&mut self, frame_id: u32, shards: Vec<P2VideoShard>) {
        if self.frames.contains_key(&frame_id) {
            return;
        }
        self.order.push_back(frame_id);
        self.frames.insert(frame_id, shards);
        while self.order.len() > self.max_frames {
            if let Some(evicted) = self.order.pop_front() {
                self.frames.remove(&evicted);
            }
        }
    }

    /// Lookup a single cached shard for Micro-NACK retransmission.
    pub fn get_shard(&self, frame_id: u32, shard_idx: u16) -> Option<&P2VideoShard> {
        let shards = self.frames.get(&frame_id)?;
        shards.get(usize::from(shard_idx))
    }
}

/// Receiver-side Micro-NACK policy: emits selective NACKs only when
/// `rtt_us < 0.6 * frame_interval_us` and respects per-shard cooldown.
pub struct ClientNackDecider {
    last_nack_ts_us: HashMap<(u32, u16), u64>,
    max_tracked_entries: usize,
}

impl Default for ClientNackDecider {
    fn default() -> Self {
        Self::new(256)
    }
}

impl ClientNackDecider {
    pub fn new(max_tracked_entries: usize) -> Self {
        Self {
            last_nack_ts_us: HashMap::new(),
            max_tracked_entries: max_tracked_entries.max(32),
        }
    }

    /// Filter missing `(frame_id, shard_idx)` pairs into a bounded Micro-NACK list.
    pub fn select_nacks(
        &mut self,
        now_us: u64,
        rtt_us: u64,
        frame_interval_us: u64,
        missing_shards: &[(u32, u16)],
    ) -> SmallVec<[(u32, u16); 16]> {
        let mut out = SmallVec::new();

        // Layer 2 Micro-NACK gate: only worthwhile if retransmission arrives within frame budget.
        let rtt_budget_us = frame_interval_us.saturating_mul(6) / 10;
        if rtt_us >= rtt_budget_us {
            return out;
        }

        let cooldown_us = rtt_us.max(1_500);

        for &(frame_id, shard_idx) in missing_shards {
            if out.len() >= MAX_NACK_SHARDS {
                break;
            }
            let key = (frame_id, shard_idx);
            let eligible = match self.last_nack_ts_us.get(&key) {
                Some(&last) => now_us.saturating_sub(last) >= cooldown_us,
                None => true,
            };
            if eligible {
                self.last_nack_ts_us.insert(key, now_us);
                out.push(key);
            }
        }

        if self.last_nack_ts_us.len() > self.max_tracked_entries {
            let expire_before = now_us.saturating_sub(frame_interval_us.saturating_mul(8));
            self.last_nack_ts_us.retain(|_, &mut ts| ts >= expire_before);
        }

        out
    }
}
