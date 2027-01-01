//! DirectLink Windows WASAPI Process-Tree Loopback, low-delay 48 kHz framed audio codec with PLC,
//! and +-0.5% drift-corrected adaptive jitter ring buffer.

pub mod codec;
pub mod error;
pub mod jitter;
pub mod stream;
pub mod wasapi;

pub use codec::{LowDelayAudioCodec, CHANNELS, FRAME_SAMPLES_2_5MS, FRAME_SAMPLES_5MS, SAMPLE_RATE};
pub use error::AudioError;
pub use jitter::AdaptiveAudioJitterBuffer;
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
    fn audio_codec_2_5ms_and_5ms_round_trip_and_plc() {
        for &frame_len in &[FRAME_SAMPLES_2_5MS, FRAME_SAMPLES_5MS] {
            let mut enc = LowDelayAudioCodec::new(frame_len).expect("enc");
            let mut dec = LowDelayAudioCodec::new(frame_len).expect("dec");
            let pcm: Vec<f32> = (0..frame_len * CHANNELS)
                .map(|i| ((i as f32 * 0.1).sin()) * 0.7)
                .collect();

            let pkt = enc.encode(&pcm).expect("encode");
            let decoded = dec.decode(&pkt).expect("decode");
            assert_eq!(decoded.len(), pcm.len());

            // Verify high signal fidelity (low max error)
            let max_err = pcm
                .iter()
                .zip(decoded.iter())
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(max_err < 0.05, "max reconstruction error too high: {max_err}");

            // Verify PLC smoothly attenuates lost frames instead of emitting clicks/zeros
            let plc1 = dec.conceal_loss();
            let plc2 = dec.conceal_loss();
            let e1: f32 = plc1.iter().map(|s| s.abs()).sum();
            let e2: f32 = plc2.iter().map(|s| s.abs()).sum();
            assert!(e1 > 0.0 && e2 < e1);
        }
    }

    #[test]
    fn adaptive_jitter_buffer_micro_pitch_drift_correction() {
        let mut jb = AdaptiveAudioJitterBuffer::new(240, 2);
        // Under-filled -> slightly slows down (< 1.0)
        jb.push_interleaved(&vec![0.5f32; 120 * 2]);
        assert!(jb.drift_ratio() < 1.0 && jb.drift_ratio() >= 0.995);

        // Over-filled -> slightly speeds up (> 1.0)
        jb.push_interleaved(&vec![0.5f32; 600 * 2]);
        assert!(jb.drift_ratio() > 1.0 && jb.drift_ratio() <= 1.005);

        let mut out = vec![0.0f32; 240 * 2];
        let pulled = jb.pull_interleaved(&mut out);
        assert_eq!(pulled, 240);
    }

    #[test]
    fn jitter_buffer_skips_backlog_and_refills_after_underrun() {
        let mut jb = AdaptiveAudioJitterBuffer::new(240, 2);
        let mut out = vec![1.0f32; 120 * 2];
        jb.push_interleaved(&[0.5; 100 * 2]);
        assert_eq!(jb.pull_interleaved(&mut out), 0, "waits for the target fill");
        assert!(out.iter().all(|&s| s == 0.0));
        jb.push_interleaved(&vec![0.5; 5000 * 2]);
        assert_eq!(jb.buffered_frames(), 240, "backlog is skipped");
        assert_eq!(jb.pull_interleaved(&mut out), 120);
    }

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
