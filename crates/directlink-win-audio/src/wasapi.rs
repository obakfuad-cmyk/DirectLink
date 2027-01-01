use directlink_core::AudioCaptureMode;
use windows::Win32::Media::Audio::{
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, eCapture, eRender, IMMDeviceEnumerator,
    MMDeviceEnumerator, DEVICE_STATE_ACTIVE, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
};

use crate::error::AudioError;

/// Discovered Windows audio endpoint summary (output speakers or input microphone).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioEndpointInfo {
    pub id: String,
    pub is_capture: bool,
}

/// Build `AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS` matching `AudioCaptureMode` for Windows 10 (2004+)/11
/// WASAPI Process-Tree Loopback (echo-free exclusion of Discord/Teams/DirectLink).
pub fn build_process_loopback_params(
    mode: &AudioCaptureMode,
) -> Option<AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS> {
    match mode {
        AudioCaptureMode::IncludeProcessTree { pid } => Some(AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
            TargetProcessId: *pid,
            ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
        }),
        AudioCaptureMode::ExcludeProcessTrees { pids } => pids.first().map(|&pid| {
            AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
            }
        }),
        AudioCaptureMode::FullEndpointLoopback => None,
    }
}

/// Enumerate active WASAPI render (output) and capture (microphone) endpoints.
pub fn enumerate_audio_endpoints() -> Result<Vec<AudioEndpointInfo>, AudioError> {
    let mut out = Vec::new();
    // SAFETY: Balanced COM initialization and standard MMDeviceEnumerator queries.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;

        for (flow, is_capture) in [(eRender, false), (eCapture, true)] {
            if let Ok(collection) = enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) {
                if let Ok(count) = collection.GetCount() {
                    for i in 0..count {
                        if let Ok(dev) = collection.Item(i) {
                            if let Ok(id_pwstr) = dev.GetId() {
                                if let Ok(id) = id_pwstr.to_string() {
                                    out.push(AudioEndpointInfo { id, is_capture });
                                }
                                windows::Win32::System::Com::CoTaskMemFree(Some(
                                    id_pwstr.0.cast(),
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(out)
}
