//! Software video and audio coding shared by all systems.

pub mod audio_codec;
pub mod dct_codec;
pub mod error;
pub mod jitter;
pub mod tile_codec;

pub use audio_codec::{LowDelayAudioCodec, CHANNELS, FRAME_SAMPLES_2_5MS, FRAME_SAMPLES_5MS, SAMPLE_RATE};
pub use dct_codec::{EncodedDctFrame, RealtimeDctCodec};
pub use error::AudioError;
pub use jitter::AdaptiveAudioJitterBuffer;
pub use tile_codec::{EncodedTileFrame, RealtimeTileCodec};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_codec_2_5ms_and_5ms_round_trip_and_plc() {
        for &frame_len in &[FRAME_SAMPLES_2_5MS, FRAME_SAMPLES_5MS] {
            let mut enc = LowDelayAudioCodec::new(frame_len).expect("enc");
            let mut dec = LowDelayAudioCodec::new(frame_len).expect("dec");
            let pcm: Vec<f32> = (0..frame_len * CHANNELS)
                .map(|i| ((i as f32 * 0.1).sin()) * 0.7)
                .collect();

            let pkt = enc.encode(&pcm).expect("encode");
            let decoded = dec.decode(&pkt).expect("decode");
            assert_eq!(decoded.len(), pcm.len());

            // Verify high signal fidelity (low max error)
            let max_err = pcm
                .iter()
                .zip(decoded.iter())
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(max_err < 0.05, "max reconstruction error too high: {max_err}");

            // Verify PLC smoothly attenuates lost frames instead of emitting clicks/zeros
            let plc1 = dec.conceal_loss();
            let plc2 = dec.conceal_loss();
            let e1: f32 = plc1.iter().map(|s| s.abs()).sum();
            let e2: f32 = plc2.iter().map(|s| s.abs()).sum();
            assert!(e1 > 0.0 && e2 < e1);
        }
    }

    #[test]
    fn adaptive_jitter_buffer_micro_pitch_drift_correction() {
        let mut jb = AdaptiveAudioJitterBuffer::new(240, 2);
        // Under-filled -> slightly slows down (< 1.0)
        jb.push_interleaved(&vec![0.5f32; 120 * 2]);
        assert!(jb.drift_ratio() < 1.0 && jb.drift_ratio() >= 0.995);

        // Over-filled -> slightly speeds up (> 1.0)
        jb.push_interleaved(&vec![0.5f32; 600 * 2]);
        assert!(jb.drift_ratio() > 1.0 && jb.drift_ratio() <= 1.005);

        let mut out = vec![0.0f32; 240 * 2];
        let pulled = jb.pull_interleaved(&mut out);
        assert_eq!(pulled, 240);
    }

    #[test]
    fn jitter_buffer_skips_backlog_and_refills_after_underrun() {
        let mut jb = AdaptiveAudioJitterBuffer::new(240, 2);
        let mut out = vec![1.0f32; 120 * 2];
        jb.push_interleaved(&[0.5; 100 * 2]);
        assert_eq!(jb.pull_interleaved(&mut out), 0, "waits for the target fill");
        assert!(out.iter().all(|&s| s == 0.0));
        jb.push_interleaved(&vec![0.5; 5000 * 2]);
        assert_eq!(jb.buffered_frames(), 240, "backlog is skipped");
        assert_eq!(jb.pull_interleaved(&mut out), 120);
    }

    #[test]
    fn realtime_tile_codec_keyframe_delta_and_static_skip() {
        let mut enc = RealtimeTileCodec::new();
        let mut dec = RealtimeTileCodec::new();

        let (w, h) = (64u32, 64u32);
        let mut frame = vec![255u8; (w * h * 4) as usize];
        for i in 0..(w * h) as usize {
            frame[i * 4] = 20;
            frame[i * 4 + 1] = 120;
            frame[i * 4 + 2] = 240;
            frame[i * 4 + 3] = 255;
        }

        let kf = enc.encode_bgra(w, h, &frame, true).expect("keyframe");
        assert!(kf.is_keyframe);
        let (dw, dh, decoded) = dec.decode_bgra(&kf.bytes).expect("decode kf");
        assert_eq!((dw, dh), (w, h));
        assert_eq!(decoded, frame.as_slice());

        // Identical frame -> 0-FPS static idle skip!
        assert!(enc.encode_bgra(w, h, &frame, false).is_none());

        // Modify a single pixel in top-right tile -> only 1 tile transmitted!
        frame[40 * 4] = 99;
        frame[40 * 4 + 1] = 88;
        frame[40 * 4 + 2] = 77;
        let delta = enc.encode_bgra(w, h, &frame, false).expect("delta");
        assert!(!delta.is_keyframe);
        assert_eq!(delta.changed_tiles, 1);
        let (_, _, decoded2) = dec.decode_bgra(&delta.bytes).expect("decode delta");
        assert_eq!(decoded2, frame.as_slice());
    }

    #[test]
    fn realtime_dct_codec_compresses_high_entropy_720p_desktop_under_budget_with_high_psnr() {
        let mut enc = RealtimeDctCodec::new();
        let mut dec = RealtimeDctCodec::new();

        let (w, h) = (1280u32, 720u32);
        let mut bgra = vec![255u8; (w * h * 4) as usize];
        // Realistic pseudo-desktop: smooth wallpaper gradient + window cards + crisp UI bars & fine lines
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                let mut b = ((x * 200) / w) as u8;
                let mut g = ((y * 180) / h + 30) as u8;
                let mut r = (((x + y) * 120) / (w + h) + 20) as u8;
                // Simulated app window card with crisp borders and text-like stripes
                if (120..1120).contains(&x) && (90..610).contains(&y) {
                    b = 38;
                    g = 28;
                    r = 22;
                    if y % 28 < 2 && (160..900).contains(&x) && (150..560).contains(&y) {
                        b = 230;
                        g = 220;
                        r = 210;
                    }
                    if x % 14 == 0 && (160..900).contains(&x) && (150..560).contains(&y) && y % 28 < 10 {
                        b = b.saturating_add(60);
                        g = g.saturating_add(70);
                        r = r.saturating_add(80);
                    }
                }
                bgra[idx] = b;
                bgra[idx + 1] = g;
                bgra[idx + 2] = r;
                bgra[idx + 3] = 255;
            }
        }

        let kf = enc.encode_bgra(w, h, &bgra, true, 75).expect("dct keyframe");
        assert!(kf.is_keyframe);
        assert!(
            kf.bytes.len() < 120 * 1024,
            "expected realistic 720p desktop keyframe < 120 KiB, got {} bytes",
            kf.bytes.len()
        );

        let (dw, dh, decoded) = dec.decode_bgra(&kf.bytes).expect("decode dct kf");
        assert_eq!((dw, dh), (w, h));

        let mut mse = 0.0f64;
        for i in 0..(w * h) as usize {
            for c in 0..3 {
                let diff = bgra[i * 4 + c] as f64 - decoded[i * 4 + c] as f64;
                mse += diff * diff;
            }
        }
        mse /= (w as f64) * (h as f64) * 3.0;
        let psnr = 10.0 * (255.0f64 * 255.0 / mse.max(1e-6)).log10();
        assert!(psnr > 26.0, "expected PSNR > 26 dB, got {psnr:.2} dB");

        // Static frame -> 0 bytes (true 0-FPS idle silence)
        assert!(enc.encode_bgra(w, h, &bgra, false, 75).is_none());

        // Single 16x16 macroblock change -> tiny delta packet (< 512 bytes)
        for y in 0..16 {
            for x in 0..16 {
                let idx = ((y * w + x) * 4) as usize;
                bgra[idx] = 255;
                bgra[idx + 1] = 190;
                bgra[idx + 2] = 40;
            }
        }
        let delta = enc.encode_bgra(w, h, &bgra, false, 75).expect("delta");
        assert!(!delta.is_keyframe);
        assert_eq!(delta.changed_tiles, 1);
        assert!(delta.bytes.len() < 512, "expected 1-block delta < 512B, got {}", delta.bytes.len());
        let (_, _, decoded2) = dec.decode_bgra(&delta.bytes).expect("decode delta");
        assert!(decoded2[0] > 220 && decoded2[1] > 160);
    }

    #[test]
    fn realtime_dct_codec_handles_1440p_high_entropy_desktop_cleanly() {
        let mut enc = RealtimeDctCodec::new();
        let mut dec = RealtimeDctCodec::new();

        let (w, h) = (2560u32, 1440u32);
        let mut bgra = vec![255u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                let mut b = ((x * 190) / w) as u8;
                let mut g = ((y * 170) / h + 25) as u8;
                let mut r = (((x + y) * 110) / (w + h) + 20) as u8;
                if (220..2280).contains(&x) && (160..1240).contains(&y) {
                    b = 34;
                    g = 28;
                    r = 24;
                    if y % 32 < 2 && (280..1800).contains(&x) && (260..1120).contains(&y) {
                        b = 225;
                        g = 220;
                        r = 215;
                    }
                }
                bgra[idx] = b;
                bgra[idx + 1] = g;
                bgra[idx + 2] = r;
                bgra[idx + 3] = 255;
            }
        }

        let kf = enc.encode_bgra(w, h, &bgra, true, 76).expect("1440p keyframe");
        assert!(kf.is_keyframe);
        assert!(
            kf.bytes.len() < 260 * 1024,
            "expected realistic 1440p desktop keyframe < 260 KiB, got {} bytes",
            kf.bytes.len()
        );
        let (dw, dh, decoded) = dec.decode_bgra(&kf.bytes).expect("decode 1440p kf");
        assert_eq!((dw, dh), (w, h));
        let mut mse = 0.0f64;
        for i in (0..(w * h) as usize).step_by(4) {
            for c in 0..3 {
                let diff = bgra[i * 4 + c] as f64 - decoded[i * 4 + c] as f64;
                mse += diff * diff;
            }
        }
        mse /= ((w * h) as f64 / 4.0) * 3.0;
        let psnr = 10.0 * (255.0f64 * 255.0 / mse.max(1e-6)).log10();
        assert!(psnr > 26.0, "expected 1440p PSNR > 26 dB, got {psnr:.2} dB");
        assert!(enc.encode_bgra(w, h, &bgra, false, 76).is_none());
    }
}
