/// Per-monitor motion snapshot passed to `BitrateAllocator`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MonitorMotionState {
    pub monitor_id: u8,
    /// True if this monitor contains the active cursor or foreground input focus.
    pub is_focused: bool,
    /// Fraction of monitor pixels covered by dirty rects (`0.0` = static idle / 0 FPS).
    pub dirty_pixel_ratio: f32,
}

/// Focus-weighted multi-monitor bitrate allocator.
///
/// - Static monitors (`dirty_pixel_ratio == 0.0`) drop to **0 bps**.
/// - Single active monitor claims **100%** of `total_budget_bps`.
/// - Multiple active monitors grant **75–85%** (default 80%) to the focused monitor and
///   split the remainder proportionally by `dirty_pixel_ratio`.
pub struct BitrateAllocator {
    focus_weight: f32,
}

impl Default for BitrateAllocator {
    fn default() -> Self {
        Self::new(0.80)
    }
}

impl BitrateAllocator {
    pub fn new(focus_weight: f32) -> Self {
        Self {
            focus_weight: focus_weight.clamp(0.75, 0.85),
        }
    }

    pub fn focus_weight(&self) -> f32 {
        self.focus_weight
    }

    /// Allocate `total_budget_bps` across `states`, returning `(monitor_id, allocated_bps)`
    /// in the same order. Sum of allocated bitrates is strictly `<= total_budget_bps`.
    pub fn allocate(&self, total_budget_bps: u64, states: &[MonitorMotionState]) -> Vec<(u8, u64)> {
        let mut out: Vec<(u8, u64)> = states.iter().map(|s| (s.monitor_id, 0)).collect();
        if total_budget_bps == 0 || states.is_empty() {
            return out;
        }

        let active_indices: Vec<usize> = states
            .iter()
            .enumerate()
            .filter_map(|(i, s)| if s.dirty_pixel_ratio > 0.0 { Some(i) } else { None })
            .collect();

        if active_indices.is_empty() {
            return out;
        }
        if active_indices.len() == 1 {
            out[active_indices[0]].1 = total_budget_bps;
            return out;
        }

        let focused_idx = active_indices.iter().copied().find(|&i| states[i].is_focused);
        if let Some(fi) = focused_idx {
            let weight_bps = (self.focus_weight * 10_000.0).round() as u128;
            let focus_bps = ((u128::from(total_budget_bps)) * weight_bps / 10_000u128) as u64;
            let remainder = total_budget_bps.saturating_sub(focus_bps);
            out[fi].1 = focus_bps;

            let others: Vec<usize> = active_indices.into_iter().filter(|&i| i != fi).collect();
            distribute_proportional(remainder, &others, states, &mut out);
        } else {
            distribute_proportional(total_budget_bps, &active_indices, states, &mut out);
        }

        out
    }
}

fn distribute_proportional(
    budget_bps: u64,
    indices: &[usize],
    states: &[MonitorMotionState],
    out: &mut [(u8, u64)],
) {
    if indices.is_empty() || budget_bps == 0 {
        return;
    }
    let total_weight: f64 = indices
        .iter()
        .map(|&i| f64::from(states[i].dirty_pixel_ratio.max(0.0)))
        .sum();
    if total_weight <= f64::EPSILON {
        let share = budget_bps / (indices.len() as u64);
        for &i in indices {
            out[i].1 = out[i].1.saturating_add(share);
        }
        return;
    }

    let mut assigned = 0u64;
    for &i in indices {
        let w = f64::from(states[i].dirty_pixel_ratio.max(0.0));
        let share = ((budget_bps as f64) * (w / total_weight)).floor() as u64;
        out[i].1 = out[i].1.saturating_add(share);
        assigned = assigned.saturating_add(share);
    }
    // Hand any rounding dust to the highest-activity monitor in this group.
    let dust = budget_bps.saturating_sub(assigned);
    if dust > 0 {
        if let Some(&top_i) = indices.iter().max_by(|&&a, &&b| {
            states[a]
                .dirty_pixel_ratio
                .total_cmp(&states[b].dirty_pixel_ratio)
        }) {
            out[top_i].1 = out[top_i].1.saturating_add(dust);
        }
    }
}
