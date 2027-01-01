use thiserror::Error;

/// Errors produced by jailed path validation, BLAKE3 Merkle chunking, or resumable transfers.
#[derive(Debug, Error)]
pub enum FileError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("unsafe path rejected: {0}")]
    UnsafePath(String),

    #[error("chunk hash mismatch at chunk {chunk_index}")]
    ChunkHashMismatch { chunk_index: u32 },

    #[error("chunk index out of bounds: {index} >= {count}")]
    ChunkOutOfBounds { index: u32, count: u32 },

    #[error("Merkle root verification failed")]
    MerkleRootMismatch,

    #[error("transfer is paused")]
    Paused,
}
