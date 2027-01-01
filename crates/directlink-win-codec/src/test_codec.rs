use bytes::Bytes;
use directlink_core::{CodecProfile, CoreError, DirtyRect, EncodedFrame, VideoDecoder, VideoEncoder};

/// Deterministic reference video encoder/decoder implementing the exact `VideoEncoder` /
/// `VideoDecoder` traits (LTR slots, keyframes, intra-refresh, bitrate targets) for automated
/// headless end-to-end tests alongside the Media Foundation hardware probe.
pub struct ReferenceCodec {
    profile: CodecProfile,
    target_bitrate_bps: u64,
    next_frame_id: u32,
    ltr_slot: u8,
    last_decoded_frame_id: Option<u32>,
}

impl ReferenceCodec {
    pub fn new(profile: CodecProfile) -> Self {
        Self {
            profile,
            target_bitrate_bps: 25_000_000,
            next_frame_id: 1,
            ltr_slot: 0,
            last_decoded_frame_id: None,
        }
    }

    pub fn target_bitrate_bps(&self) -> u64 {
        self.target_bitrate_bps
    }

    pub fn last_decoded_frame_id(&self) -> Option<u32> {
        self.last_decoded_frame_id
    }
}

impl VideoEncoder for ReferenceCodec {
    fn profile(&self) -> CodecProfile {
        self.profile
    }

    fn set_target_bitrate_bps(&mut self, bitrate_bps: u64) -> Result<(), CoreError> {
        self.target_bitrate_bps = bitrate_bps;
        Ok(())
    }

    fn encode_surface(
        &mut self,
        surface_slot: usize,
        timestamp_us: u64,
        dirty_rects: &[DirtyRect],
        force_keyframe: bool,
        invalidate_to_ltr: Option<u8>,
    ) -> Result<EncodedFrame, CoreError> {
        let frame_id = self.next_frame_id;
        self.next_frame_id = self.next_frame_id.wrapping_add(1);
        let is_keyframe = force_keyframe || frame_id == 1;
        let is_intra_refresh = invalidate_to_ltr.is_some();
        if let Some(ltr) = invalidate_to_ltr {
            self.ltr_slot = ltr & 0x0F;
        } else if is_keyframe || frame_id % 15 == 0 {
            self.ltr_slot = (self.ltr_slot + 1) & 0x0F;
        }

        // Encode compact deterministic header payload matching dirty rect count & surface slot.
        let mut buf = Vec::with_capacity(32 + dirty_rects.len() * 16);
        buf.extend_from_slice(b"DLREF");
        buf.extend_from_slice(&frame_id.to_le_bytes());
        buf.extend_from_slice(&(surface_slot as u32).to_le_bytes());
        buf.extend_from_slice(&(dirty_rects.len() as u32).to_le_bytes());
        for r in dirty_rects {
            buf.extend_from_slice(&r.left.to_le_bytes());
            buf.extend_from_slice(&r.top.to_le_bytes());
            buf.extend_from_slice(&r.right.to_le_bytes());
            buf.extend_from_slice(&r.bottom.to_le_bytes());
        }

        Ok(EncodedFrame {
            track_id: 0,
            frame_id,
            timestamp_us,
            is_keyframe,
            is_intra_refresh,
            ltr_slot: self.ltr_slot,
            data: Bytes::from(buf),
        })
    }
}

impl VideoDecoder for ReferenceCodec {
    fn profile(&self) -> CodecProfile {
        self.profile
    }

    fn decode_frame(&mut self, frame: &EncodedFrame) -> Result<usize, CoreError> {
        if frame.data.len() < 17 || &frame.data[0..5] != b"DLREF" {
            return Err(CoreError::Backend("corrupt reference video frame".into()));
        }
        self.last_decoded_frame_id = Some(frame.frame_id);
        let slot = u32::from_le_bytes([frame.data[9], frame.data[10], frame.data[11], frame.data[12]]);
        Ok(slot as usize)
    }
}
