//! Fast, deterministic, zero-driver-quirk 32x32 dirty-tile real-time video codec (`DLTL`).
//!
//! Encodes BGRA8 frames as compact RGB+RLE tile deltas (or full keyframes on request /
//! resolution change) so live Host -> Client streaming works reliably across every GPU
//! and software rasterizer (NVIDIA, AMD, Intel, WARP) with zero black-screen driver quirks.

use bytes::Bytes;

const TILE_SIZE: usize = 32;
const MAGIC: &[u8; 4] = b"DLTL";

/// Output packet of `RealtimeTileCodec::encode_bgra`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedTileFrame {
    pub is_keyframe: bool,
    pub changed_tiles: usize,
    pub bytes: Bytes,
}

/// Real-time 32x32 dirty-tile BGRA8 encoder/decoder with 0-FPS static skip and RLE packing.
#[derive(Debug, Default)]
pub struct RealtimeTileCodec {
    enc_width: u32,
    enc_height: u32,
    prev_enc: Vec<u8>,
    dec_width: u32,
    dec_height: u32,
    dec_canvas: Vec<u8>,
}

impl RealtimeTileCodec {
    pub fn new() -> Self {
        Self::default()
    }

    /// Encode a BGRA8 frame; returns `Ok(None)` when the frame is identical to the previous frame
    /// (0-FPS static desktop idle pause!).
    pub fn encode_bgra(
        &mut self,
        width: u32,
        height: u32,
        bgra: &[u8],
        force_keyframe: bool,
    ) -> Option<EncodedTileFrame> {
        let expected = (width as usize) * (height as usize) * 4;
        if width == 0 || height == 0 || bgra.len() < expected {
            return None;
        }
        let src = &bgra[..expected];
        let resized = self.enc_width != width || self.enc_height != height || self.prev_enc.len() != expected;
        let is_keyframe = force_keyframe || resized;

        let cols = (width as usize).div_ceil(TILE_SIZE);
        let rows = (height as usize).div_ceil(TILE_SIZE);
        let mut dirty_tiles = Vec::new();

        for ty in 0..rows {
            for tx in 0..cols {
                let x0 = tx * TILE_SIZE;
                let y0 = ty * TILE_SIZE;
                let tw = (width as usize - x0).min(TILE_SIZE);
                let th = (height as usize - y0).min(TILE_SIZE);

                let changed = if is_keyframe {
                    true
                } else {
                    let mut diff = false;
                    'scan: for py in 0..th {
                        let start = ((y0 + py) * width as usize + x0) * 4;
                        let end = start + tw * 4;
                        if src[start..end] != self.prev_enc[start..end] {
                            diff = true;
                            break 'scan;
                        }
                    }
                    diff
                };
                if changed {
                    dirty_tiles.push((tx as u16, ty as u16, tw as u8, th as u8));
                }
            }
        }

        if dirty_tiles.is_empty() && !is_keyframe {
            return None;
        }

        let mut out = Vec::with_capacity(16 + dirty_tiles.len() * 64);
        out.extend_from_slice(MAGIC);
        out.push(u8::from(is_keyframe));
        out.extend_from_slice(&(width as u16).to_le_bytes());
        out.extend_from_slice(&(height as u16).to_le_bytes());
        out.extend_from_slice(&(dirty_tiles.len() as u16).to_le_bytes());

        for &(tx, ty, tw, th) in &dirty_tiles {
            out.extend_from_slice(&tx.to_le_bytes());
            out.extend_from_slice(&ty.to_le_bytes());
            out.push(tw);
            out.push(th);
            // Collect compact BGR triples (alpha always 255) and RLE-pack runs of identical pixels.
            let mut pixels = Vec::with_capacity(usize::from(tw) * usize::from(th));
            let x0 = usize::from(tx) * TILE_SIZE;
            let y0 = usize::from(ty) * TILE_SIZE;
            for py in 0..usize::from(th) {
                let row_start = ((y0 + py) * width as usize + x0) * 4;
                for px in 0..usize::from(tw) {
                    let i = row_start + px * 4;
                    pixels.push([src[i], src[i + 1], src[i + 2]]);
                }
            }
            let rle_start = out.len();
            out.extend_from_slice(&0u32.to_le_bytes()); // placeholder for rle byte length
            let mut i = 0usize;
            while i < pixels.len() {
                let p = pixels[i];
                let mut run = 1u8;
                while i + usize::from(run) < pixels.len()
                    && run < 255
                    && pixels[i + usize::from(run)] == p
                {
                    run += 1;
                }
                out.push(run);
                out.extend_from_slice(&p);
                i += usize::from(run);
            }
            let rle_len = (out.len() - rle_start - 4) as u32;
            out[rle_start..rle_start + 4].copy_from_slice(&rle_len.to_le_bytes());
        }

        if resized {
            self.enc_width = width;
            self.enc_height = height;
            self.prev_enc = src.to_vec();
        } else {
            self.prev_enc.copy_from_slice(src);
        }

        Some(EncodedTileFrame {
            is_keyframe,
            changed_tiles: dirty_tiles.len(),
            bytes: Bytes::from(out),
        })
    }

    /// Decode a `DLTL` frame into the internal canvas and return `(width, height, bgra_slice)`.
    pub fn decode_bgra(&mut self, packet: &[u8]) -> Option<(u32, u32, &[u8])> {
        if packet.len() < 11 || &packet[0..4] != MAGIC {
            return None;
        }
        let is_keyframe = packet[4] != 0;
        let width = u32::from(u16::from_le_bytes([packet[5], packet[6]]));
        let height = u32::from(u16::from_le_bytes([packet[7], packet[8]]));
        let tile_count = usize::from(u16::from_le_bytes([packet[9], packet[10]]));
        if width == 0 || height == 0 {
            return None;
        }
        let canvas_len = (width as usize) * (height as usize) * 4;
        if self.dec_width != width || self.dec_height != height || self.dec_canvas.len() != canvas_len {
            if !is_keyframe {
                return None;
            }
            self.dec_width = width;
            self.dec_height = height;
            self.dec_canvas = vec![255u8; canvas_len];
        }

        let mut pos = 11usize;
        for _ in 0..tile_count {
            if packet.len() < pos + 10 {
                return None;
            }
            let tx = usize::from(u16::from_le_bytes([packet[pos], packet[pos + 1]]));
            let ty = usize::from(u16::from_le_bytes([packet[pos + 2], packet[pos + 3]]));
            let tw = usize::from(packet[pos + 4]);
            let th = usize::from(packet[pos + 5]);
            let rle_len = u32::from_le_bytes([
                packet[pos + 6],
                packet[pos + 7],
                packet[pos + 8],
                packet[pos + 9],
            ]) as usize;
            pos += 10;
            if packet.len() < pos + rle_len {
                return None;
            }
            let rle = &packet[pos..pos + rle_len];
            pos += rle_len;

            let x0 = tx * TILE_SIZE;
            let y0 = ty * TILE_SIZE;
            let mut rp = 0usize;
            let mut out_px = 0usize;
            let total_px = tw * th;
            while rp + 4 <= rle.len() && out_px < total_px {
                let run = usize::from(rle[rp]);
                let b = rle[rp + 1];
                let g = rle[rp + 2];
                let r = rle[rp + 3];
                rp += 4;
                for _ in 0..run {
                    if out_px >= total_px {
                        break;
                    }
                    let px = out_px % tw;
                    let py = out_px / tw;
                    let dst_x = x0 + px;
                    let dst_y = y0 + py;
                    if dst_x < width as usize && dst_y < height as usize {
                        let di = (dst_y * width as usize + dst_x) * 4;
                        self.dec_canvas[di] = b;
                        self.dec_canvas[di + 1] = g;
                        self.dec_canvas[di + 2] = r;
                        self.dec_canvas[di + 3] = 255;
                    }
                    out_px += 1;
                }
            }
        }

        Some((self.dec_width, self.dec_height, &self.dec_canvas))
    }
}
