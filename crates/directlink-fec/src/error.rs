use thiserror::Error;

/// Errors produced by Reed-Solomon FEC encoding, decoding, or shard reassembly.
#[derive(Debug, Error)]
pub enum FecError {
    #[error("frame payload is empty")]
    EmptyFrame,

    #[error("max shard payload must be > 4 bytes, got {0}")]
    InvalidShardPayloadSize(usize),

    #[error("frame requires {needed} shards, exceeding GF(2^8) maximum of 255")]
    TooManyShards { needed: usize },

    #[error("Reed-Solomon codec error: {0}")]
    ReedSolomon(String),

    #[error("shard length mismatch: expected {expected}, got {actual}")]
    ShardLengthMismatch { expected: usize, actual: usize },

    #[error("reconstructed frame length ({declared}) exceeds data buffer ({available})")]
    CorruptFrameLength { declared: usize, available: usize },

    #[error("invalid shard metadata: {0}")]
    InvalidShardMeta(&'static str),
}
