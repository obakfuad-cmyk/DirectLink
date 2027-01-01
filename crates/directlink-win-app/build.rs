//! Draws the app icon and links it, with version details, into both programs.
//!
//! The MSVC linker takes compiled resource files (.res) directly. Their format is simple enough to
//! write here, which avoids needing rc.exe from the Windows SDK.

use std::path::PathBuf;

const ICON_SIZES: [u32; 9] = [16, 20, 24, 32, 40, 48, 64, 128, 256];
const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let icons: Vec<Vec<u8>> = ICON_SIZES.iter().map(|&n| icon_image(n)).collect();
    for (bin, description) in [("DirectLink", "DirectLink"), ("directlink-cli", "DirectLink command line")] {
        let mut res = Vec::new();
        resource(&mut res, 0, 0, &[]); // marks a 32-bit resource file
        for (i, image) in icons.iter().enumerate() {
            resource(&mut res, RT_ICON, i as u16 + 1, image);
        }
        resource(&mut res, RT_GROUP_ICON, 1, &icon_group(&icons));
        resource(&mut res, RT_VERSION, 1, &version_info(bin, description));
        let path = out.join(format!("{bin}.res"));
        std::fs::write(&path, res).expect("write resources");
        println!("cargo:rustc-link-arg-bin={bin}={}", path.display());
    }
}

fn resource(out: &mut Vec<u8>, kind: u16, id: u16, data: &[u8]) {
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(32u32.to_le_bytes());
    let (flags, language) = if kind == 0 { (0, 0) } else { (0x1030, 0x0409) };
    for v in [0xFFFF, kind, 0xFFFF, id, 0, 0, flags, language, 0, 0, 0, 0] {
        out.extend(u16::to_le_bytes(v));
    }
    out.extend(data);
    pad(out);
}

fn pad(out: &mut Vec<u8>) {
    out.resize(out.len().next_multiple_of(4), 0);
}

// ---- Icon ----

fn icon_group(icons: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for v in [0, 1, icons.len() as u16] {
        out.extend(v.to_le_bytes());
    }
    for (i, (image, size)) in icons.iter().zip(ICON_SIZES).enumerate() {
        // 256 is stored as 0.
        out.extend([size as u8, size as u8, 0, 0, 1, 0, 32, 0]);
        out.extend((image.len() as u32).to_le_bytes());
        out.extend((i as u16 + 1).to_le_bytes());
    }
    out
}

/// Bitmap of the icon, bottom row first, followed by an empty transparency mask.
fn icon_image(n: u32) -> Vec<u8> {
    let mut out = Vec::new();
    for v in [40, n, n * 2, 1 | 32 << 16, 0, 0, 0, 0, 0, 0] {
        out.extend(v.to_le_bytes());
    }
    for y in (0..n).rev() {
        for x in 0..n {
            out.extend(icon_pixel(n, x, y));
        }
    }
    out.resize(out.len() + (n.div_ceil(32) * 4 * n) as usize, 0);
    out
}

/// BGRA of one pixel, averaged over samples within it.
fn icon_pixel(n: u32, x: u32, y: u32) -> [u8; 4] {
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

// ---- Version details ----

fn version_info(bin: &str, description: &str) -> Vec<u8> {
    let version = std::env::var("CARGO_PKG_VERSION").expect("version");
    let part = |name: &str| -> u32 {
        std::env::var(format!("CARGO_PKG_VERSION_{name}")).ok().and_then(|v| v.parse().ok()).unwrap_or(0)
    };
    let (high, low) = (part("MAJOR") << 16 | part("MINOR"), part("PATCH") << 16);
    let fixed: Vec<u8> = [0xFEEF_04BD, 0x0001_0000, high, low, high, low, 0x3F, 0, 0x0004_0004, 1, 0, 0, 0]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let original = format!("{bin}.exe");
    let strings: Vec<Vec<u8>> = [
        ("FileDescription", description),
        ("FileVersion", &version),
        ("InternalName", bin),
        ("OriginalFilename", &original),
        ("ProductName", "DirectLink"),
        ("ProductVersion", &version),
    ]
    .into_iter()
    .map(|(key, value)| {
        let value: Vec<u8> = value.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
        block(key, true, &value, &[])
    })
    .collect();
    let table = block("040904B0", true, &[], &strings);
    let translation = block("Translation", false, &[0x09, 0x04, 0xB0, 0x04], &[]);
    block(
        "VS_VERSION_INFO",
        false,
        &fixed,
        &[block("StringFileInfo", true, &[], &[table]), block("VarFileInfo", true, &[], &[translation])],
    )
}

/// One node of a version resource.
fn block(key: &str, text: bool, value: &[u8], children: &[Vec<u8>]) -> Vec<u8> {
    let value_len = if text { value.len() / 2 } else { value.len() } as u16;
    let mut out = vec![0, 0];
    out.extend(value_len.to_le_bytes());
    out.extend(u16::from(text).to_le_bytes());
    out.extend(key.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
    pad(&mut out);
    out.extend(value);
    for child in children {
        pad(&mut out);
        out.extend(child);
    }
    let len = out.len() as u16;
    out[..2].copy_from_slice(&len.to_le_bytes());
    out
}
