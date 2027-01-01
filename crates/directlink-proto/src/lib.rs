//! DirectLink wire protocol: P0–P4 datagram/stream codecs, capability bitmask, and `dl1://` tickets.

pub mod capabilities;
pub mod control;
pub mod crockford;
pub mod datagram;
pub mod error;
pub mod ticket;

pub use capabilities::Capabilities;
pub use control::{
    decode_control_frame, encode_control_frame, normalize_pairing_pin, ClipboardFormat,
    ControlMessage, FileManifestEntry, ImePipelineMode, MonitorDescriptor, P4ChunkHeader,
    MAX_CLIPBOARD_TEXT_BYTES, MAX_CONTROL_FRAME_BYTES, MAX_HANDSHAKE_FRAME_BYTES,
    MAX_P4_CHUNK_BYTES, P4_CHUNK_HEADER_LEN, PROTOCOL_VERSION,
};
pub use datagram::{
    Datagram, InputEvent, LaneTag, P0CursorDatagram, P0InputDatagram, P1AudioDatagram,
    P2FeedbackDatagram, P2VideoShard, P2VideoShardHeader, VideoShardFlags,
    MAX_AUDIO_PAYLOAD_BYTES, MAX_INPUT_EVENTS_PER_DATAGRAM, MAX_NACK_SHARDS,
    MAX_UNICODE_TEXT_BYTES, MAX_VIDEO_SHARDS_PER_FRAME, P2_VIDEO_SHARD_HEADER_LEN,
};
pub use error::ProtoError;
pub use ticket::{ConnectionTicket, TicketKind, TICKET_PREFIX, TICKET_VERSION};

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::{Bytes, BytesMut};
    use smallvec::smallvec;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    #[test]
    fn capability_enforcement() {
        let guest = Capabilities::GUEST_COOP_DEFAULT;
        assert!(guest.require(Capabilities::VIEW_SCREEN).is_ok());
        assert!(guest.require(Capabilities::AUDIO_LISTEN).is_ok());
        assert!(guest.require(Capabilities::GAMEPAD).is_ok());
        assert!(matches!(
            guest.require(Capabilities::KEYBOARD_SCANCODE),
            Err(ProtoError::MissingCapability { .. })
        ));
        assert!(Capabilities::TRUSTED_FULL
            .require(Capabilities::UNATTENDED_ADMIN | Capabilities::FULL_FS_ACCESS)
            .is_ok());
    }

    #[test]
    fn p2_video_shard_header_is_under_24_bytes() {
        let shard = Datagram::P2Video(P2VideoShard {
            header: P2VideoShardHeader {
                track_id: 2,
                frame_id: 999_999,
                ltr_slot: 3,
                flags: VideoShardFlags(VideoShardFlags::KEYFRAME | VideoShardFlags::HDR),
                shard_idx: 4,
                data_shards_k: 10,
                total_shards_n: 12,
                send_ts_us: 123_456_789,
            },
            payload: Bytes::from_static(&[0xAA, 0xBB, 0xCC]),
        });
        let mut buf = BytesMut::new();
        shard.encode(&mut buf).expect("encode p2 shard");
        assert_eq!(P2_VIDEO_SHARD_HEADER_LEN, 23);
        assert!(P2_VIDEO_SHARD_HEADER_LEN <= 24);
        assert_eq!(buf.len(), P2_VIDEO_SHARD_HEADER_LEN + 3);
        let decoded = Datagram::decode(&buf).expect("decode p2 shard");
        assert_eq!(decoded, shard);
    }

    #[test]
    fn all_datagram_lanes_round_trip() {
        let cases = vec![
            Datagram::P0Input(P0InputDatagram {
                seq: 42,
                send_ts_us: 1_000_000,
                prev_delta_count: 2,
                events: smallvec![
                    InputEvent::HidKey {
                        usage_id: 0x04,
                        pressed: true,
                        modifiers: 0x02,
                    },
                    InputEvent::UnicodeText("বাংলা".to_owned()),
                    InputEvent::MouseMoveRel { dx: -15, dy: 24 },
                    InputEvent::GamepadRumble {
                        slot: 1,
                        large_motor: 200,
                        small_motor: 55,
                    },
                ],
            }),
            Datagram::P0Cursor(P0CursorDatagram {
                seq: 7,
                send_ts_us: 500,
                monitor_id: 1,
                visible: true,
                locked_relative: false,
                norm_x: 0.25,
                norm_y: 0.75,
                shape_hash_short: [1, 2, 3, 4, 5, 6, 7, 8],
            }),
            Datagram::P1Audio(P1AudioDatagram {
                is_client_mic: false,
                seq: 100,
                send_ts_us: 2_000,
                pts_us: 1_900,
                opus_payload: Bytes::from_static(&[1, 2, 3, 4, 5]),
            }),
            Datagram::P1Audio(P1AudioDatagram {
                is_client_mic: true,
                seq: 101,
                send_ts_us: 2_500,
                pts_us: 2_400,
                opus_payload: Bytes::from_static(&[9, 8, 7]),
            }),
            Datagram::P2Feedback(P2FeedbackDatagram {
                send_ts_us: 90_000,
                echo_host_ts_us: 88_000,
                owd_gradient_us: -120,
                acked_ltr_mask: 0b0000_0101,
                lost_frame_id: Some(77),
                nack_shards: smallvec![(77, 2), (77, 5)],
            }),
        ];

        for case in cases {
            let mut buf = BytesMut::new();
            case.encode(&mut buf).expect("encode datagram");
            let decoded = Datagram::decode(&buf).expect("decode datagram");
            assert_eq!(decoded, case);
        }
    }

    #[test]
    fn reject_malformed_and_dos_packets() {
        assert!(matches!(
            Datagram::decode(&[]),
            Err(ProtoError::BufferTooShort { .. })
        ));
        assert!(matches!(
            Datagram::decode(&[0xEE]),
            Err(ProtoError::UnknownLaneTag(0xEE))
        ));

        let mut bad_ctrl = Vec::new();
        bad_ctrl.extend_from_slice(&((MAX_CONTROL_FRAME_BYTES as u32) + 1).to_le_bytes());
        assert!(matches!(
            decode_control_frame(&bad_ctrl),
            Err(ProtoError::PayloadTooLarge { .. })
        ));

        let bad_shard = P2VideoShard {
            header: P2VideoShardHeader {
                track_id: 0,
                frame_id: 1,
                ltr_slot: 0,
                flags: VideoShardFlags(0),
                shard_idx: 0,
                data_shards_k: 0,
                total_shards_n: 1,
                send_ts_us: 0,
            },
            payload: Bytes::new(),
        };
        let mut buf = BytesMut::new();
        assert!(matches!(
            Datagram::P2Video(bad_shard).encode(&mut buf),
            Err(ProtoError::InvalidVideoShardHeader(_))
        ));

        let bad_p4 = P4ChunkHeader {
            transfer_id: [0; 16],
            file_index: 0,
            chunk_index: 0,
            chunk_len: MAX_P4_CHUNK_BYTES + 1,
            blake3_chunk_hash: [0; 32],
        };
        assert!(matches!(
            bad_p4.encode(),
            Err(ProtoError::PayloadTooLarge { .. })
        ));
    }

    #[test]
    fn control_and_p4_round_trip() {
        let msg = ControlMessage::ImeModeSelect {
            mode: ImePipelineMode::HostHardwareScancode,
        };
        let encoded = encode_control_frame(&msg).expect("encode ctrl");
        let (decoded, consumed) = decode_control_frame(&encoded).expect("decode ctrl");
        assert_eq!(consumed, encoded.len());
        assert_eq!(decoded, msg);

        let p4 = P4ChunkHeader {
            transfer_id: [0x11; 16],
            file_index: 3,
            chunk_index: 42,
            chunk_len: 16_384,
            blake3_chunk_hash: [0x99; 32],
        };
        let hdr_bytes = p4.encode().expect("encode p4");
        assert_eq!(hdr_bytes.len(), P4_CHUNK_HEADER_LEN);
        assert_eq!(P4ChunkHeader::decode(&hdr_bytes).expect("decode p4"), p4);
    }

    #[test]
    fn pin_normalization_and_pair_message_round_trip() {
        assert_eq!(normalize_pairing_pin(" 482 917 "), "482917");
        assert_eq!(normalize_pairing_pin("482-917"), "482917");

        let pair_req = ControlMessage::PairStart {
            pake: vec![7; 33],
            client_name: "Laptop".into(),
            request_unattended: true,
        };
        let encoded = encode_control_frame(&pair_req).expect("encode pair req");
        let (decoded, _) = decode_control_frame(&encoded).expect("decode pair req");
        assert_eq!(decoded, pair_req);
    }

    #[test]
    fn ticket_round_trip_and_checksum_validation() {
        let ticket = ConnectionTicket {
            version: TICKET_VERSION,
            kind: TicketKind::Offer,
            peer_id: [0xAB; 16],
            public_key: [0xCD; 32],
            rendezvous_nonce: [0xEF; 16],
            endpoints: vec![SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)),
                44330,
            )],
            relay_hint: None,
            guest_token: Some(vec![1, 2, 3]),
            expires_at_unix: 1_900_000_000,
        };
        let uri = ticket.encode_uri().expect("encode uri");
        assert!(uri.starts_with(TICKET_PREFIX));
        let decoded = ConnectionTicket::decode_uri(&uri).expect("decode uri");
        assert_eq!(decoded, ticket);

        let lower = uri.to_lowercase();
        assert_eq!(
            ConnectionTicket::decode_uri(&lower).expect("decode lower"),
            ticket
        );

        let mut tampered = uri.into_bytes();
        let last = tampered.len() - 1;
        tampered[last] = if tampered[last] == b'0' { b'1' } else { b'0' };
        let tampered_str = String::from_utf8(tampered).expect("utf8");
        assert!(matches!(
            ConnectionTicket::decode_uri(&tampered_str),
            Err(ProtoError::TicketChecksumMismatch)
        ));
    }
}
