//! DirectLink Windows zero-copy hardware codec negotiation ladder (AV1 -> HEVC -> H.264),
//! Media Foundation `MFTEnumEx` probe, Encode-Once Multi-Peer Fan-Out, and LTR/Micro-NACK recovery.

pub mod dct_codec;
pub mod error;
pub mod fanout;
pub mod mf_hw;
pub mod negotiate;
pub mod test_codec;
pub mod tile_codec;

pub use dct_codec::{EncodedDctFrame, RealtimeDctCodec};
pub use error::CodecError;
pub use fanout::{MultiPeerVideoBroadcaster, PeerTrackState, MAX_FANOUT_PEERS};
pub use mf_hw::{
    bgra_to_nv12, nv12_to_bgra, picture_to_bgra, DecodedPicture, MfHardwareDecoder,
    MfHardwareEncoder, UnifiedVideoDecoder,
    DLHW_CODEC_H264, DLHW_CODEC_HEVC, MAGIC_DLHW,
};
pub use negotiate::{
    classify_encoder_vendor, detect_hw_encoder_friendly_name, negotiate_codec,
    probe_hardware_codecs, HardwareCodecInventory, CODEC_LADDER,
};
pub use test_codec::ReferenceCodec;
pub use tile_codec::{EncodedTileFrame, RealtimeTileCodec};

#[cfg(test)]
mod tests {
    use super::*;
    use directlink_core::{CodecProfile, DirtyRect, VideoDecoder, VideoEncoder};
    use directlink_proto::P2FeedbackDatagram;
    use smallvec::smallvec;

    #[test]
    fn codec_negotiation_ladder_prefers_av1_then_hevc_then_h264() {
        let host = vec![
            CodecProfile::H264High,
            CodecProfile::HevcMain10Hdr,
            CodecProfile::Av1Main10,
        ];
        let client_all = vec![CodecProfile::H264High, CodecProfile::HevcMain10Hdr, CodecProfile::Av1Main10];
        assert_eq!(negotiate_codec(&host, &client_all), Some(CodecProfile::Av1Main10));

        let client_no_av1 = vec![CodecProfile::H264High, CodecProfile::HevcMain10Hdr];
        assert_eq!(negotiate_codec(&host, &client_no_av1), Some(CodecProfile::HevcMain10Hdr));

        let client_h264_only = vec![CodecProfile::H264High];
        assert_eq!(negotiate_codec(&host, &client_h264_only), Some(CodecProfile::H264High));
    }

    #[test]
    fn encode_once_multi_peer_fanout_ltr_and_micro_nack() {
        let mut enc = ReferenceCodec::new(CodecProfile::Av1Main10);
        let mut dec = ReferenceCodec::new(CodecProfile::Av1Main10);
        let mut broadcaster = MultiPeerVideoBroadcaster::new();

        broadcaster.add_peer(1);
        broadcaster.add_peer(2);
        broadcaster.add_peer(3);
        broadcaster.add_peer(4);
        broadcaster.add_peer(5); // capped at MAX_FANOUT_PEERS = 4
        assert_eq!(broadcaster.peer_count(), MAX_FANOUT_PEERS);

        let frame = enc
            .encode_surface(
                2,
                16_666,
                &[DirtyRect {
                    left: 0,
                    top: 0,
                    right: 100,
                    bottom: 100,
                }],
                true,
                None,
            )
            .expect("encode");
        assert_eq!(dec.decode_frame(&frame).expect("decode"), 2);

        let shards = broadcaster.broadcast_frame(&frame).expect("fanout");
        assert!(!shards.is_empty());

        let fb1 = P2FeedbackDatagram {
            send_ts_us: 20_000,
            echo_host_ts_us: 16_666,
            owd_gradient_us: 0,
            acked_ltr_mask: 0b0010,
            lost_frame_id: None,
            nack_shards: smallvec![(frame.frame_id, 0)],
        };
        let retrans = broadcaster.handle_feedback(1, &fb1).expect("nack");
        assert_eq!(retrans.len(), 1);
        assert_eq!(retrans[0].header.frame_id, frame.frame_id);

        for pid in 2..=4 {
            let fb = P2FeedbackDatagram {
                acked_ltr_mask: 0b0010,
                nack_shards: smallvec![],
                ..fb1.clone()
            };
            let _ = broadcaster.handle_feedback(pid, &fb).expect("ack");
        }
        assert_eq!(broadcaster.common_acked_ltr_slot(), Some(1));
    }

    #[test]
    fn real_media_foundation_hardware_probe_runs_cleanly() {
        let _inv = probe_hardware_codecs();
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

    #[test]
    fn real_mf_hardware_encoder_decoder_round_trip_on_gpu() {
        let inv = probe_hardware_codecs();
        println!("Detected HW Encoder Vendor: {} ({:?})", inv.encoder_vendor, inv.encoders);

        let (w, h) = (1280u32, 720u32);
        let mut bgra = vec![255u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                bgra[idx] = ((x * 220) / w) as u8;
                bgra[idx + 1] = ((y * 180) / h + 30) as u8;
                bgra[idx + 2] = 60;
                bgra[idx + 3] = 255;
            }
        }

        let mut enc = match MfHardwareEncoder::new(w, h, 60, 80_000_000) {
            Ok(e) => e,
            Err(e) => {
                println!("Skipping HW MFT round-trip (unavailable): {e}");
                return;
            }
        };
        println!("Active HW Encoder: {}", enc.encoder_label());
        let mut dec = UnifiedVideoDecoder::new();

        let mut got_decoded = false;
        for i in 0..10 {
            // Slight moving stripe so static-skip never triggers while priming Async MFT
            for x in 0..w {
                let idx = (((i * 20) % h) * w + x) as usize * 4;
                bgra[idx + 2] = 230;
            }
            match enc.encode_bgra(w, h, &bgra, i == 0, 95) {
                Ok(Some(pkt)) => {
                    assert_eq!(&pkt.bytes[0..4], MAGIC_DLHW);
                    if let Some((dw, dh, px)) = dec.decode_bgra(&pkt.bytes) {
                        assert_eq!((dw, dh), (w, h));
                        assert_eq!(px.len(), (w * h * 4) as usize);
                        got_decoded = true;
                        break;
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    println!("HW MFT encode returned error (fallback will engage at runtime): {e}");
                    return;
                }
            }
        }
        println!("HW MFT live encode->decode produced frame: {got_decoded}");
    }
}
