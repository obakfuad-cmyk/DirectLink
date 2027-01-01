//! DirectLink Layer 1/2 video loss recovery: `GF(2^8)` Reed-Solomon FEC + RTT-gated Micro-NACK.

pub mod error;
pub mod nack;
pub mod rs;

pub use error::FecError;
pub use nack::{ClientNackDecider, HostShardCache};
pub use rs::{
    compute_parity_shards, frame_id_gt, FrameFecEncoder, FrameReassembler, ReassembledFrame,
    DEFAULT_MAX_SHARD_PAYLOAD, MAX_RS_SHARDS,
};

#[cfg(test)]
mod tests {
    use super::*;
    use directlink_proto::VideoShardFlags;

    #[test]
    fn out_of_order_mode_completes_overtaken_frames_once() {
        let enc = FrameFecEncoder::new(100);
        let shards = |id: u32| {
            enc.encode_frame(0, id, 0, VideoShardFlags(0), 0, &[id as u8; 250], 0)
                .expect("encode")
        };
        let (old, new) = (shards(1), shards(2));
        let mut r = FrameReassembler::new_out_of_order(8);
        assert!(r.push_shard(old[0].clone()).expect("push").is_none());
        let mut done = Vec::new();
        for s in new.iter().chain(&old[1..]).chain(&new) {
            done.extend(r.push_shard(s.clone()).expect("push").map(|f| f.frame_id));
        }
        assert_eq!(done, vec![2, 1]);
    }

    /// Deterministic xorshift64 PRNG for reproducible packet loss tests.
    struct Rng(u64);
    impl Rng {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
    }

    #[test]
    fn reed_solomon_recovers_byte_exact_under_20_percent_random_loss() {
        let encoder = FrameFecEncoder::default();
        let sizes = [512usize, 4_096, 25_000, 120_000];
        let mut rng = Rng(0xDEAD_BEEF_CAFE_BABEu64);

        for (i, &size) in sizes.iter().enumerate() {
            let frame_data: Vec<u8> = (0..size).map(|idx| ((idx * 31 + i * 17) & 0xFF) as u8).collect();
            let total_k = (frame_data.len() + 4).div_ceil(DEFAULT_MAX_SHARD_PAYLOAD);
            // Provision 25% parity so any 20% random shard loss recovers cleanly.
            let parity_m = ((total_k as f32) * 0.25).ceil() as usize;

            let shards = encoder
                .encode_frame(
                    0,
                    (i as u32) + 1,
                    1,
                    VideoShardFlags(VideoShardFlags::KEYFRAME),
                    10_000,
                    &frame_data,
                    parity_m,
                )
                .expect("encode frame");

            let total_n = shards.len();
            let drop_target = (total_n / 5).min(parity_m);
            let mut drop_indices = std::collections::HashSet::new();
            while drop_indices.len() < drop_target {
                let idx = (rng.next_u64() as usize) % total_n;
                drop_indices.insert(idx);
            }

            let mut reassembler = FrameReassembler::default();
            let mut recovered = None;
            for (idx, shard) in shards.into_iter().enumerate() {
                if drop_indices.contains(&idx) {
                    continue;
                }
                if let Some(frame) = reassembler.push_shard(shard).expect("push shard") {
                    recovered = Some(frame);
                    break;
                }
            }

            let recovered = recovered.expect("frame must recover under 20% loss");
            assert_eq!(recovered.data.as_ref(), frame_data.as_slice());
            if drop_indices.iter().any(|&d| d < total_k) {
                assert!(recovered.recovered_via_fec);
            }
        }
    }

    #[test]
    fn stale_frame_is_evicted_on_newer_completion() {
        let encoder = FrameFecEncoder::default();
        let mut reassembler = FrameReassembler::default();

        let f1_shards = encoder
            .encode_frame(0, 1, 0, VideoShardFlags(0), 100, &[1u8; 5_000], 1)
            .expect("f1");
        let f2_shards = encoder
            .encode_frame(0, 2, 0, VideoShardFlags(0), 200, &[2u8; 500], 0)
            .expect("f2");

        // Feed only 1 incomplete shard of frame 1
        assert!(reassembler.push_shard(f1_shards[0].clone()).expect("p1").is_none());

        // Complete frame 2 -> frame 1 must be evicted and late shards ignored
        let done = reassembler.push_shard(f2_shards[0].clone()).expect("p2");
        assert!(done.is_some());
        assert_eq!(done.expect("f2").frame_id, 2);
        assert!(reassembler.push_shard(f1_shards[1].clone()).expect("late p1").is_none());
        assert!(reassembler.missing_data_shards().is_empty());
    }

    #[test]
    fn micro_nack_respects_rtt_gate_and_cooldown() {
        let encoder = FrameFecEncoder::default();
        let shards = encoder
            .encode_frame(0, 10, 0, VideoShardFlags(0), 500, &[7u8; 4_000], 1)
            .expect("encode");
        let mut cache = HostShardCache::default();
        cache.insert_frame(10, shards.clone());
        assert_eq!(cache.get_shard(10, 2), Some(&shards[2]));
        assert!(cache.get_shard(10, 250).is_none());

        let mut decider = ClientNackDecider::default();
        let frame_interval_us = 16_666; // 60 fps -> 0.6 * interval ~= 9999 us

        // RTT too high (>= 60% frame interval) -> no NACKs
        let high_rtt = decider.select_nacks(10_000, 12_000, frame_interval_us, &[(10, 1)]);
        assert!(high_rtt.is_empty());

        // Low LAN RTT (2 ms) -> NACK emitted
        let low_rtt = decider.select_nacks(10_000, 2_000, frame_interval_us, &[(10, 1)]);
        assert_eq!(low_rtt.as_slice(), &[(10, 1)]);

        // Immediate repeat within cooldown -> suppressed
        let cooldown = decider.select_nacks(11_000, 2_000, frame_interval_us, &[(10, 1)]);
        assert!(cooldown.is_empty());

        // After cooldown elapses -> re-emitted
        let after = decider.select_nacks(12_500, 2_000, frame_interval_us, &[(10, 1)]);
        assert_eq!(after.as_slice(), &[(10, 1)]);
    }

    #[test]
    fn adaptive_parity_bounds() {
        assert_eq!(compute_parity_shards(0, 0.1, 1.0), 0);
        assert!(compute_parity_shards(10, 0.0, 0.0) >= 1);
        assert!(compute_parity_shards(20, 0.25, 10.0) >= 7);
        assert_eq!(compute_parity_shards(250, 0.5, 50.0), 5);
    }
}
