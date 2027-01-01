//! DirectLink Windows WASAPI Process-Tree Loopback, low-delay 48 kHz framed audio codec with PLC,
//! and +-0.5% drift-corrected adaptive jitter ring buffer.

pub mod error;
pub mod stream;
pub mod wasapi;

pub use directlink_media::{
    AdaptiveAudioJitterBuffer, LowDelayAudioCodec, CHANNELS, FRAME_SAMPLES_2_5MS, FRAME_SAMPLES_5MS,
    SAMPLE_RATE,
};
pub use error::AudioError;
pub use stream::{start_loopback_capture, AudioPlayer, AudioThread};
pub use wasapi::{build_process_loopback_params, enumerate_audio_endpoints, AudioEndpointInfo};

#[cfg(test)]
mod tests {
    use super::*;
    use directlink_core::AudioCaptureMode;
    use windows::Win32::Media::Audio::{
        PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
        PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    };

    #[test]
    fn wasapi_process_loopback_params_and_endpoint_enum() {
        let inc = build_process_loopback_params(&AudioCaptureMode::IncludeProcessTree { pid: 1234 })
            .expect("include params");
        assert_eq!(inc.TargetProcessId, 1234);
        assert_eq!(
            inc.ProcessLoopbackMode,
            PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
        );

        let exc = build_process_loopback_params(&AudioCaptureMode::ExcludeProcessTrees {
            pids: vec![5678],
        })
        .expect("exclude params");
        assert_eq!(exc.TargetProcessId, 5678);
        assert_eq!(
            exc.ProcessLoopbackMode,
            PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
        );
        assert!(build_process_loopback_params(&AudioCaptureMode::FullEndpointLoopback).is_none());

        // Real Windows WASAPI enumeration must not panic (may return 0 devices in headless sandbox).
        let _endpoints = enumerate_audio_endpoints();
    }
}
