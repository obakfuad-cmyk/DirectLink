use bytes::{BufMut, Bytes, BytesMut};
use smallvec::SmallVec;

use crate::error::ProtoError;

/// Maximum UTF-8 byte length of a single pre-composed Unicode text injection event.
pub const MAX_UNICODE_TEXT_BYTES: usize = 512;

/// Maximum number of input events carried in a single P0 datagram (including piggybacks).
pub const MAX_INPUT_EVENTS_PER_DATAGRAM: usize = 16;

/// Maximum Opus payload size in a single P1 audio datagram.
pub const MAX_AUDIO_PAYLOAD_BYTES: usize = 4096;

/// Maximum Reed-Solomon shards (data + parity) per video frame under GF(2^8).
pub const MAX_VIDEO_SHARDS_PER_FRAME: u16 = 255;

/// Fixed wire size of `P2VideoShardHeader` (including the 1-byte `LaneTag`).
pub const P2_VIDEO_SHARD_HEADER_LEN: usize = 23;

/// Maximum number of NACK entries in a single `P2FeedbackDatagram`.
pub const MAX_NACK_SHARDS: usize = 32;

/// 1-byte lane discriminator prefixing every unreliable QUIC datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum LaneTag {
    P0InputEvent = 0x00,
    P0CursorUpdate = 0x01,
    P1AudioHostOut = 0x10,
    P1AudioClientMic = 0x11,
    P2VideoShard = 0x20,
    P2Feedback = 0x2F,
}

impl LaneTag {
    pub fn from_byte(b: u8) -> Result<Self, ProtoError> {
        match b {
            0x00 => Ok(Self::P0InputEvent),
            0x01 => Ok(Self::P0CursorUpdate),
            0x10 => Ok(Self::P1AudioHostOut),
            0x11 => Ok(Self::P1AudioClientMic),
            0x20 => Ok(Self::P2VideoShard),
            0x2F => Ok(Self::P2Feedback),
            other => Err(ProtoError::UnknownLaneTag(other)),
        }
    }
}

/// Bit flags carried in `P2VideoShardHeader::flags`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct VideoShardFlags(pub u8);

impl VideoShardFlags {
    pub const KEYFRAME: u8 = 1 << 0;
    pub const INTRA_REFRESH: u8 = 1 << 1;
    pub const HDR: u8 = 1 << 2;
    pub const YUV444: u8 = 1 << 3;
    pub const LAST_SHARD: u8 = 1 << 4;

    #[inline]
    pub const fn contains(self, flag: u8) -> bool {
        (self.0 & flag) != 0
    }
}

/// Individual input event carried inside a `P0InputDatagram`.
#[derive(Debug, Clone, PartialEq)]
pub enum InputEvent {
    /// Pipeline 1: Raw USB HID Usage Page 0x07 keyboard scancode.
    HidKey {
        usage_id: u8,
        pressed: bool,
        modifiers: u8,
    },
    /// Pipeline 2: Pre-composed UTF-8/Unicode text for `SendInput(KEYEVENTF_UNICODE)`.
    UnicodeText(String),
    /// Normalized per-monitor absolute pointer position (`0.0..=1.0`).
    MouseMoveAbs {
        monitor_id: u8,
        norm_x: f32,
        norm_y: f32,
    },
    /// Unaccelerated relative raw mouse delta (FPS / 3D viewport lock mode).
    MouseMoveRel { dx: i32, dy: i32 },
    /// Mouse button press/release (0=Left, 1=Right, 2=Middle, 3=X1, 4=X2).
    MouseButton { button: u8, pressed: bool },
    /// High-resolution wheel scroll deltas (120 = one notch).
    MouseWheel { dx: i16, dy: i16 },
    /// Virtual gamepad state update for slot `0..=7`.
    GamepadState {
        slot: u8,
        buttons: u16,
        left_trigger: u8,
        right_trigger: u8,
        thumb_lx: i16,
        thumb_ly: i16,
        thumb_rx: i16,
        thumb_ry: i16,
    },
    /// Host -> Client haptic rumble return path for gamepad slot `0..=7`.
    GamepadRumble {
        slot: u8,
        large_motor: u8,
        small_motor: u8,
    },
    /// Pen / tablet stylus input mapped to Windows Synthetic Pointer API.
    Stylus {
        monitor_id: u8,
        norm_x: f32,
        norm_y: f32,
        pressure: u16,
        tilt_x: i8,
        tilt_y: i8,
        twist: u16,
        flags: u8,
    },
    /// Host -> Client notification to switch between absolute desktop and relative FPS lock.
    CursorModeSwitch { locked_relative: bool },
}

impl InputEvent {
    fn tag(&self) -> u8 {
        match self {
            Self::HidKey { .. } => 1,
            Self::UnicodeText(_) => 2,
            Self::MouseMoveAbs { .. } => 3,
            Self::MouseMoveRel { .. } => 4,
            Self::MouseButton { .. } => 5,
            Self::MouseWheel { .. } => 6,
            Self::GamepadState { .. } => 7,
            Self::GamepadRumble { .. } => 8,
            Self::Stylus { .. } => 9,
            Self::CursorModeSwitch { .. } => 10,
        }
    }

    fn encode(&self, out: &mut BytesMut) -> Result<(), ProtoError> {
        out.put_u8(self.tag());
        match self {
            Self::HidKey {
                usage_id,
                pressed,
                modifiers,
            } => {
                out.put_u8(*usage_id);
                out.put_u8(u8::from(*pressed));
                out.put_u8(*modifiers);
            }
            Self::UnicodeText(text) => {
                if text.len() > MAX_UNICODE_TEXT_BYTES {
                    return Err(ProtoError::PayloadTooLarge {
                        len: text.len(),
                        max: MAX_UNICODE_TEXT_BYTES,
                    });
                }
                out.put_u16_le(text.len() as u16);
                out.put_slice(text.as_bytes());
            }
            Self::MouseMoveAbs {
                monitor_id,
                norm_x,
                norm_y,
            } => {
                if !norm_x.is_finite() || !norm_y.is_finite() {
                    return Err(ProtoError::InvalidFloat);
                }
                out.put_u8(*monitor_id);
                out.put_f32_le(*norm_x);
                out.put_f32_le(*norm_y);
            }
            Self::MouseMoveRel { dx, dy } => {
                out.put_i32_le(*dx);
                out.put_i32_le(*dy);
            }
            Self::MouseButton { button, pressed } => {
                out.put_u8(*button);
                out.put_u8(u8::from(*pressed));
            }
            Self::MouseWheel { dx, dy } => {
                out.put_i16_le(*dx);
                out.put_i16_le(*dy);
            }
            Self::GamepadState {
                slot,
                buttons,
                left_trigger,
                right_trigger,
                thumb_lx,
                thumb_ly,
                thumb_rx,
                thumb_ry,
            } => {
                out.put_u8(*slot);
                out.put_u16_le(*buttons);
                out.put_u8(*left_trigger);
                out.put_u8(*right_trigger);
                out.put_i16_le(*thumb_lx);
                out.put_i16_le(*thumb_ly);
                out.put_i16_le(*thumb_rx);
                out.put_i16_le(*thumb_ry);
            }
            Self::GamepadRumble {
                slot,
                large_motor,
                small_motor,
            } => {
                out.put_u8(*slot);
                out.put_u8(*large_motor);
                out.put_u8(*small_motor);
            }
            Self::Stylus {
                monitor_id,
                norm_x,
                norm_y,
                pressure,
                tilt_x,
                tilt_y,
                twist,
                flags,
            } => {
                if !norm_x.is_finite() || !norm_y.is_finite() {
                    return Err(ProtoError::InvalidFloat);
                }
                out.put_u8(*monitor_id);
                out.put_f32_le(*norm_x);
                out.put_f32_le(*norm_y);
                out.put_u16_le(*pressure);
                out.put_i8(*tilt_x);
                out.put_i8(*tilt_y);
                out.put_u16_le(*twist);
                out.put_u8(*flags);
            }
            Self::CursorModeSwitch { locked_relative } => {
                out.put_u8(u8::from(*locked_relative));
            }
        }
        Ok(())
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self, ProtoError> {
        let tag = r.read_u8()?;
        match tag {
            1 => Ok(Self::HidKey {
                usage_id: r.read_u8()?,
                pressed: r.read_bool()?,
                modifiers: r.read_u8()?,
            }),
            2 => {
                let len = usize::from(r.read_u16_le()?);
                if len > MAX_UNICODE_TEXT_BYTES {
                    return Err(ProtoError::PayloadTooLarge {
                        len,
                        max: MAX_UNICODE_TEXT_BYTES,
                    });
                }
                let slice = r.read_bytes(len)?;
                let text = std::str::from_utf8(slice)
                    .map_err(|_| ProtoError::InvalidUtf8)?
                    .to_owned();
                Ok(Self::UnicodeText(text))
            }
            3 => Ok(Self::MouseMoveAbs {
                monitor_id: r.read_u8()?,
                norm_x: r.read_finite_f32_le()?,
                norm_y: r.read_finite_f32_le()?,
            }),
            4 => Ok(Self::MouseMoveRel {
                dx: r.read_i32_le()?,
                dy: r.read_i32_le()?,
            }),
            5 => Ok(Self::MouseButton {
                button: r.read_u8()?,
                pressed: r.read_bool()?,
            }),
            6 => Ok(Self::MouseWheel {
                dx: r.read_i16_le()?,
                dy: r.read_i16_le()?,
            }),
            7 => Ok(Self::GamepadState {
                slot: r.read_u8()?,
                buttons: r.read_u16_le()?,
                left_trigger: r.read_u8()?,
                right_trigger: r.read_u8()?,
                thumb_lx: r.read_i16_le()?,
                thumb_ly: r.read_i16_le()?,
                thumb_rx: r.read_i16_le()?,
                thumb_ry: r.read_i16_le()?,
            }),
            8 => Ok(Self::GamepadRumble {
                slot: r.read_u8()?,
                large_motor: r.read_u8()?,
                small_motor: r.read_u8()?,
            }),
            9 => Ok(Self::Stylus {
                monitor_id: r.read_u8()?,
                norm_x: r.read_finite_f32_le()?,
                norm_y: r.read_finite_f32_le()?,
                pressure: r.read_u16_le()?,
                tilt_x: r.read_i8()?,
                tilt_y: r.read_i8()?,
                twist: r.read_u16_le()?,
                flags: r.read_u8()?,
            }),
            10 => Ok(Self::CursorModeSwitch {
                locked_relative: r.read_bool()?,
            }),
            other => Err(ProtoError::UnknownInputEventTag(other)),
        }
    }
}

/// P0 input datagram carrying current event(s) plus optional piggybacked prior state deltas.
#[derive(Debug, Clone, PartialEq)]
pub struct P0InputDatagram {
    pub seq: u32,
    pub send_ts_us: u64,
    pub prev_delta_count: u8,
    pub events: SmallVec<[InputEvent; 4]>,
}

/// P0 hardware cursor position and cached shape update (fixed 28 bytes on wire).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct P0CursorDatagram {
    pub seq: u32,
    pub send_ts_us: u64,
    pub monitor_id: u8,
    pub visible: bool,
    pub locked_relative: bool,
    pub norm_x: f32,
    pub norm_y: f32,
    pub shape_hash_short: [u8; 8],
}

/// P1 real-time Opus audio datagram (Host->Client desktop or Client->Host mic return).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct P1AudioDatagram {
    pub is_client_mic: bool,
    pub seq: u32,
    pub send_ts_us: u64,
    pub pts_us: u64,
    pub opus_payload: Bytes,
}

/// Fixed 23-byte wire header for `P2VideoShard`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct P2VideoShardHeader {
    pub track_id: u8,
    pub frame_id: u32,
    pub ltr_slot: u8,
    pub flags: VideoShardFlags,
    pub shard_idx: u16,
    pub data_shards_k: u16,
    pub total_shards_n: u16,
    pub send_ts_us: u64,
}

impl P2VideoShardHeader {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.data_shards_k == 0 {
            return Err(ProtoError::InvalidVideoShardHeader(
                "data_shards_k must be >= 1",
            ));
        }
        if self.total_shards_n < self.data_shards_k {
            return Err(ProtoError::InvalidVideoShardHeader(
                "total_shards_n must be >= data_shards_k",
            ));
        }
        if self.total_shards_n > MAX_VIDEO_SHARDS_PER_FRAME {
            return Err(ProtoError::InvalidVideoShardHeader(
                "total_shards_n exceeds GF(2^8) limit (255)",
            ));
        }
        if self.shard_idx >= self.total_shards_n {
            return Err(ProtoError::InvalidVideoShardHeader(
                "shard_idx must be < total_shards_n",
            ));
        }
        Ok(())
    }
}

/// P2 video shard datagram containing Reed-Solomon data or parity payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct P2VideoShard {
    pub header: P2VideoShardHeader,
    pub payload: Bytes,
}

/// P2 congestion/LTR/micro-NACK feedback datagram (Client -> Host).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct P2FeedbackDatagram {
    pub send_ts_us: u64,
    pub echo_host_ts_us: u64,
    pub owd_gradient_us: i32,
    pub acked_ltr_mask: u16,
    pub lost_frame_id: Option<u32>,
    pub nack_shards: SmallVec<[(u32, u16); 16]>,
}

/// Unified decoded datagram across lanes P0, P1, and P2.
#[derive(Debug, Clone, PartialEq)]
pub enum Datagram {
    P0Input(P0InputDatagram),
    P0Cursor(P0CursorDatagram),
    P1Audio(P1AudioDatagram),
    P2Video(P2VideoShard),
    P2Feedback(P2FeedbackDatagram),
}

impl Datagram {
    pub fn lane_tag(&self) -> LaneTag {
        match self {
            Self::P0Input(_) => LaneTag::P0InputEvent,
            Self::P0Cursor(_) => LaneTag::P0CursorUpdate,
            Self::P1Audio(a) if a.is_client_mic => LaneTag::P1AudioClientMic,
            Self::P1Audio(_) => LaneTag::P1AudioHostOut,
            Self::P2Video(_) => LaneTag::P2VideoShard,
            Self::P2Feedback(_) => LaneTag::P2Feedback,
        }
    }

    pub fn encode(&self, out: &mut BytesMut) -> Result<(), ProtoError> {
        out.put_u8(self.lane_tag() as u8);
        match self {
            Self::P0Input(d) => {
                if d.events.len() > MAX_INPUT_EVENTS_PER_DATAGRAM {
                    return Err(ProtoError::TooManyItems {
                        count: d.events.len(),
                        max: MAX_INPUT_EVENTS_PER_DATAGRAM,
                    });
                }
                out.put_u32_le(d.seq);
                out.put_u64_le(d.send_ts_us);
                out.put_u8(d.prev_delta_count);
                out.put_u8(d.events.len() as u8);
                for event in &d.events {
                    event.encode(out)?;
                }
            }
            Self::P0Cursor(c) => {
                if !c.norm_x.is_finite() || !c.norm_y.is_finite() {
                    return Err(ProtoError::InvalidFloat);
                }
                out.put_u32_le(c.seq);
                out.put_u64_le(c.send_ts_us);
                out.put_u8(c.monitor_id);
                out.put_u8(u8::from(c.visible));
                out.put_u8(u8::from(c.locked_relative));
                out.put_f32_le(c.norm_x);
                out.put_f32_le(c.norm_y);
                out.put_slice(&c.shape_hash_short);
            }
            Self::P1Audio(a) => {
                if a.opus_payload.len() > MAX_AUDIO_PAYLOAD_BYTES {
                    return Err(ProtoError::PayloadTooLarge {
                        len: a.opus_payload.len(),
                        max: MAX_AUDIO_PAYLOAD_BYTES,
                    });
                }
                out.put_u32_le(a.seq);
                out.put_u64_le(a.send_ts_us);
                out.put_u64_le(a.pts_us);
                out.put_u16_le(a.opus_payload.len() as u16);
                out.put_slice(&a.opus_payload);
            }
            Self::P2Video(v) => {
                v.header.validate()?;
                out.put_u8(v.header.track_id);
                out.put_u32_le(v.header.frame_id);
                out.put_u8(v.header.ltr_slot);
                out.put_u8(v.header.flags.0);
                out.put_u16_le(v.header.shard_idx);
                out.put_u16_le(v.header.data_shards_k);
                out.put_u16_le(v.header.total_shards_n);
                out.put_u64_le(v.header.send_ts_us);
                out.put_u8(0); // reserved alignment byte (total header = 23 bytes)
                out.put_slice(&v.payload);
            }
            Self::P2Feedback(f) => {
                if f.nack_shards.len() > MAX_NACK_SHARDS {
                    return Err(ProtoError::TooManyItems {
                        count: f.nack_shards.len(),
                        max: MAX_NACK_SHARDS,
                    });
                }
                out.put_u64_le(f.send_ts_us);
                out.put_u64_le(f.echo_host_ts_us);
                out.put_i32_le(f.owd_gradient_us);
                out.put_u16_le(f.acked_ltr_mask);
                match f.lost_frame_id {
                    Some(id) => {
                        out.put_u8(1);
                        out.put_u32_le(id);
                    }
                    None => out.put_u8(0),
                }
                out.put_u8(f.nack_shards.len() as u8);
                for &(frame_id, shard_idx) in &f.nack_shards {
                    out.put_u32_le(frame_id);
                    out.put_u16_le(shard_idx);
                }
            }
        }
        Ok(())
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        let mut r = Reader::new(bytes);
        let tag = LaneTag::from_byte(r.read_u8()?)?;
        match tag {
            LaneTag::P0InputEvent => {
                let seq = r.read_u32_le()?;
                let send_ts_us = r.read_u64_le()?;
                let prev_delta_count = r.read_u8()?;
                let event_count = usize::from(r.read_u8()?);
                if event_count > MAX_INPUT_EVENTS_PER_DATAGRAM {
                    return Err(ProtoError::TooManyItems {
                        count: event_count,
                        max: MAX_INPUT_EVENTS_PER_DATAGRAM,
                    });
                }
                let mut events = SmallVec::with_capacity(event_count);
                for _ in 0..event_count {
                    events.push(InputEvent::decode(&mut r)?);
                }
                Ok(Self::P0Input(P0InputDatagram {
                    seq,
                    send_ts_us,
                    prev_delta_count,
                    events,
                }))
            }
            LaneTag::P0CursorUpdate => {
                let seq = r.read_u32_le()?;
                let send_ts_us = r.read_u64_le()?;
                let monitor_id = r.read_u8()?;
                let visible = r.read_bool()?;
                let locked_relative = r.read_bool()?;
                let norm_x = r.read_finite_f32_le()?;
                let norm_y = r.read_finite_f32_le()?;
                let shape_slice = r.read_bytes(8)?;
                let mut shape_hash_short = [0u8; 8];
                shape_hash_short.copy_from_slice(shape_slice);
                Ok(Self::P0Cursor(P0CursorDatagram {
                    seq,
                    send_ts_us,
                    monitor_id,
                    visible,
                    locked_relative,
                    norm_x,
                    norm_y,
                    shape_hash_short,
                }))
            }
            LaneTag::P1AudioHostOut | LaneTag::P1AudioClientMic => {
                let is_client_mic = matches!(tag, LaneTag::P1AudioClientMic);
                let seq = r.read_u32_le()?;
                let send_ts_us = r.read_u64_le()?;
                let pts_us = r.read_u64_le()?;
                let payload_len = usize::from(r.read_u16_le()?);
                if payload_len > MAX_AUDIO_PAYLOAD_BYTES {
                    return Err(ProtoError::PayloadTooLarge {
                        len: payload_len,
                        max: MAX_AUDIO_PAYLOAD_BYTES,
                    });
                }
                let opus_payload = Bytes::copy_from_slice(r.read_bytes(payload_len)?);
                Ok(Self::P1Audio(P1AudioDatagram {
                    is_client_mic,
                    seq,
                    send_ts_us,
                    pts_us,
                    opus_payload,
                }))
            }
            LaneTag::P2VideoShard => {
                let header = P2VideoShardHeader {
                    track_id: r.read_u8()?,
                    frame_id: r.read_u32_le()?,
                    ltr_slot: r.read_u8()?,
                    flags: VideoShardFlags(r.read_u8()?),
                    shard_idx: r.read_u16_le()?,
                    data_shards_k: r.read_u16_le()?,
                    total_shards_n: r.read_u16_le()?,
                    send_ts_us: r.read_u64_le()?,
                };
                let _reserved = r.read_u8()?;
                header.validate()?;
                let payload = Bytes::copy_from_slice(r.remaining_slice());
                Ok(Self::P2Video(P2VideoShard { header, payload }))
            }
            LaneTag::P2Feedback => {
                let send_ts_us = r.read_u64_le()?;
                let echo_host_ts_us = r.read_u64_le()?;
                let owd_gradient_us = r.read_i32_le()?;
                let acked_ltr_mask = r.read_u16_le()?;
                let has_lost = r.read_bool()?;
                let lost_frame_id = if has_lost {
                    Some(r.read_u32_le()?)
                } else {
                    None
                };
                let nack_count = usize::from(r.read_u8()?);
                if nack_count > MAX_NACK_SHARDS {
                    return Err(ProtoError::TooManyItems {
                        count: nack_count,
                        max: MAX_NACK_SHARDS,
                    });
                }
                let mut nack_shards = SmallVec::with_capacity(nack_count);
                for _ in 0..nack_count {
                    let frame_id = r.read_u32_le()?;
                    let shard_idx = r.read_u16_le()?;
                    nack_shards.push((frame_id, shard_idx));
                }
                Ok(Self::P2Feedback(P2FeedbackDatagram {
                    send_ts_us,
                    echo_host_ts_us,
                    owd_gradient_us,
                    acked_ltr_mask,
                    lost_frame_id,
                    nack_shards,
                }))
            }
        }
    }
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn remaining_slice(&self) -> &'a [u8] {
        &self.buf[self.pos..]
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], ProtoError> {
        let available = self.remaining();
        if available < len {
            return Err(ProtoError::BufferTooShort {
                needed: len,
                available,
            });
        }
        let slice = &self.buf[self.pos..self.pos + len];
        self.pos += len;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, ProtoError> {
        Ok(self.read_bytes(1)?[0])
    }

    fn read_i8(&mut self) -> Result<i8, ProtoError> {
        Ok(self.read_u8()? as i8)
    }

    fn read_bool(&mut self) -> Result<bool, ProtoError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(ProtoError::InvalidBool(other)),
        }
    }

    fn read_u16_le(&mut self) -> Result<u16, ProtoError> {
        let s = self.read_bytes(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }

    fn read_i16_le(&mut self) -> Result<i16, ProtoError> {
        let s = self.read_bytes(2)?;
        Ok(i16::from_le_bytes([s[0], s[1]]))
    }

    fn read_u32_le(&mut self) -> Result<u32, ProtoError> {
        let s = self.read_bytes(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    fn read_i32_le(&mut self) -> Result<i32, ProtoError> {
        let s = self.read_bytes(4)?;
        Ok(i32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    fn read_u64_le(&mut self) -> Result<u64, ProtoError> {
        let s = self.read_bytes(8)?;
        Ok(u64::from_le_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    }

    fn read_finite_f32_le(&mut self) -> Result<f32, ProtoError> {
        let s = self.read_bytes(4)?;
        let val = f32::from_le_bytes([s[0], s[1], s[2], s[3]]);
        if !val.is_finite() {
            return Err(ProtoError::InvalidFloat);
        }
        Ok(val)
    }
}
