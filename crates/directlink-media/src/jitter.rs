use std::collections::VecDeque;

/// Adaptive audio playout jitter ring buffer with **+-0.5% micro-pitch drift correction**
/// so clock skew between Host and Client never causes latency buildup over multi-hour sessions.
pub struct AdaptiveAudioJitterBuffer {
    target_frames: usize,
    channels: usize,
    samples: VecDeque<f32>,
    phase: f64,
    /// False while refilling after an underrun, so playback resumes once instead of stuttering.
    primed: bool,
}

impl AdaptiveAudioJitterBuffer {
    pub fn new(target_samples_per_ch: usize, channels: usize) -> Self {
        Self {
            target_frames: target_samples_per_ch.max(120),
            channels: channels.max(1),
            samples: VecDeque::with_capacity(target_samples_per_ch * channels * 4),
            phase: 0.0,
            primed: false,
        }
    }

    pub fn buffered_frames(&self) -> usize {
        self.samples.len() / self.channels
    }

    pub fn push_interleaved(&mut self, pcm: &[f32]) {
        self.samples.extend(pcm.iter().copied());
        // After a stall the backlog arrives at once. The +-0.5% drift correction would need minutes
        // to work it off, so skip ahead instead of staying late.
        if self.buffered_frames() > self.target_frames * 3 {
            let excess = (self.buffered_frames() - self.target_frames) * self.channels;
            self.samples.drain(..excess);
        }
    }

    /// Compute micro-pitch resampling ratio (`0.995..=1.005`) based on buffer fill error.
    pub fn drift_ratio(&self) -> f64 {
        let err = (self.buffered_frames() as f64 - self.target_frames as f64)
            / (self.target_frames as f64);
        (1.0 + err * 0.005).clamp(0.995, 1.005)
    }

    /// Pull `out_frames_per_ch * channels` samples applying linear micro-pitch drift correction.
    pub fn pull_interleaved(&mut self, out: &mut [f32]) -> usize {
        if !self.primed {
            if self.buffered_frames() < self.target_frames {
                out.fill(0.0);
                return 0;
            }
            self.primed = true;
        }
        let ratio = self.drift_ratio();
        let ch = self.channels;
        let out_frames = out.len() / ch;
        let mut produced = 0usize;

        for f in 0..out_frames {
            if self.buffered_frames() < 2 {
                // Zero-fill on underrun.
                self.primed = false;
                for c in 0..ch {
                    out[f * ch + c] = 0.0;
                }
                continue;
            }
            let frac = self.phase as f32;
            for c in 0..ch {
                let s0 = self.samples.get(c).copied().unwrap_or(0.0);
                let s1 = self.samples.get(ch + c).copied().unwrap_or(s0);
                out[f * ch + c] = s0 + (s1 - s0) * frac;
            }
            self.phase += ratio;
            while self.phase >= 1.0 && self.buffered_frames() >= 1 {
                self.phase -= 1.0;
                for _ in 0..ch {
                    self.samples.pop_front();
                }
            }
            produced += 1;
        }
        produced
    }
}
