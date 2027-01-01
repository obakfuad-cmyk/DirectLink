//! Closed-loop High & Dynamic Adaptive Bitrate Controller (`DynamicBitrateController`).
//!
//! Starts crisp & high (`Q92`, up to `150–250 Mbps` ceiling), ramps aggressively toward
//! **near-lossless (`Q96`)** whenever the link is clean, yields rapidly on backpressure,
//! RTT queuing spikes, or packet loss (`Q52` floor), and recovers smoothly once clear.

/// Default high dynamic bitrate ceiling (Mbps) for 1440p 60Hz LAN / Wi-Fi 6 / Fiber links.
pub const DEFAULT_MAX_BITRATE_MBPS: f32 = 150.0;
/// Native-like local LAN default ceiling (Mbps) for NVENC / Intel QSV / AMD AMF streaming.
pub const LOCAL_NATIVE_BITRATE_MBPS: f32 = 200.0;
pub const MIN_ABR_QUALITY: u8 = 52;
pub const INITIAL_ABR_QUALITY: u8 = 92;
pub const MAX_ABR_QUALITY: u8 = 96;

/// Closed-loop adaptive quality & bitrate controller for real-time desktop streaming.
#[derive(Debug, Clone)]
pub struct DynamicBitrateController {
    quality: u8,
    min_quality: u8,
    max_quality: u8,
    max_bitrate_mbps: f32,
    baseline_rtt_us: u64,
    ewma_bitrate_mbps: f32,
    window_bytes: usize,
    window_start_us: u64,
    last_ramp_us: u64,
    last_drop_us: u64,
    clean_streak: u32,
}

impl Default for DynamicBitrateController {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_BITRATE_MBPS)
    }
}

impl DynamicBitrateController {
    pub fn new(max_bitrate_mbps: f32) -> Self {
        Self {
            quality: INITIAL_ABR_QUALITY,
            min_quality: MIN_ABR_QUALITY,
            max_quality: MAX_ABR_QUALITY,
            max_bitrate_mbps: max_bitrate_mbps.clamp(20.0, 300.0),
            baseline_rtt_us: 0,
            ewma_bitrate_mbps: 0.0,
            window_bytes: 0,
            window_start_us: 0,
            last_ramp_us: 0,
            last_drop_us: 0,
            clean_streak: 0,
        }
    }

    /// Preset tuned for native-like local LAN quality (starts at `Q94`, `200 Mbps` ceiling).
    pub fn new_local_native() -> Self {
        let mut c = Self::new(LOCAL_NATIVE_BITRATE_MBPS);
        c.quality = 94;
        c
    }

    /// Compute the live hardware encoder target bitrate in bits/sec (`8..=250 Mbps`)
    /// scaled smoothly from current dynamic quality (`Q52..=Q96`) and configured ceiling.
    pub fn target_bitrate_bps(&self) -> u32 {
        let span = (self.max_quality - self.min_quality).max(1) as f32;
        let t = ((self.quality.saturating_sub(self.min_quality)) as f32 / span).clamp(0.0, 1.0);
        // Curve: 18% of ceiling at Q52 up to 100% of ceiling at Q96 (native-like on LAN).
        let factor = 0.18 + 0.82 * (t * t);
        let bps = self.max_bitrate_mbps * 1_000_000.0 * factor;
        bps.round().clamp(8_000_000.0, 250_000_000.0) as u32
    }

    pub fn set_max_bitrate_mbps(&mut self, mbps: f32) {
        self.max_bitrate_mbps = mbps.clamp(20.0, 300.0);
    }

    pub fn current_quality(&self) -> u8 {
        self.quality
    }

    pub fn target_ceiling_mbps(&self) -> f32 {
        self.max_bitrate_mbps
    }

    pub fn estimated_bitrate_mbps(&self) -> f32 {
        self.ewma_bitrate_mbps
    }

    /// Update controller immediately after transmitting (or dropping) a video frame.
    /// Returns the recommended `DLV2` encoder quality (`52..=96`).
    pub fn on_frame_sent(
        &mut self,
        now_us: u64,
        frame_bytes: usize,
        send_duration_us: u64,
        rtt_us: u64,
        backpressure_dropped: bool,
    ) -> u8 {
        if self.window_start_us == 0 {
            self.window_start_us = now_us;
        }
        self.window_bytes += frame_bytes;
        let elapsed_us = now_us.saturating_sub(self.window_start_us);
        if elapsed_us >= 200_000 {
            let inst_mbps = (self.window_bytes as f32 * 8.0) / (elapsed_us as f32);
            self.ewma_bitrate_mbps = if self.ewma_bitrate_mbps <= 0.0 {
                inst_mbps
            } else {
                self.ewma_bitrate_mbps * 0.65 + inst_mbps * 0.35
            };
            self.window_bytes = 0;
            self.window_start_us = now_us;
        }

        if rtt_us > 0 {
            if self.baseline_rtt_us == 0 || rtt_us < self.baseline_rtt_us {
                self.baseline_rtt_us = rtt_us;
            } else {
                // Slow upward drift prevents permanent stale baseline after route changes.
                self.baseline_rtt_us = self.baseline_rtt_us.saturating_add(1);
            }
        }
        let queuing_us = if rtt_us > 0 && self.baseline_rtt_us > 0 {
            rtt_us.saturating_sub(self.baseline_rtt_us)
        } else {
            0
        };

        let congested =
            backpressure_dropped || send_duration_us > 10_000 || queuing_us > 8_000;
        if congested {
            self.clean_streak = 0;
            if now_us.saturating_sub(self.last_drop_us) >= 150_000 {
                self.quality = self.quality.saturating_sub(8).max(self.min_quality);
                self.last_drop_us = now_us;
            }
            return self.quality;
        }

        // Soft ceiling guard if sustained throughput pushes past the user's configured ceiling.
        if self.ewma_bitrate_mbps > self.max_bitrate_mbps * 1.05 {
            self.clean_streak = 0;
            if now_us.saturating_sub(self.last_drop_us) >= 200_000 {
                self.quality = self.quality.saturating_sub(2).max(self.min_quality);
                self.last_drop_us = now_us;
            }
            return self.quality;
        }

        // Aggressive high-quality ramp toward near-lossless Q96 whenever the link is healthy.
        let healthy = !backpressure_dropped
            && send_duration_us < 4_500
            && queuing_us < 3_500
            && self.ewma_bitrate_mbps < self.max_bitrate_mbps * 0.90;
        if healthy {
            self.clean_streak = self.clean_streak.saturating_add(1);
            if self.quality < self.max_quality
                && now_us.saturating_sub(self.last_ramp_us) >= 250_000
            {
                self.quality = (self.quality + 2).min(self.max_quality);
                self.last_ramp_us = now_us;
            }
        }

        self.quality
    }

    /// React to explicit receiver OWD gradient / packet-loss feedback (`P2FeedbackDatagram`).
    pub fn on_network_feedback(
        &mut self,
        now_us: u64,
        owd_gradient_us: i64,
        packet_loss: bool,
    ) -> u8 {
        if packet_loss || owd_gradient_us > 8_000 {
            self.clean_streak = 0;
            if now_us.saturating_sub(self.last_drop_us) >= 150_000 {
                let step = if packet_loss { 10 } else { 6 };
                self.quality = self.quality.saturating_sub(step).max(self.min_quality);
                self.last_drop_us = now_us;
            }
        }
        self.quality
    }
}
