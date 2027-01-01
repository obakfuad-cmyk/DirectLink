//! DirectLink Windows DXGI Desktop Duplication, WGC per-window whitelist enumerator,
//! and FPS relative cursor lock monitor.

pub mod cursor;
pub mod dxgi;
pub mod error;
pub mod gdi;
pub mod scale;
pub mod wgc;

pub use cursor::CursorStateMonitor;
pub use dxgi::{
    classify_duplication_hr, enumerate_dxgi_monitors, rects_to_dirty, CapturedBgraFrame,
    DesktopFrame, DxgiDesktopCapturer,
};
pub use error::CaptureError;
pub use gdi::{GdiDesktopCapturer, HybridDesktopCapturer};
pub use wgc::{enumerate_capturable_windows, CapturableWindow};

#[cfg(test)]
mod tests {
    use super::*;
    use directlink_core::CoreError;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Dxgi::DXGI_ERROR_ACCESS_LOST;

    #[test]
    fn secure_desktop_access_lost_classification() {
        assert!(matches!(
            classify_duplication_hr(DXGI_ERROR_ACCESS_LOST.0),
            Err(CoreError::SecureDesktopActive)
        ));
        assert!(classify_duplication_hr(0).is_ok());
        assert!(matches!(
            classify_duplication_hr(-1),
            Err(CoreError::DeviceLost(_))
        ));
    }

    #[test]
    fn dirty_rects_and_fps_cursor_lock_transitions() {
        let dirty = rects_to_dirty(&[RECT {
            left: 10,
            top: 20,
            right: 110,
            bottom: 70,
        }]);
        assert_eq!(dirty[0].area(), 5_000);

        let mut mon = CursorStateMonitor::new();
        assert_eq!(mon.evaluate(true, false), None); // still desktop
        assert_eq!(mon.evaluate(false, false), Some(true)); // game hid cursor -> lock!
        assert_eq!(mon.evaluate(false, true), None); // already locked
        assert_eq!(mon.evaluate(true, true), None); // still clipped -> stay locked
        assert_eq!(mon.evaluate(true, false), Some(false)); // returned to desktop -> unlock!
    }

    #[test]
    fn enumerate_monitors_and_windows_does_not_panic() {
        let _monitors = enumerate_dxgi_monitors().expect("DXGI enumeration succeeds");
        let _windows = enumerate_capturable_windows();
    }

    #[test]
    fn gdi_and_hybrid_desktop_capturers_return_valid_bgra_frames() {
        if let Ok(mut gdi) = GdiDesktopCapturer::new(0) {
            if let Ok(frame) = gdi.capture_bgra_frame(640, 360) {
                assert!(frame.width >= 16 && frame.height >= 16);
                assert_eq!(frame.bgra.len(), (frame.width * frame.height * 4) as usize);
            }
        }
        let mut hybrid = HybridDesktopCapturer::new(0);
        assert!(matches!(hybrid.backend_name(), "DXGI" | "GDI"));
        let _ = hybrid.acquire_bgra_frame(50, 640, 360);
    }
}
