use windows::Win32::Foundation::RECT;
use windows::Win32::UI::WindowsAndMessaging::{
    GetClipCursor, GetCursorInfo, GetSystemMetrics, CURSORINFO, CURSOR_SHOWING, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN,
};

/// Monitors Host cursor visibility & clip rect to switch automatically between
/// Desktop Absolute pointer mode and FPS Relative Raw Mouse Lock mode.
#[derive(Debug, Default)]
pub struct CursorStateMonitor {
    last_locked_relative: bool,
}

impl CursorStateMonitor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Pure transition evaluator (also directly unit-testable without touching live cursor state).
    pub fn evaluate(&mut self, cursor_visible: bool, cursor_clipped_tightly: bool) -> Option<bool> {
        let locked_relative = !cursor_visible || cursor_clipped_tightly;
        if locked_relative != self.last_locked_relative {
            self.last_locked_relative = locked_relative;
            Some(locked_relative)
        } else {
            None
        }
    }

    /// Poll live Win32 cursor state (`GetCursorInfo` + `GetClipCursor`).
    /// Returns `Some(locked_relative)` only on state transitions.
    pub fn poll_transition(&mut self) -> Option<bool> {
        let mut ci = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `cbSize` is initialized as required by GetCursorInfo.
        let visible = if unsafe { GetCursorInfo(&mut ci) }.is_ok() {
            (ci.flags.0 & CURSOR_SHOWING.0) != 0
        } else {
            true
        };

        let mut clip = RECT::default();
        // SAFETY: Valid stack RECT for GetClipCursor + read-only GetSystemMetrics.
        let clipped_tightly = if unsafe { GetClipCursor(&mut clip) }.is_ok() {
            let vw = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
            let vh = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
            let cw = clip.right.saturating_sub(clip.left);
            let ch = clip.bottom.saturating_sub(clip.top);
            cw > 0 && ch > 0 && (cw < vw - 4 || ch < vh - 4)
        } else {
            false
        };

        self.evaluate(visible, clipped_tightly)
    }

    pub fn is_locked_relative(&self) -> bool {
        self.last_locked_relative
    }
}
