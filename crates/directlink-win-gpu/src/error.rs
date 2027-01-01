use thiserror::Error;

/// Errors produced by D3D11 device management, HLSL shaders, texture pools, or flip-model presentation.
#[derive(Debug, Error)]
pub enum GpuError {
    #[error("Windows API error: {0}")]
    Win32(#[from] windows_core::Error),

    #[error("HLSL shader compile error: {0}")]
    ShaderCompile(String),

    #[error("unsupported format conversion: {from:?} -> {to:?}")]
    UnsupportedConversion {
        from: directlink_core::PixelFormat,
        to: directlink_core::PixelFormat,
    },

    #[error("invalid texture slot index: {0}")]
    InvalidSlot(usize),

    #[error("present swapchain failed or device removed")]
    DeviceLost,
}
