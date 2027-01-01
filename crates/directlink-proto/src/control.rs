use serde::{Deserialize, Serialize};

use crate::capabilities::Capabilities;
use crate::error::ProtoError;

/// Maximum serialized size of a single P3 length-prefixed control frame (16 MiB).
pub const MAX_CONTROL_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Fixed wire size of `P4ChunkHeader` (16 + 4 + 4 + 4 + 32 = 60 bytes).
pub const P4_CHUNK_HEADER_LEN: usize = 60;

/// Maximum raw file chunk size accepted in `P4ChunkHeader` (256 KiB).
pub const MAX_P4_CHUNK_BYTES: u32 = 256 * 1024;

/// Description of one monitor in the Host Display Topology Graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorDescriptor {
    pub monitor_id: u8,
    pub name: String,
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    /// Windows DPI value (96 = 100%, 120 = 125%, 144 = 150%, 192 = 200%, up to 384).
    pub dpi: u32,
    pub refresh_hz_millihz: u32,
    pub hdr_capable: bool,
    pub primary: bool,
    pub virtual_display: bool,
}

/// Active keyboard pipeline selection for Avro / Host IME compatibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImePipelineMode {
    /// Pipeline 1: USB HID Usage IDs -> Host KMDF VHF (or SendInput fallback).
    HostHardwareScancode,
    /// Pipeline 2: Pre-composed Unicode strings -> `SendInput(KEYEVENTF_UNICODE)`.
    ClientComposedUnicode,
}

/// Clipboard MIME/format advertisement sent over P3 before payload transfer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardFormat {
    TextUtf8,
    Html,
    PngImage,
    VirtualFiles { file_count: u32, total_bytes: u64 },
}

/// Metadata for a single file inside a `FileTransferManifest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileManifestEntry {
    pub relative_path: String,
    pub size_bytes: u64,
    pub blake3_root: [u8; 32],
    pub chunk_count: u32,
}

/// P3 reliable bidirectional control-plane messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlMessage {
    Hello {
        protocol_version: u16,
        peer_id: [u8; 16],
        client_name: String,
        guest_token: Option<Vec<u8>>,
        supports_hdr: bool,
        supports_yuv444: bool,
        supported_codecs: Vec<String>,
    },
    HelloAck {
        accepted: bool,
        reason: String,
        granted_capabilities: Capabilities,
        /// Display name of the host PC.
        host_name: String,
    },
    /// Step 1 of pairing: the client's SPAKE2 message. Nothing derived from the PIN is exposed.
    PairStart {
        pake: Vec<u8>,
        client_name: String,
        request_unattended: bool,
    },
    /// Step 4 of pairing: outcome, plus the host's proof that it also knows the PIN.
    PairAck {
        accepted: bool,
        reason: String,
        host_name: String,
        host_mac: Option<[u8; 6]>,
        confirm: [u8; 32],
    },
    CapabilitiesUpdate {
        granted: Capabilities,
    },
    DisplayTopology {
        monitors: Vec<MonitorDescriptor>,
    },
    CursorShapeBlob {
        shape_hash_short: [u8; 8],
        width: u32,
        height: u32,
        hotspot_x: u32,
        hotspot_y: u32,
        bgra_pixels: Vec<u8>,
    },
    ImeModeSelect {
        mode: ImePipelineMode,
    },
    ClipboardOffer {
        offer_id: u64,
        format: ClipboardFormat,
        byte_len: u64,
        requires_approval: bool,
    },
    FileTransferManifest {
        transfer_id: [u8; 16],
        entries: Vec<FileManifestEntry>,
        total_bytes: u64,
        chunk_size_bytes: u32,
    },
    SecureDesktopState {
        active: bool,
    },
    /// Live client request to switch Host monitor, resolution target, bitrate ceiling, or trigger a keyframe.
    StreamSettings {
        monitor_id: u8,
        max_width: u16,
        max_height: u16,
        quality: u8,
        max_bitrate_mbps: u16,
        request_keyframe: bool,
    },
    Ping {
        nonce: u64,
        send_ts_us: u64,
    },
    Pong {
        nonce: u64,
        echo_send_ts_us: u64,
        host_ts_us: u64,
    },
    /// Step 2 of pairing: the host's SPAKE2 message.
    PairChallenge {
        pake: Vec<u8>,
    },
    /// Step 3 of pairing: the client's proof that it derived the same key.
    PairConfirm {
        confirm: [u8; 32],
    },
    /// The host is asking the person at the host PC whether to let this client in.
    ApprovalPending,
    /// Plain-text clipboard contents, sent when the sender's clipboard changes.
    ClipboardText {
        text: String,
    },
    /// Host's verdict on a received file, sent after the hash check.
    FileTransferResult {
        transfer_id: [u8; 16],
        ok: bool,
        message: String,
    },
    /// Viewer asks for files. The host lets the user choose them on its own screen.
    RequestFiles,
}

/// Control protocol version carried in `ControlMessage::Hello`.
pub const PROTOCOL_VERSION: u16 = 3;

/// Largest control frame accepted before a peer has been authorized.
pub const MAX_HANDSHAKE_FRAME_BYTES: usize = 8 * 1024;

/// Largest clipboard text that is synced.
pub const MAX_CLIPBOARD_TEXT_BYTES: usize = 1024 * 1024;

/// Normalize a human-typed pairing PIN (strips hyphens, spaces, and non-ASCII digits).
pub fn normalize_pairing_pin(pin: &str) -> String {
    pin.chars().filter(|c| c.is_ascii_digit()).collect()
}


/// Encode a `ControlMessage` with a 4-byte LE length prefix.
pub fn encode_control_frame(msg: &ControlMessage) -> Result<Vec<u8>, ProtoError> {
    let payload =
        postcard::to_allocvec(msg).map_err(|e| ProtoError::Serialization(e.to_string()))?;
    if payload.len() > MAX_CONTROL_FRAME_BYTES {
        return Err(ProtoError::PayloadTooLarge {
            len: payload.len(),
            max: MAX_CONTROL_FRAME_BYTES,
        });
    }
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Decode a length-prefixed `ControlMessage`, returning `(message, bytes_consumed)`.
pub fn decode_control_frame(buf: &[u8]) -> Result<(ControlMessage, usize), ProtoError> {
    if buf.len() < 4 {
        return Err(ProtoError::BufferTooShort {
            needed: 4,
            available: buf.len(),
        });
    }
    let len = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if len > MAX_CONTROL_FRAME_BYTES {
        return Err(ProtoError::PayloadTooLarge {
            len,
            max: MAX_CONTROL_FRAME_BYTES,
        });
    }
    let needed = 4 + len;
    if buf.len() < needed {
        return Err(ProtoError::BufferTooShort {
            needed,
            available: buf.len(),
        });
    }
    let msg = postcard::from_bytes::<ControlMessage>(&buf[4..needed])
        .map_err(|e| ProtoError::Serialization(e.to_string()))?;
    Ok((msg, needed))
}

/// Fixed 60-byte header preceding every P4 scavenger file chunk payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct P4ChunkHeader {
    pub transfer_id: [u8; 16],
    pub file_index: u32,
    pub chunk_index: u32,
    pub chunk_len: u32,
    pub blake3_chunk_hash: [u8; 32],
}

impl P4ChunkHeader {
    pub fn encode(&self) -> Result<[u8; P4_CHUNK_HEADER_LEN], ProtoError> {
        if self.chunk_len > MAX_P4_CHUNK_BYTES {
            return Err(ProtoError::PayloadTooLarge {
                len: self.chunk_len as usize,
                max: MAX_P4_CHUNK_BYTES as usize,
            });
        }
        let mut out = [0u8; P4_CHUNK_HEADER_LEN];
        out[0..16].copy_from_slice(&self.transfer_id);
        out[16..20].copy_from_slice(&self.file_index.to_le_bytes());
        out[20..24].copy_from_slice(&self.chunk_index.to_le_bytes());
        out[24..28].copy_from_slice(&self.chunk_len.to_le_bytes());
        out[28..60].copy_from_slice(&self.blake3_chunk_hash);
        Ok(out)
    }

    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        if buf.len() < P4_CHUNK_HEADER_LEN {
            return Err(ProtoError::BufferTooShort {
                needed: P4_CHUNK_HEADER_LEN,
                available: buf.len(),
            });
        }
        let mut transfer_id = [0u8; 16];
        transfer_id.copy_from_slice(&buf[0..16]);
        let file_index = u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]);
        let chunk_index = u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]);
        let chunk_len = u32::from_le_bytes([buf[24], buf[25], buf[26], buf[27]]);
        if chunk_len > MAX_P4_CHUNK_BYTES {
            return Err(ProtoError::PayloadTooLarge {
                len: chunk_len as usize,
                max: MAX_P4_CHUNK_BYTES as usize,
            });
        }
        let mut blake3_chunk_hash = [0u8; 32];
        blake3_chunk_hash.copy_from_slice(&buf[28..60]);
        Ok(Self {
            transfer_id,
            file_index,
            chunk_index,
            chunk_len,
            blake3_chunk_hash,
        })
    }
}
