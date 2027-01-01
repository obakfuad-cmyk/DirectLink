//! What the viewer needs from the system it runs on. Each system provides the same names.

#[cfg(windows)]
mod system {
    pub use directlink_win_audio::AudioPlayer;
    pub use directlink_win_codec::{DecodedPicture, UnifiedVideoDecoder, DLHW_CODEC_HEVC, MAGIC_DLHW};
    /// The graphics card to decode on.
    pub use directlink_win_gpu::D3d11DeviceManager as Gpu;
    /// A decoded picture in video memory.
    pub use directlink_win_gpu::Nv12Picture as GpuPicture;
    pub use directlink_win_shell::ClipboardSync;
}

#[cfg(target_os = "macos")]
mod system {
    pub use directlink_mac_media::{
        AudioPlayer, ClipboardSync, DecodedPicture, Gpu, GpuPicture, UnifiedVideoDecoder,
        DLHW_CODEC_HEVC, MAGIC_DLHW,
    };
}

pub use system::*;

/// What the computer running this program is called in the interface.
pub const THIS_COMPUTER: &str = if cfg!(target_os = "macos") { "Mac" } else { "PC" };
