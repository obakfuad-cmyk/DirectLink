use std::collections::VecDeque;

/// Congestion state emitted by the clock-skew-invariant OWD Trendline estimator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CongestionState {
    Underusing,
    Normal,
    Overusing,
}

/// Output sample produced by `OwdEstimator::on_packet`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OwdSample {
    /// Filtered queuing delay above baseline (`>= 0` indicates buffer buildup).
    pub queuing_delay_us: i64,
    /// Ordinary least-squares slope of queuing delay (us per sample).
    pub trendline_slope: f64,
    pub state: CongestionState,
}

/// Clock-skew-invariant One-Way Delay (OWD) variation & trendline estimator
/// (WebRTC GCC style) driven by 64-bit monotonic microsecond sender/receiver timestamps.
pub struct OwdEstimator {
    window_size: usize,
    prev_send_ts_us: Option<u64>,
    prev_recv_ts_us: Option<u64>,
    accumulated_delay_us: i64,
    smoothed_delay_us: f64,
    baseline_window: VecDeque<(u64, f64)>,
    trend_window: VecDeque<(f64, f64)>,
    sample_index: u64,
    overuse_threshold_us: i64,
    overuse_slope_threshold: f64,
    smoothing_alpha: f64,
}

impl Default for OwdEstimator {
    fn default() -> Self {
        Self::new(20)
    }
}

impl OwdEstimator {
    pub fn new(window_size: usize) -> Self {
        let win = window_size.max(4);
        Self {
            window_size: win,
            prev_send_ts_us: None,
            prev_recv_ts_us: None,
            accumulated_delay_us: 0,
            smoothed_delay_us: 0.0,
            baseline_window: VecDeque::with_capacity(win * 2),
            trend_window: VecDeque::with_capacity(win),
            sample_index: 0,
            overuse_threshold_us: 2_500,
            overuse_slope_threshold: 120.0,
            smoothing_alpha: 0.25,
        }
    }

    pub fn reset(&mut self) {
        self.prev_send_ts_us = None;
        self.prev_recv_ts_us = None;
        self.accumulated_delay_us = 0;
        self.smoothed_delay_us = 0.0;
        self.baseline_window.clear();
        self.trend_window.clear();
        self.sample_index = 0;
    }

    /// Feed a packet timing observation `(send_ts_us, recv_ts_us)` and return updated state.
    pub fn on_packet(&mut self, send_ts_us: u64, recv_ts_us: u64) -> OwdSample {
        let (Some(prev_send), Some(prev_recv)) = (self.prev_send_ts_us, self.prev_recv_ts_us) else {
            self.prev_send_ts_us = Some(send_ts_us);
            self.prev_recv_ts_us = Some(recv_ts_us);
            return OwdSample {
                queuing_delay_us: 0,
                trendline_slope: 0.0,
                state: CongestionState::Normal,
            };
        };

        self.prev_send_ts_us = Some(send_ts_us);
        self.prev_recv_ts_us = Some(recv_ts_us);

        // Inter-arrival delay delta cancels constant clock offset between Host and Client.
        let send_delta = send_ts_us as i128 - prev_send as i128;
        let recv_delta = recv_ts_us as i128 - prev_recv as i128;
        let owd_delta = (recv_delta - send_delta).clamp(-500_000, 500_000) as i64;

        self.accumulated_delay_us = self
            .accumulated_delay_us
            .saturating_add(owd_delta)
            .clamp(-1_000_000, 1_000_000);

        let acc_f = self.accumulated_delay_us as f64;
        self.smoothed_delay_us = if self.sample_index == 0 {
            acc_f
        } else {
            self.smoothing_alpha * acc_f + (1.0 - self.smoothing_alpha) * self.smoothed_delay_us
        };

        // Keep a sliding window minimum as the drift-adaptive baseline.
        self.baseline_window
            .push_back((recv_ts_us, self.smoothed_delay_us));
        let baseline_horizon_us = 10_000_000u64;
        while let Some(&(ts, _)) = self.baseline_window.front() {
            if recv_ts_us.saturating_sub(ts) > baseline_horizon_us
                || self.baseline_window.len() > 256
            {
                self.baseline_window.pop_front();
            } else {
                break;
            }
        }
        let baseline = self
            .baseline_window
            .iter()
            .map(|&(_, d)| d)
            .fold(f64::INFINITY, f64::min);
        let queuing_delay_us = (self.smoothed_delay_us - baseline).round() as i64;

        self.sample_index = self.sample_index.saturating_add(1);
        self.trend_window
            .push_back((self.sample_index as f64, queuing_delay_us as f64));
        while self.trend_window.len() > self.window_size {
            self.trend_window.pop_front();
        }

        let slope = compute_ols_slope(&self.trend_window);
        let state = if queuing_delay_us >= self.overuse_threshold_us
            || (queuing_delay_us > 1_000 && slope > self.overuse_slope_threshold)
        {
            CongestionState::Overusing
        } else if queuing_delay_us < 500 && slope < -self.overuse_slope_threshold {
            CongestionState::Underusing
        } else {
            CongestionState::Normal
        };

        OwdSample {
            queuing_delay_us,
            trendline_slope: slope,
            state,
        }
    }
}

fn compute_ols_slope(samples: &VecDeque<(f64, f64)>) -> f64 {
    let n = samples.len();
    if n < 2 {
        return 0.0;
    }
    let nf = n as f64;
    let sum_x: f64 = samples.iter().map(|&(x, _)| x).sum();
    let sum_y: f64 = samples.iter().map(|&(_, y)| y).sum();
    let mean_x = sum_x / nf;
    let mean_y = sum_y / nf;

    let mut num = 0.0;
    let mut den = 0.0;
    for &(x, y) in samples {
        let dx = x - mean_x;
        let dy = y - mean_y;
        num += dx * dy;
        den += dx * dx;
    }
    if den <= f64::EPSILON {
        0.0
    } else {
        num / den
    }
}
