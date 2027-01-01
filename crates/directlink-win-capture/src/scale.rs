//! Converts captured desktop rows to BGRA8 and shrinks them by area averaging.
//!
//! Every source pixel contributes to the result, which keeps thin strokes in text legible.
//! Nearest-neighbour sampling drops whole rows and columns instead.

use std::sync::OnceLock;

/// Pixel layout of the source rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceFormat {
    Bgra8,
    Rgb10A2,
    RgbaF16,
}

impl SourceFormat {
    fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Bgra8 | Self::Rgb10A2 => 4,
            Self::RgbaF16 => 8,
        }
    }
}

/// Largest even size that fits `(max_w, max_h)` with the source aspect ratio. Never enlarges.
pub fn fit_even(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let ratio = (max_w.max(16) as f32 / src_w.max(1) as f32)
        .min(max_h.max(16) as f32 / src_h.max(1) as f32)
        .min(1.0);
    let fit = |v: u32| ((v as f32 * ratio).round() as u32 & !1).max(16);
    (fit(src_w), fit(src_h))
}

/// Source pixels covered by one output pixel. Weights add up to 256.
struct Span {
    start: usize,
    weights: Vec<u32>,
}

fn spans(src: usize, dst: usize) -> Vec<Span> {
    let step = src as f64 / dst as f64;
    (0..dst)
        .map(|i| {
            let (a, b) = (i as f64 * step, ((i + 1) as f64 * step).min(src as f64));
            let start = (a as usize).min(src - 1);
            let end = (b.ceil() as usize).clamp(start + 1, src);
            let mut weights: Vec<u32> = (start..end)
                .map(|p| {
                    let cover = (b.min(p as f64 + 1.0) - a.max(p as f64)).max(0.0);
                    (cover / (b - a) * 256.0).round() as u32
                })
                .collect();
            // Put the rounding error on the heaviest tap so flat areas keep their exact value.
            let sum: u32 = weights.iter().sum();
            if let Some(max) = weights.iter_mut().max() {
                *max = (*max + 256).saturating_sub(sum);
            }
            Span { start, weights }
        })
        .collect()
}

/// Convert and scale `src` (`src_w` x `src_h`, `pitch` bytes per row) into tightly packed BGRA8.
#[allow(clippy::too_many_arguments)]
pub fn convert_and_scale(
    src: &[u8],
    pitch: usize,
    format: SourceFormat,
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    out: &mut Vec<u8>,
) {
    out.resize(dst_w * dst_h * 4, 255);
    let row_bytes = src_w * format.bytes_per_pixel();
    if dst_w == 0 || dst_h == 0 || pitch < row_bytes || src.len() < pitch * (src_h - 1) + row_bytes {
        return;
    }
    let same_size = src_w == dst_w && src_h == dst_h;
    let (xs, ys) = if same_size {
        (Vec::new(), Vec::new())
    } else {
        (spans(src_w, dst_w), spans(src_h, dst_h))
    };

    let render = |first_row: usize, chunk: &mut [u8]| {
        let mut converted = vec![0u8; if format == SourceFormat::Bgra8 { 0 } else { src_w * 4 }];
        let mut acc = vec![0u32; if same_size { 0 } else { src_w * 4 }];
        for (i, dst_row) in chunk.chunks_exact_mut(dst_w * 4).enumerate() {
            let y = first_row + i;
            let source_row = |sy: usize| &src[sy * pitch..sy * pitch + row_bytes];
            if same_size {
                convert_row(source_row(y), format, dst_row);
                continue;
            }
            acc.fill(0);
            for (k, &wy) in ys[y].weights.iter().enumerate() {
                let raw = source_row(ys[y].start + k);
                let row: &[u8] = if format == SourceFormat::Bgra8 {
                    raw
                } else {
                    convert_row(raw, format, &mut converted);
                    &converted
                };
                for (a, &p) in acc.iter_mut().zip(row) {
                    *a += u32::from(p) * wy;
                }
            }
            for (px, span) in dst_row.chunks_exact_mut(4).zip(&xs) {
                let mut sum = [0u32; 3];
                let taps = acc[span.start * 4..].chunks_exact(4);
                for (tap, &wx) in taps.zip(&span.weights) {
                    for c in 0..3 {
                        sum[c] += tap[c] * wx;
                    }
                }
                for c in 0..3 {
                    px[c] = ((sum[c] + 0x8000) >> 16) as u8;
                }
                px[3] = 255;
            }
        }
    };

    let workers = if src_w * src_h < 640 * 480 {
        1
    } else {
        std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(1, 8)
    };
    let rows = dst_h.div_ceil(workers);
    if workers == 1 {
        render(0, out);
        return;
    }
    std::thread::scope(|s| {
        for (i, chunk) in out.chunks_mut(rows * dst_w * 4).enumerate() {
            let render = &render;
            s.spawn(move || render(i * rows, chunk));
        }
    });
}

/// Turn a picture the way a monitor with this `DXGI_MODE_ROTATION` shows it.
pub fn rotate_bgra(src: &[u8], w: usize, h: usize, rotation: u32) -> Vec<u8> {
    let (out_w, out_h) = if matches!(rotation, 2 | 4) { (h, w) } else { (w, h) };
    let mut out = Vec::with_capacity(src.len());
    for y in 0..out_h {
        for x in 0..out_w {
            let (sx, sy) = match rotation {
                2 => (y, out_w - 1 - x),
                3 => (w - 1 - x, h - 1 - y),
                4 => (out_h - 1 - y, x),
                _ => (x, y),
            };
            let i = (sy * w + sx) * 4;
            out.extend_from_slice(&src[i..i + 4]);
        }
    }
    out
}

fn convert_row(src: &[u8], format: SourceFormat, dst: &mut [u8]) {
    match format {
        SourceFormat::Bgra8 => dst.copy_from_slice(&src[..dst.len()]),
        SourceFormat::Rgb10A2 => {
            for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                let v = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                d.copy_from_slice(&[(v >> 22) as u8, (v >> 12) as u8, (v >> 2) as u8, 255]);
            }
        }
        SourceFormat::RgbaF16 => {
            let lut = hdr_lut();
            let at = |s: &[u8], i: usize| lut[usize::from(u16::from_le_bytes([s[i], s[i + 1]]))];
            for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(8)) {
                d.copy_from_slice(&[at(s, 4), at(s, 2), at(s, 0), 255]);
            }
        }
    }
}

/// Tone-mapped sRGB for every half-float value. Evaluating the curve per pixel takes `powf` three
/// times per pixel, far too slow for a full desktop.
fn hdr_lut() -> &'static [u8] {
    static LUT: OnceLock<Vec<u8>> = OnceLock::new();
    LUT.get_or_init(|| (0..=u16::MAX).map(hdr_f16_to_srgb_u8).collect())
}

fn hdr_f16_to_srgb_u8(h: u16) -> u8 {
    let (exp, mant) = (i32::from((h >> 10) & 0x1F), u32::from(h & 0x3FF));
    if h >> 15 != 0 {
        return 0;
    }
    let lin = match exp {
        0 => mant as f32 / 16_777_216.0,
        31 => 1.0,
        _ => f32::from_bits((((exp - 15 + 127) as u32) << 23) | (mant << 13)),
    };
    // Gentle highlight roll-off that maps SDR white (1.0) to 1.0.
    let mapped = (lin * 1.15) / (1.0 + lin * 0.15);
    (mapped.min(1.0).powf(1.0 / 2.2) * 255.0).round() as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_colour_survives_any_scale_exactly() {
        let src = [10u8, 120, 250, 255].repeat(101 * 67);
        let mut out = Vec::new();
        for (w, h) in [(101, 67), (64, 40), (50, 34), (33, 20)] {
            convert_and_scale(&src, 101 * 4, SourceFormat::Bgra8, 101, 67, w, h, &mut out);
            assert!(out.chunks(4).all(|p| p == [10, 120, 250, 255]), "{w}x{h}");
        }
    }

    #[test]
    fn thin_lines_are_averaged_not_dropped() {
        // One white column in ten, at a position nearest-neighbour 2:1 sampling would skip.
        let mut src = vec![0u8; 100 * 20 * 4];
        for (i, p) in src.chunks_mut(4).enumerate() {
            p.copy_from_slice(&if i % 100 % 10 == 1 { [255; 4] } else { [0, 0, 0, 255] });
        }
        let mut out = Vec::new();
        convert_and_scale(&src, 400, SourceFormat::Bgra8, 100, 20, 50, 10, &mut out);
        assert_eq!(out[0], 128);
        assert_eq!(out[4], 0);
    }

    #[test]
    fn padded_rows_and_wide_formats_convert() {
        let mut out = Vec::new();
        // 16x16 of pure red in RGB10A2 with 32 bytes of row padding.
        let mut row = 0x3FFu32.to_le_bytes().repeat(16);
        row.extend([0xEE; 32]);
        convert_and_scale(&row.repeat(16), 96, SourceFormat::Rgb10A2, 16, 16, 16, 16, &mut out);
        assert!(out.chunks(4).all(|p| p == [0, 0, 255, 255]));
        // Half-float 1.0 is SDR white.
        let src = 0x3C00u16.to_le_bytes().repeat(4 * 16 * 16);
        convert_and_scale(&src, 128, SourceFormat::RgbaF16, 16, 16, 16, 16, &mut out);
        assert!(out.iter().all(|&b| b == 255));
    }

    #[test]
    fn fit_keeps_aspect_and_never_enlarges() {
        assert_eq!(fit_even(3840, 2160, 2560, 1440), (2560, 1440));
        assert_eq!(fit_even(1920, 1080, 2560, 1440), (1920, 1080));
        assert_eq!(fit_even(1200, 1920, 1920, 1080), (674, 1080));
    }
}
