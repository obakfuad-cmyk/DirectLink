use thiserror::Error;

/// Errors produced by WASAPI capture/playout, audio coding, or drift-corrected jitter buffering.
#[derive(Debug, Error)]
pub enum AudioError {
    #[error("Windows WASAPI error: {0}")]
    Wasapi(#[from] windows_core::Error),

    #[error(transparent)]
    Codec(#[from] directlink_media::AudioError),

    #[error("invalid channel count or frame size")]
    InvalidFormat,
}
