use bytes::Bytes;
use directlink_proto::{ClipboardFormat, InputEvent, MonitorDescriptor};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Shared core error type returned by platform adapter trait implementations.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("secure desktop active (Winlogon/UAC) — capture temporarily unavailable")]
    SecureDesktopActive,

    #[error("device lost or access reset: {0}")]
    DeviceLost(String),

    #[error("unsupported codec or pixel format: {0}")]
    Unsupported(String),

    #[error("invalid topology: {0}")]
    InvalidTopology(&'static str),

    #[error("backend error: {0}")]
    Backend(String),
}

/// GPU/frame pixel formats supported by the DirectLink pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PixelFormat {
    Bgra8,
    Rgba16F,
    R10G10B10A2,
    Nv12,
    P010,
    Yuv444,
}

/// Hardware codec negotiation ladder profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CodecProfile {
    Av1Main8,
    Av1Main10,
    Av1High444,
    HevcMain8,
    HevcMain10Hdr,
    HevcRext444,
    H264High,
    H264High444,
}

/// Host capture mode (full monitor via DXGI or per-app whitelist via WGC).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureMode {
    DisplayDuplication { monitor_id: u8 },
    WindowWhitelist { window_handle: u64 },
}

/// Dirty rectangle reported by DXGI Desktop Duplication for 0-FPS idle & ROI encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirtyRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl DirtyRect {
    pub fn area(&self) -> u64 {
        let w = i64::from(self.right).saturating_sub(i64::from(self.left)).max(0) as u64;
        let h = i64::from(self.bottom).saturating_sub(i64::from(self.top)).max(0) as u64;
        w.saturating_mul(h)
    }
}

/// Metadata for a captured frame kept in GPU VRAM (zero CPU pixel copies on hot path).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedFrame {
    pub monitor_id: u8,
    pub sequence: u64,
    pub timestamp_us: u64,
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub dirty_rects: Vec<DirtyRect>,
    /// Opaque platform handle/slot ID pointing to the GPU texture inside the ring pool.
    pub gpu_surface_slot: usize,
}

/// Output of a hardware video encoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedFrame {
    pub track_id: u8,
    pub frame_id: u32,
    pub timestamp_us: u64,
    pub is_keyframe: bool,
    pub is_intra_refresh: bool,
    pub ltr_slot: u8,
    pub data: Bytes,
}

/// WASAPI audio loopback isolation modes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioCaptureMode {
    FullEndpointLoopback,
    IncludeProcessTree { pid: u32 },
    ExcludeProcessTrees { pids: Vec<u32> },
}

/// Runtime status of the Host keyboard/HID injection pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputPipelineStatus {
    /// Companion KMDF VHF driver active — zero `LLKHF_INJECTED` flag (native Avro/IME).
    VhfKernelDriver,
    /// Portable `SendInput` fallback active (`\\.\DirectLinkVhf` absent).
    PortableSendInputFallback,
}

/// Platform-agnostic frame capturer contract.
pub trait FrameCapturer: Send {
    fn mode(&self) -> CaptureMode;
    fn acquire_next_frame(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>, CoreError>;
    fn release_frame(&mut self, slot: usize) -> Result<(), CoreError>;
}

/// Platform-agnostic GPU color conversion & HDR tone-mapping pre-processor contract.
pub trait GpuPreprocessor: Send {
    fn convert_surface(
        &mut self,
        input_slot: usize,
        src_format: PixelFormat,
        dst_format: PixelFormat,
        hdr_to_sdr_tonemap: bool,
    ) -> Result<usize, CoreError>;
}

/// Platform-agnostic zero-copy hardware video encoder contract.
pub trait VideoEncoder: Send {
    fn profile(&self) -> CodecProfile;
    fn set_target_bitrate_bps(&mut self, bitrate_bps: u64) -> Result<(), CoreError>;
    fn encode_surface(
        &mut self,
        surface_slot: usize,
        timestamp_us: u64,
        dirty_rects: &[DirtyRect],
        force_keyframe: bool,
        invalidate_to_ltr: Option<u8>,
    ) -> Result<EncodedFrame, CoreError>;
}

/// Platform-agnostic zero-copy hardware video decoder contract.
pub trait VideoDecoder: Send {
    fn profile(&self) -> CodecProfile;
    fn decode_frame(&mut self, frame: &EncodedFrame) -> Result<usize, CoreError>;
}

/// Platform-agnostic audio capture backend contract.
pub trait AudioCapturer: Send {
    fn set_mode(&mut self, mode: AudioCaptureMode) -> Result<(), CoreError>;
    fn read_pcm_f32(&mut self, out: &mut [f32]) -> Result<usize, CoreError>;
}

/// Platform-agnostic audio playout backend contract.
pub trait AudioPlayer: Send {
    fn write_pcm_f32(&mut self, samples: &[f32]) -> Result<usize, CoreError>;
}

/// Platform-agnostic input injector contract (VHF driver / SendInput / Synthetic Pointer).
pub trait InputInjector: Send {
    fn pipeline_status(&self) -> InputPipelineStatus;
    fn inject_event(&mut self, event: &InputEvent) -> Result<(), CoreError>;
    fn release_all(&mut self) -> Result<(), CoreError>;
}

/// Platform-agnostic virtual display controller (`IddCx` / Privacy Mode).
pub trait VirtualDisplayController: Send {
    fn is_available(&self) -> bool;
    fn create_virtual_display(
        &mut self,
        width: u32,
        height: u32,
        refresh_hz: u32,
        dpi: u32,
    ) -> Result<u8, CoreError>;
    fn remove_virtual_display(&mut self, monitor_id: u8) -> Result<(), CoreError>;
    fn set_privacy_mode(&mut self, enabled: bool) -> Result<(), CoreError>;
    fn list_displays(&self) -> Result<Vec<MonitorDescriptor>, CoreError>;
}

/// Platform-agnostic clipboard & virtual shell bridge contract.
pub trait ClipboardBridge: Send {
    fn advertise(&mut self, format: ClipboardFormat, data: Bytes) -> Result<(), CoreError>;
    fn poll_outgoing(&mut self) -> Result<Option<(ClipboardFormat, Bytes)>, CoreError>;
}
