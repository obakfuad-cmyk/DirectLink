use thiserror::Error;

use crate::capabilities::Capabilities;

/// Errors produced while encoding, decoding, or validating DirectLink wire messages.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ProtoError {
    #[error("buffer too short: need {needed} bytes, got {available}")]
    BufferTooShort { needed: usize, available: usize },

    #[error("unknown datagram lane tag: 0x{0:02x}")]
    UnknownLaneTag(u8),

    #[error("unknown input event tag: 0x{0:02x}")]
    UnknownInputEventTag(u8),

    #[error("invalid video shard header: {0}")]
    InvalidVideoShardHeader(&'static str),

    #[error("payload exceeds maximum allowed size ({len} > {max})")]
    PayloadTooLarge { len: usize, max: usize },

    #[error("too many items ({count} > {max})")]
    TooManyItems { count: usize, max: usize },

    #[error("invalid UTF-8 string in wire message")]
    InvalidUtf8,

    #[error("invalid boolean value: {0}")]
    InvalidBool(u8),

    #[error("invalid non-finite float value in wire message")]
    InvalidFloat,

    #[error("postcard serialization error: {0}")]
    Serialization(String),

    #[error("invalid ticket prefix (expected dl1://)")]
    InvalidTicketPrefix,

    #[error("invalid Crockford Base32 character: '{0}'")]
    InvalidBase32Char(char),

    #[error("ticket checksum mismatch")]
    TicketChecksumMismatch,

    #[error("unsupported ticket version: {0}")]
    UnsupportedTicketVersion(u8),

    #[error("missing required capability: {required:?} (granted: {granted:?})")]
    MissingCapability {
        required: Capabilities,
        granted: Capabilities,
    },
}
