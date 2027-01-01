//! Drawing of the app icon. Used by build programs, which include this file by its path.

/// BGRA of one pixel, averaged over samples within it.
pub fn icon_pixel(n: u32, x: u32, y: u32) -> [u8; 4] {
    const SAMPLES: u32 = 6;
    let (mut sum, mut covered) = ([0.0f32; 3], 0.0f32);
    for i in 0..SAMPLES * SAMPLES {
        let at = |p: u32, s: u32| (p as f32 + (s as f32 + 0.5) / SAMPLES as f32) * 256.0 / n as f32;
        if let Some(c) = icon_color(at(x, i % SAMPLES), at(y, i / SAMPLES), n >= 32) {
            covered += 1.0;
            for (sum, c) in sum.iter_mut().zip(c) {
                *sum += c;
            }
        }
    }
    let [r, g, b] = sum.map(|s| (s / covered.max(1.0)).round() as u8);
    [b, g, r, (covered * 255.0 / (SAMPLES * SAMPLES) as f32).round() as u8]
}

/// The icon on a 256 x 256 grid: two linked screens on a blue to violet tile.
/// `logo` in `ui/widgets.rs` draws the same thing.
fn icon_color(x: f32, y: f32, detailed: bool) -> Option<[f32; 3]> {
    let inside = |l: f32, t: f32, r: f32, b: f32, radius: f32| {
        let dx = (l + radius - x).max(x - (r - radius)).max(0.0);
        let dy = (t + radius - y).max(y - (b - radius)).max(0.0);
        dx * dx + dy * dy <= radius * radius
    };
    if !inside(10.0, 10.0, 246.0, 246.0, 56.0) {
        return None;
    }
    let t = (x + y) / 512.0;
    let mix = |a: [f32; 3], b: [f32; 3], t: f32| [0, 1, 2].map(|i| a[i] + (b[i] - a[i]) * t);
    let tile = mix([56.0, 172.0, 255.0], [98.0, 62.0, 238.0], t);
    let white = [255.0; 3];
    if inside(92.0, 102.0, 212.0, 192.0, 16.0) {
        let pointer = [(132.0, 118.0), (132.0, 174.0), (146.0, 161.0), (168.0, 158.0)];
        return Some(if detailed && in_polygon(&pointer, x, y) { tile } else { white });
    }
    let gap = inside(81.0, 91.0, 223.0, 203.0, 26.0);
    if !gap && inside(44.0, 58.0, 164.0, 148.0, 16.0) {
        return Some(mix(tile, white, 0.58));
    }
    Some(tile)
}

fn in_polygon(points: &[(f32, f32)], x: f32, y: f32) -> bool {
    let mut inside = false;
    for (i, &(x1, y1)) in points.iter().enumerate() {
        let (x2, y2) = points[(i + 1) % points.len()];
        if (y1 > y) != (y2 > y) && x < (x2 - x1) * (y - y1) / (y2 - y1) + x1 {
            inside = !inside;
        }
    }
    inside
}
