use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::Ime::{ImmAssociateContext, HIMC};

/// RAII guard suppressing client-side IME (`ImmAssociateContext(hwnd, NULL)`) when
/// Host Hardware Scancode / Avro Mode is active, restoring the prior IME context on drop.
pub struct ViewportImeGuard {
    hwnd: HWND,
    previous_himc: HIMC,
    suppressed: bool,
}

impl ViewportImeGuard {
    /// Suppress local Windows IME / client-side Avro on `hwnd` so keystrokes go raw to Host.
    pub fn suppress(hwnd: HWND) -> Self {
        // SAFETY: ImmAssociateContext(hwnd, NULL) is documented to detach the IME context safely.
        let prev = unsafe { ImmAssociateContext(hwnd, HIMC::default()) };
        Self {
            hwnd,
            previous_himc: prev,
            suppressed: true,
        }
    }

    /// Explicitly restore the prior IME context (e.g., switching to Client-Composed Unicode Mode).
    pub fn restore(&mut self) {
        if self.suppressed {
            // SAFETY: Restoring exact HIMC handle returned by ImmAssociateContext.
            unsafe {
                let _ = ImmAssociateContext(self.hwnd, self.previous_himc);
            }
            self.suppressed = false;
        }
    }

    pub fn is_suppressed(&self) -> bool {
        self.suppressed
    }
}

impl Drop for ViewportImeGuard {
    fn drop(&mut self) {
        self.restore();
    }
}
