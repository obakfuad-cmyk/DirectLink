use thiserror::Error;

/// Errors produced by hardware codec enumeration, negotiation, encoding, decoding, or fan-out.
#[derive(Debug, Error)]
pub enum CodecError {
    #[error("Windows Media Foundation error: {0}")]
    MediaFoundation(#[from] windows_core::Error),

    #[error("FEC error: {0}")]
    Fec(#[from] directlink_fec::FecError),

    #[error("no mutually supported codec found")]
    NoCommonCodec,

    #[error("unknown peer slot: {0}")]
    UnknownPeer(u64),

    #[error("hardware codec backend error: {0}")]
    Backend(String),
}
