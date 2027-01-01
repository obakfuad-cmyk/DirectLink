use std::net::SocketAddr;

use serde::{Deserialize, Serialize};

use crate::crockford;
use crate::error::ProtoError;

pub const TICKET_PREFIX: &str = "dl1://";
pub const TICKET_VERSION: u8 = 1;
const CHECKSUM_LEN: usize = 4;

/// Whether a manual ticket initiates an exchange or responds with hole-punch candidates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TicketKind {
    Offer,
    Answer,
}

/// Compact serverless connection ticket encoded as `dl1://<crockford-base32>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionTicket {
    pub version: u8,
    pub kind: TicketKind,
    pub peer_id: [u8; 16],
    pub public_key: [u8; 32],
    pub rendezvous_nonce: [u8; 16],
    pub endpoints: Vec<SocketAddr>,
    pub relay_hint: Option<SocketAddr>,
    pub guest_token: Option<Vec<u8>>,
    pub expires_at_unix: u64,
}

impl ConnectionTicket {
    /// Encode to `dl1://<CrockfordBase32(postcard || blake3_4)>`.
    pub fn encode_uri(&self) -> Result<String, ProtoError> {
        if self.version != TICKET_VERSION {
            return Err(ProtoError::UnsupportedTicketVersion(self.version));
        }
        let mut raw =
            postcard::to_allocvec(self).map_err(|e| ProtoError::Serialization(e.to_string()))?;
        let digest = blake3::hash(&raw);
        raw.extend_from_slice(&digest.as_bytes()[..CHECKSUM_LEN]);
        let mut uri = String::with_capacity(TICKET_PREFIX.len() + (raw.len() * 8).div_ceil(5));
        uri.push_str(TICKET_PREFIX);
        uri.push_str(&crockford::encode(&raw));
        Ok(uri)
    }

    /// Decode and verify checksum from a `dl1://...` URI string.
    pub fn decode_uri(uri: &str) -> Result<Self, ProtoError> {
        let trimmed = uri.trim();
        let body = trimmed
            .strip_prefix(TICKET_PREFIX)
            .or_else(|| trimmed.strip_prefix("DL1://"))
            .ok_or(ProtoError::InvalidTicketPrefix)?;
        let raw = crockford::decode(body)?;
        if raw.len() < CHECKSUM_LEN + 1 {
            return Err(ProtoError::BufferTooShort {
                needed: CHECKSUM_LEN + 1,
                available: raw.len(),
            });
        }
        let split = raw.len() - CHECKSUM_LEN;
        let (payload, checksum) = raw.split_at(split);
        let expected = blake3::hash(payload);
        if &expected.as_bytes()[..CHECKSUM_LEN] != checksum {
            return Err(ProtoError::TicketChecksumMismatch);
        }
        let ticket: Self =
            postcard::from_bytes(payload).map_err(|e| ProtoError::Serialization(e.to_string()))?;
        if ticket.version != TICKET_VERSION {
            return Err(ProtoError::UnsupportedTicketVersion(ticket.version));
        }
        Ok(ticket)
    }
}
