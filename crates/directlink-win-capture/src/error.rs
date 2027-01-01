use thiserror::Error;

/// Errors produced by DXGI Desktop Duplication, WGC capture, and cursor monitoring.
#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("Windows API error: {0}")]
    Win32(#[from] windows_core::Error),

    #[error("GPU error: {0}")]
    Gpu(#[from] directlink_win_gpu::GpuError),

    #[error("monitor index {0} not found")]
    MonitorNotFound(u8),

    #[error("secure desktop active (Winlogon/UAC)")]
    SecureDesktopActive,
}
