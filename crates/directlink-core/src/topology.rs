use directlink_proto::MonitorDescriptor;

use crate::traits::CoreError;

/// Axis-aligned bounding rectangle in Windows virtual desktop pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl VirtualRect {
    pub fn width(&self) -> u32 {
        (i64::from(self.right) - i64::from(self.left)).max(0) as u32
    }

    pub fn height(&self) -> u32 {
        (i64::from(self.bottom) - i64::from(self.top)).max(0) as u32
    }
}

/// Cardinal direction for screen-edge monitor fast switching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeDirection {
    Left,
    Right,
    Up,
    Down,
}

/// Unified multi-monitor Display Topology Graph with mixed-DPI normalized coordinate mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayTopology {
    monitors: Vec<MonitorDescriptor>,
}

impl DisplayTopology {
    pub fn new(monitors: Vec<MonitorDescriptor>) -> Result<Self, CoreError> {
        if monitors.is_empty() {
            return Err(CoreError::InvalidTopology("topology must contain at least one monitor"));
        }
        for m in &monitors {
            if m.width == 0 || m.height == 0 {
                return Err(CoreError::InvalidTopology("monitor dimensions must be non-zero"));
            }
        }
        Ok(Self { monitors })
    }

    pub fn monitors(&self) -> &[MonitorDescriptor] {
        &self.monitors
    }

    pub fn get(&self, monitor_id: u8) -> Option<&MonitorDescriptor> {
        self.monitors.iter().find(|m| m.monitor_id == monitor_id)
    }

    /// Bounding rectangle encompassing all monitors in virtual desktop coordinates.
    pub fn virtual_desktop_bounds(&self) -> VirtualRect {
        let mut left = i32::MAX;
        let mut top = i32::MAX;
        let mut right = i32::MIN;
        let mut bottom = i32::MIN;
        for m in &self.monitors {
            left = left.min(m.left);
            top = top.min(m.top);
            right = right.max(m.left.saturating_add(m.width as i32));
            bottom = bottom.max(m.top.saturating_add(m.height as i32));
        }
        VirtualRect {
            left,
            top,
            right,
            bottom,
        }
    }

    /// Convert virtual desktop pixel coordinates to `(monitor_id, norm_x, norm_y)` in `[0.0..=1.0]`.
    pub fn virtual_to_normalized(&self, vx: i32, vy: i32) -> Option<(u8, f32, f32)> {
        for m in &self.monitors {
            let right = m.left.saturating_add(m.width as i32);
            let bottom = m.top.saturating_add(m.height as i32);
            if vx >= m.left && vx < right && vy >= m.top && vy < bottom {
                let nx = if m.width <= 1 {
                    0.0
                } else {
                    (vx - m.left) as f32 / (m.width - 1) as f32
                };
                let ny = if m.height <= 1 {
                    0.0
                } else {
                    (vy - m.top) as f32 / (m.height - 1) as f32
                };
                return Some((m.monitor_id, nx.clamp(0.0, 1.0), ny.clamp(0.0, 1.0)));
            }
        }
        None
    }

    /// Convert normalized per-monitor coordinates back to exact virtual desktop pixel coordinates.
    pub fn normalized_to_virtual(&self, monitor_id: u8, nx: f32, ny: f32) -> Option<(i32, i32)> {
        let m = self.get(monitor_id)?;
        let cx = nx.clamp(0.0, 1.0);
        let cy = ny.clamp(0.0, 1.0);
        let px = if m.width <= 1 {
            m.left
        } else {
            m.left + (cx * (m.width - 1) as f32).round() as i32
        };
        let py = if m.height <= 1 {
            m.top
        } else {
            m.top + (cy * (m.height - 1) as f32).round() as i32
        };
        Some((px, py))
    }

    /// Map normalized per-monitor coordinates `[0.0..=1.0]` to Windows `SendInput`
    /// `MOUSEEVENTF_VIRTUALDESK` normalized space (`0..=65535`) using the exact `win32k`
    /// pixel-center inverse (`floor(((px - v_left) + 0.5) * 65536 / v_width)`), guaranteeing
    /// that boundary/corner pixels NEVER spill onto an adjacent stacked or negative-origin monitor.
    #[allow(clippy::too_many_arguments)]
    pub fn normalized_to_sendinput_abs_with_bounds(
        &self,
        monitor_id: u8,
        nx: f32,
        ny: f32,
        v_left: i32,
        v_top: i32,
        v_width: u32,
        v_height: u32,
    ) -> Option<(i32, i32)> {
        let m = self.get(monitor_id)?;
        let (px, py) = self.normalized_to_virtual(monitor_id, nx, ny)?;
        let max_x = m.left.saturating_add(m.width as i32 - 1);
        let max_y = m.top.saturating_add(m.height as i32 - 1);
        let clamped_x = px.clamp(m.left, max_x);
        let clamped_y = py.clamp(m.top, max_y);
        let w = v_width.max(1) as f64;
        let h = v_height.max(1) as f64;
        let ax = ((((clamped_x - v_left) as f64) + 0.5) * 65536.0 / w)
            .floor()
            .clamp(0.0, 65535.0) as i32;
        let ay = ((((clamped_y - v_top) as f64) + 0.5) * 65536.0 / h)
            .floor()
            .clamp(0.0, 65535.0) as i32;
        Some((ax, ay))
    }

    /// Map normalized per-monitor coordinates to Windows `SendInput` `MOUSEEVENTF_VIRTUALDESK`
    /// normalized space (`0..=65535`).
    pub fn normalized_to_sendinput_abs(
        &self,
        monitor_id: u8,
        nx: f32,
        ny: f32,
    ) -> Option<(i32, i32)> {
        let bounds = self.virtual_desktop_bounds();
        self.normalized_to_sendinput_abs_with_bounds(
            monitor_id,
            nx,
            ny,
            bounds.left,
            bounds.top,
            bounds.width(),
            bounds.height(),
        )
    }

    /// Find the closest adjacent monitor in the given cardinal direction (for screen-edge bump).
    pub fn find_adjacent_monitor(&self, monitor_id: u8, dir: EdgeDirection) -> Option<u8> {
        let src = self.get(monitor_id)?;
        let src_cx = src.left + (src.width as i32) / 2;
        let src_cy = src.top + (src.height as i32) / 2;

        let mut best: Option<(i64, u8)> = None;
        for cand in &self.monitors {
            if cand.monitor_id == monitor_id {
                continue;
            }
            let cand_cx = cand.left + (cand.width as i32) / 2;
            let cand_cy = cand.top + (cand.height as i32) / 2;
            let dx = i64::from(cand_cx) - i64::from(src_cx);
            let dy = i64::from(cand_cy) - i64::from(src_cy);

            let matches_dir = match dir {
                EdgeDirection::Left => dx < 0,
                EdgeDirection::Right => dx > 0,
                EdgeDirection::Up => dy < 0,
                EdgeDirection::Down => dy > 0,
            };
            if !matches_dir {
                continue;
            }
            let dist_sq = dx * dx + dy * dy;
            if best.is_none_or(|(best_d, _)| dist_sq < best_d) {
                best = Some((dist_sq, cand.monitor_id));
            }
        }
        best.map(|(_, id)| id)
    }
}
