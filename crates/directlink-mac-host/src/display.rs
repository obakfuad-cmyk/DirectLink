//! The Mac's displays.

use directlink_proto::MonitorDescriptor;
use objc2_core_foundation::CGRect;
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode, CGError, CGGetActiveDisplayList,
    CGMainDisplayID,
};

const MAX_DISPLAYS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Display {
    pub id: CGDirectDisplayID,
    /// Place on the desktop in points. This is what the pointer uses.
    pub bounds: CGRect,
    /// Size in pixels.
    pub pixels: (u32, u32),
    /// 0 if the display does not say.
    pub refresh_hz: f64,
}

/// Active displays, the main one first. The place in the list is the monitor's number.
pub fn displays() -> Vec<Display> {
    let mut ids = [0; MAX_DISPLAYS];
    let mut count = 0;
    // SAFETY: The system writes at most `MAX_DISPLAYS` ids.
    let status = unsafe { CGGetActiveDisplayList(MAX_DISPLAYS as u32, ids.as_mut_ptr(), &mut count) };
    if status != CGError::Success {
        return Vec::new();
    }
    let main = CGMainDisplayID();
    let mut ids = ids[..(count as usize).min(MAX_DISPLAYS)].to_vec();
    ids.sort_by_key(|id| *id != main);
    ids.into_iter()
        .filter_map(|id| {
            let mode = CGDisplayCopyDisplayMode(id)?;
            let pixels =
                (CGDisplayMode::pixel_width(Some(&mode)) as u32, CGDisplayMode::pixel_height(Some(&mode)) as u32);
            let refresh_hz = CGDisplayMode::refresh_rate(Some(&mode));
            (pixels.0 > 0 && pixels.1 > 0).then(|| Display { id, bounds: CGDisplayBounds(id), pixels, refresh_hz })
        })
        .collect()
}

pub fn monitors() -> Option<Vec<MonitorDescriptor>> {
    let list = displays();
    (!list.is_empty()).then(|| {
        list.iter()
            .enumerate()
            .map(|(i, d)| MonitorDescriptor {
                monitor_id: i as u8,
                name: format!("Display {}", i + 1),
                left: d.bounds.origin.x as i32,
                top: d.bounds.origin.y as i32,
                width: d.pixels.0,
                height: d.pixels.1,
                dpi: (96.0 * f64::from(d.pixels.0) / d.bounds.size.width.max(1.0)) as u32,
                refresh_hz_millihz: if d.refresh_hz > 0.0 { (d.refresh_hz * 1000.0) as u32 } else { 60_000 },
                hdr_capable: false,
                primary: i == 0,
                virtual_display: false,
            })
            .collect()
    })
}

/// The largest even size within `max` that keeps the proportions of `size`. Never larger than `size`.
pub fn fit((w, h): (u32, u32), (max_w, max_h): (u32, u32)) -> (u32, u32) {
    let k = (f64::from(max_w) / f64::from(w)).min(f64::from(max_h) / f64::from(h)).min(1.0);
    let even = |v: u32| (((f64::from(v) * k) / 2.0).round() as u32 * 2).max(2);
    (even(w), even(h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_keep_their_proportions() {
        assert_eq!(fit((2940, 1912), (1920, 1080)), (1660, 1080));
        assert_eq!(fit((1920, 1080), (3840, 2160)), (1920, 1080));
        assert_eq!(fit((3024, 1964), (3840, 2160)), (3024, 1964));
    }
}
