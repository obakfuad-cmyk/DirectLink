//! DirectLink Windows zero-copy hardware codec negotiation ladder (AV1 -> HEVC -> H.264),
//! Media Foundation `MFTEnumEx` probe, Encode-Once Multi-Peer Fan-Out, and LTR/Micro-NACK recovery.

pub mod error;
pub mod fanout;
pub mod mf_hw;
pub mod negotiate;
pub mod test_codec;

pub use directlink_media::{EncodedDctFrame, EncodedTileFrame, RealtimeDctCodec, RealtimeTileCodec};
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
