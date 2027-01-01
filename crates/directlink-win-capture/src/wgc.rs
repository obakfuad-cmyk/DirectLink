use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowTextLengthW, GetWindowTextW, IsWindowVisible,
};

/// Metadata describing a capturable top-level window for WGC Approved-App Whitelist Mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturableWindow {
    pub hwnd: u64,
    pub title: String,
}

/// Enumerate all visible titled top-level windows eligible for `Windows.Graphics.Capture`.
pub fn enumerate_capturable_windows() -> Vec<CapturableWindow> {
    let mut results: Vec<CapturableWindow> = Vec::new();
    let ptr = (&mut results as *mut Vec<CapturableWindow>).cast::<core::ffi::c_void>();
    // SAFETY: `results` lives on stack for the entire synchronous EnumWindows call.
    unsafe {
        let _ = EnumWindows(Some(enum_window_proc), LPARAM(ptr as isize));
    }
    results
}

unsafe extern "system" fn enum_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: Callback receives the valid stack Vec pointer passed into EnumWindows.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return true.into();
        }
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return true.into();
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        let written = GetWindowTextW(hwnd, &mut buf);
        if written > 0 {
            let title = String::from_utf16_lossy(&buf[..written as usize]);
            let out = &mut *(lparam.0 as *mut Vec<CapturableWindow>);
            out.push(CapturableWindow {
                hwnd: hwnd.0 as u64,
                title,
            });
        }
    }
    true.into()
}
