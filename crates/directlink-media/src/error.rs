use thiserror::Error;

/// Errors produced by audio coding.
#[derive(Debug, Error)]
pub enum AudioError {
    #[error("corrupt audio packet")]
    CorruptPacket,

    #[error("invalid channel count or frame size")]
    InvalidFormat,
}
