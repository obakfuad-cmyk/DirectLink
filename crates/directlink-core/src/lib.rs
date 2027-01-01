//! DirectLink platform-agnostic core engine: traits, OWD estimator, LEDBAT++ P4 pacer,
//! Display Topology Graph, and focus-weighted multi-monitor bitrate allocator.

pub mod abr;
pub mod bitrate;
pub mod frame_order;
pub mod input_router;
pub mod input_sync;
pub mod owd;
pub mod pacer;
pub mod topology;
pub mod traits;

pub use abr::{
    DynamicBitrateController, DEFAULT_MAX_BITRATE_MBPS, INITIAL_ABR_QUALITY,
    LOCAL_NATIVE_BITRATE_MBPS, MAX_ABR_QUALITY, MIN_ABR_QUALITY,
};
pub use bitrate::{BitrateAllocator, MonitorMotionState};
pub use frame_order::FrameSequencer;
pub use input_router::{is_panic_hotkey, CoopInputRouter, INPUT_WATCHDOG_TIMEOUT_MS};
pub use input_sync::{HeldInputs, InputReceiver, InputSender};
pub use owd::{CongestionState, OwdEstimator, OwdSample};
pub use pacer::{
    LedbatPacer, MICRO_CHUNK_BYTES, RESUME_HYSTERESIS_US, TARGET_DELAY_US,
    VIDEO_LOSS_QUIET_WINDOW_US,
};
pub use topology::{DisplayTopology, EdgeDirection, VirtualRect};
pub use traits::{
    AudioCaptureMode, AudioCapturer, AudioPlayer, CaptureMode, CapturedFrame, ClipboardBridge,
    CodecProfile, CoreError, DirtyRect, EncodedFrame, FrameCapturer, GpuPreprocessor,
    InputInjector, InputPipelineStatus, PixelFormat, VideoDecoder, VideoEncoder,
    VirtualDisplayController,
};

#[cfg(test)]
mod tests {
    use super::*;
    use directlink_proto::MonitorDescriptor;

    #[test]
    fn dynamic_bitrate_controller_ramps_high_yields_on_congestion_and_recovers() {
        let mut abr = DynamicBitrateController::new(150.0);
        assert_eq!(abr.current_quality(), INITIAL_ABR_QUALITY);

        // Clean healthy frames ramp aggressively up to Q96 (near-lossless).
        let mut t = 1_000_000u64;
        for _ in 0..10 {
            t += 300_000;
            abr.on_frame_sent(t, 120_000, 1_500, 1_200, false);
        }
        assert_eq!(abr.current_quality(), MAX_ABR_QUALITY);

        // Sustained congestion / backpressure yields rapidly down toward MIN_ABR_QUALITY.
        for _ in 0..10 {
            t += 200_000;
            abr.on_frame_sent(t, 120_000, 15_000, 25_000, true);
        }
        assert!(abr.current_quality() <= 60);
        assert!(abr.current_quality() >= MIN_ABR_QUALITY);

        // Packet loss feedback drops further but respects the floor.
        t += 200_000;
        let q_after_loss = abr.on_network_feedback(t, 12_000, true);
        assert!(q_after_loss >= MIN_ABR_QUALITY);

        // Once link recovers cleanly, quality ramps smoothly back up to >= 94.
        for _ in 0..25 {
            t += 300_000;
            abr.on_frame_sent(t, 90_000, 1_200, 1_200, false);
        }
        assert!(
            abr.current_quality() >= 94,
            "expected recovery >= Q94, got Q{}",
            abr.current_quality()
        );

        // Soft ceiling guard trims quality when sustained bitrate exceeds ceiling.
        abr.set_max_bitrate_mbps(40.0);
        let q_before = abr.current_quality();
        for _ in 0..4 {
            t += 250_000;
            abr.on_frame_sent(t, 2_000_000, 1_000, 1_200, false);
        }
        assert!(
            abr.current_quality() < q_before,
            "expected ceiling guard to trim quality below {q_before}, got {}",
            abr.current_quality()
        );
    }

    #[test]
    fn owd_and_ledbat_pacer_yield_instantly_on_spike_and_recover() {
        let mut owd = OwdEstimator::default();
        let mut pacer = LedbatPacer::new();

        // Simulate 10 steady packets with a +500_000 us constant clock offset (must be ignored).
        let mut sample = owd.on_packet(0, 500_000);
        for i in 1..=10u64 {
            let send = i * 1_000;
            let recv = 500_000 + send;
            sample = owd.on_packet(send, recv);
        }
        assert_eq!(sample.queuing_delay_us, 0);
        pacer.on_feedback(10_000, sample.queuing_delay_us, false, false);
        assert!(!pacer.is_paused());
        assert!(pacer.poll_send_budget(10_000) >= MICRO_CHUNK_BYTES);

        // Simulate a sudden +4 ms queuing delay spike -> P4 must throttle to 0 immediately (< 5 ms).
        let spike_sample = owd.on_packet(11_000, 500_000 + 15_000);
        assert!(spike_sample.queuing_delay_us >= 1_000);
        pacer.on_feedback(12_000, 4_000, false, false);
        assert!(pacer.is_paused());
        assert_eq!(pacer.poll_send_budget(12_000), 0);

        // Delay drops back below hysteresis -> P4 resumes in 8 KiB micro-chunks.
        pacer.on_feedback(20_000, 500, false, false);
        assert!(!pacer.is_paused());
        assert_eq!(pacer.poll_send_budget(20_000), MICRO_CHUNK_BYTES);

        // Video packet loss triggers 100 ms quiet window.
        pacer.on_feedback(30_000, 200, true, false);
        assert_eq!(pacer.poll_send_budget(50_000), 0);
        pacer.on_feedback(129_999, 200, false, false);
        assert_eq!(pacer.poll_send_budget(129_999), 0);
        pacer.on_feedback(130_000, 200, false, true);
        assert!(!pacer.is_paused());
        assert!(pacer.poll_send_budget(130_000) >= MICRO_CHUNK_BYTES);
    }

    #[test]
    fn three_monitor_stacked_and_negative_mouse_never_escapes_active_monitor() {
        let monitors = vec![
            MonitorDescriptor {
                monitor_id: 0,
                name: "Left".into(),
                left: -1920,
                top: 0,
                width: 1920,
                height: 1080,
                dpi: 96,
                refresh_hz_millihz: 60_000,
                hdr_capable: false,
                primary: false,
                virtual_display: false,
            },
            MonitorDescriptor {
                monitor_id: 1,
                name: "Primary Center".into(),
                left: 0,
                top: 0,
                width: 2560,
                height: 1440,
                dpi: 120,
                refresh_hz_millihz: 144_000,
                hdr_capable: true,
                primary: true,
                virtual_display: false,
            },
            MonitorDescriptor {
                monitor_id: 2,
                name: "Bottom Stacked".into(),
                left: 0,
                top: 1440,
                width: 1920,
                height: 1080,
                dpi: 96,
                refresh_hz_millihz: 60_000,
                hdr_capable: false,
                primary: false,
                virtual_display: false,
            },
        ];
        let topo = DisplayTopology::new(monitors.clone()).expect("topology");
        let b = topo.virtual_desktop_bounds();
        assert_eq!((b.left, b.top, b.width(), b.height()), (-1920, 0, 4480, 2520));

        let test_pts = [
            (0.0f32, 0.0f32),
            (0.5, 0.5),
            (1.0, 1.0),
            (0.0, 1.0),
            (1.0, 0.0),
            (0.9999, 0.9999),
        ];
        for m in &monitors {
            for &(nx, ny) in &test_pts {
                let (ax, ay) = topo
                    .normalized_to_sendinput_abs_with_bounds(
                        m.monitor_id,
                        nx,
                        ny,
                        b.left,
                        b.top,
                        b.width(),
                        b.height(),
                    )
                    .expect("abs");
                // Simulate exact Windows win32k inverse mapping!
                let landed_x = b.left + (((ax as i64) * (b.width() as i64)) >> 16) as i32;
                let landed_y = b.top + (((ay as i64) * (b.height() as i64)) >> 16) as i32;
                assert!(
                    landed_x >= m.left && landed_x < m.left + m.width as i32,
                    "monitor {} x escaped: nx={nx} landed_x={landed_x} not in [{}..{})",
                    m.monitor_id,
                    m.left,
                    m.left + m.width as i32
                );
                assert!(
                    landed_y >= m.top && landed_y < m.top + m.height as i32,
                    "monitor {} y escaped: ny={ny} landed_y={landed_y} not in [{}..{})",
                    m.monitor_id,
                    m.top,
                    m.top + m.height as i32
                );
            }
        }
    }

    #[test]
    fn mixed_dpi_multi_monitor_coordinate_mapping() {
        let topo = DisplayTopology::new(vec![
            MonitorDescriptor {
                monitor_id: 0,
                name: "Primary 4K".into(),
                left: 0,
                top: 0,
                width: 3840,
                height: 2160,
                dpi: 144, // 150%
                refresh_hz_millihz: 144_000,
                hdr_capable: true,
                primary: true,
                virtual_display: false,
            },
            MonitorDescriptor {
                monitor_id: 1,
                name: "Left 1080p".into(),
                left: -1920,
                top: 540,
                width: 1920,
                height: 1080,
                dpi: 96, // 100%
                refresh_hz_millihz: 60_000,
                hdr_capable: false,
                primary: false,
                virtual_display: false,
            },
        ])
        .expect("valid topology");

        let bounds = topo.virtual_desktop_bounds();
        assert_eq!(bounds.left, -1920);
        assert_eq!(bounds.top, 0);
        assert_eq!(bounds.right, 3840);
        assert_eq!(bounds.bottom, 2160);

        // Round-trip a point on the negative-coordinate 1080p monitor
        let (mid, nx, ny) = topo.virtual_to_normalized(-960, 1080).expect("hit left");
        assert_eq!(mid, 1);
        let (vx, vy) = topo.normalized_to_virtual(mid, nx, ny).expect("back");
        assert_eq!((vx, vy), (-960, 1080));

        // SendInput virtual desktop mapping stays strictly in 0..=65535
        let (ax, ay) = topo.normalized_to_sendinput_abs(0, 1.0, 1.0).expect("abs");
        assert!(ax > 60_000 && ax <= 65_535);
        assert!(ay > 60_000 && ay <= 65_535);

        assert_eq!(topo.find_adjacent_monitor(0, EdgeDirection::Left), Some(1));
        assert_eq!(topo.find_adjacent_monitor(1, EdgeDirection::Right), Some(0));
        assert_eq!(topo.find_adjacent_monitor(0, EdgeDirection::Right), None);
    }

    #[test]
    fn focus_weighted_bitrate_allocator_behavior() {
        let alloc = BitrateAllocator::default();
        let budget = 100_000_000u64; // 100 Mbps

        // All static -> 0 bps everywhere
        let idle = alloc.allocate(
            budget,
            &[
                MonitorMotionState {
                    monitor_id: 0,
                    is_focused: true,
                    dirty_pixel_ratio: 0.0,
                },
                MonitorMotionState {
                    monitor_id: 1,
                    is_focused: false,
                    dirty_pixel_ratio: 0.0,
                },
            ],
        );
        assert_eq!(idle, vec![(0, 0), (1, 0)]);

        // One active -> 100%
        let single = alloc.allocate(
            budget,
            &[
                MonitorMotionState {
                    monitor_id: 0,
                    is_focused: false,
                    dirty_pixel_ratio: 0.0,
                },
                MonitorMotionState {
                    monitor_id: 1,
                    is_focused: false,
                    dirty_pixel_ratio: 0.4,
                },
            ],
        );
        assert_eq!(single, vec![(0, 0), (1, budget)]);

        // Dual active -> 80/20 split (focused gets 80%)
        let dual = alloc.allocate(
            budget,
            &[
                MonitorMotionState {
                    monitor_id: 0,
                    is_focused: true,
                    dirty_pixel_ratio: 0.5,
                },
                MonitorMotionState {
                    monitor_id: 1,
                    is_focused: false,
                    dirty_pixel_ratio: 0.5,
                },
            ],
        );
        assert_eq!(dual, vec![(0, 80_000_000), (1, 20_000_000)]);
        assert!(dual.iter().map(|&(_, b)| b).sum::<u64>() <= budget);
    }
}
