/// P4 scavenger write micro-chunk size (8 KiB) to prevent QUIC send-queue bufferbloat.
pub const MICRO_CHUNK_BYTES: usize = 8 * 1024;

/// Queuing delay threshold (`2.5 ms`) at which P4 yields instantly to protect P0–P2.
pub const TARGET_DELAY_US: i64 = 2_500;

/// Lower queuing delay hysteresis (`1.5 ms`) required before P4 resumes sending.
pub const RESUME_HYSTERESIS_US: i64 = 1_500;

/// Trailing clean period (`100 ms`) required after any video packet loss before P4 resumes.
pub const VIDEO_LOSS_QUIET_WINDOW_US: u64 = 100_000;

/// Application-layer credit-windowed LEDBAT++ scavenger pacer for P4 bulk file transfers.
///
/// Guarantees that bulk transfers never saturate `quinn::SendStream` queues when real-time
/// input/audio/video lanes (P0–P2) observe rising One-Way Delay or packet loss.
pub struct LedbatPacer {
    paused: bool,
    last_video_loss_us: Option<u64>,
    last_queuing_delay_us: i64,
    in_flight_bytes: usize,
    cwnd_bytes: usize,
    min_cwnd_bytes: usize,
    max_cwnd_bytes: usize,
    video_idle: bool,
}

impl Default for LedbatPacer {
    fn default() -> Self {
        Self::new()
    }
}

impl LedbatPacer {
    pub fn new() -> Self {
        Self {
            paused: false,
            last_video_loss_us: None,
            last_queuing_delay_us: 0,
            in_flight_bytes: 0,
            cwnd_bytes: MICRO_CHUNK_BYTES * 2,
            min_cwnd_bytes: MICRO_CHUNK_BYTES,
            max_cwnd_bytes: 16 * 1024 * 1024, // 16 MiB cap when video is 0-FPS idle
            video_idle: false,
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn cwnd_bytes(&self) -> usize {
        self.cwnd_bytes
    }

    pub fn in_flight_bytes(&self) -> usize {
        self.in_flight_bytes
    }

    /// Feed latest congestion feedback from P0–P2 lanes.
    pub fn on_feedback(
        &mut self,
        now_us: u64,
        queuing_delay_us: i64,
        video_loss_detected: bool,
        video_idle: bool,
    ) {
        self.last_queuing_delay_us = queuing_delay_us;
        self.video_idle = video_idle;

        if video_loss_detected {
            self.last_video_loss_us = Some(now_us);
            self.paused = true;
            self.cwnd_bytes = self.min_cwnd_bytes;
            return;
        }

        if queuing_delay_us >= TARGET_DELAY_US {
            // Instant yield on rising OWD.
            self.paused = true;
            self.cwnd_bytes = (self.cwnd_bytes / 2).max(self.min_cwnd_bytes);
            return;
        }

        let quiet_elapsed = match self.last_video_loss_us {
            Some(loss_ts) => now_us.saturating_sub(loss_ts) >= VIDEO_LOSS_QUIET_WINDOW_US,
            None => true,
        };

        if self.paused {
            if quiet_elapsed && queuing_delay_us <= RESUME_HYSTERESIS_US {
                self.paused = false;
                self.cwnd_bytes = self.min_cwnd_bytes;
            }
            return;
        }

        // LEDBAT++ proportional gain when clean and below target delay.
        let off_target = (TARGET_DELAY_US - queuing_delay_us.max(0)) as f64 / TARGET_DELAY_US as f64;
        let step_scale = if video_idle { 4.0 } else { 1.0 };
        let growth = (MICRO_CHUNK_BYTES as f64 * off_target * step_scale).max(0.0) as usize;
        let effective_max = if video_idle {
            self.max_cwnd_bytes
        } else {
            self.max_cwnd_bytes / 4
        };
        self.cwnd_bytes = self.cwnd_bytes.saturating_add(growth).min(effective_max);
    }

    /// Return the exact number of bytes P4 is permitted to write right now (always a multiple of 8 KiB).
    pub fn poll_send_budget(&self, now_us: u64) -> usize {
        if self.paused {
            return 0;
        }
        if let Some(loss_ts) = self.last_video_loss_us {
            if now_us.saturating_sub(loss_ts) < VIDEO_LOSS_QUIET_WINDOW_US {
                return 0;
            }
        }
        if self.last_queuing_delay_us >= TARGET_DELAY_US {
            return 0;
        }
        let available = self.cwnd_bytes.saturating_sub(self.in_flight_bytes);
        // Quantize strictly to 8 KiB micro-chunks.
        let quantized = (available / MICRO_CHUNK_BYTES) * MICRO_CHUNK_BYTES;
        if self.video_idle {
            quantized
        } else {
            // While video is actively streaming, limit single burst to 2 micro-chunks (16 KiB).
            quantized.min(MICRO_CHUNK_BYTES * 2)
        }
    }

    pub fn on_bytes_sent(&mut self, _now_us: u64, bytes: usize) {
        self.in_flight_bytes = self.in_flight_bytes.saturating_add(bytes);
    }

    pub fn on_bytes_acked(&mut self, _now_us: u64, bytes: usize) {
        self.in_flight_bytes = self.in_flight_bytes.saturating_sub(bytes);
    }
}
