//! Mac versions of decoding, sound and clipboard. Empty on other systems.
#![cfg(target_os = "macos")]

pub mod audio;
pub mod clipboard;
pub mod decoder;
pub mod encoder;
mod sps;

pub use audio::AudioPlayer;
pub use clipboard::{read_clipboard_text, write_clipboard_text, ClipboardSync};
pub use decoder::{
    DecodedPicture, Gpu, GpuPicture, UnifiedVideoDecoder, DLHW_CODEC_H264, DLHW_CODEC_HEVC, MAGIC_DLHW,
};
