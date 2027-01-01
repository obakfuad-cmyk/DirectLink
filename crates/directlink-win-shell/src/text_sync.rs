//! Watches and sets the text on the Windows clipboard.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use windows::core::w;
use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
};

const CF_UNICODETEXT: u32 = 13;
const POLL: Duration = Duration::from_millis(150);

/// Reads the clipboard as text. `None` when it holds no text or another program has it open.
pub fn read_clipboard_text(owner: HWND) -> Option<String> {
    let _open = OpenGuard::open(owner)?;
    // SAFETY: The clipboard is open, and the handle stays valid until it is closed. The length is
    // bounded by GlobalSize in case the terminator is missing.
    unsafe {
        let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
        let mem = HGLOBAL(handle.0);
        let ptr = GlobalLock(mem).cast::<u16>();
        if ptr.is_null() {
            return None;
        }
        let units = std::slice::from_raw_parts(ptr, GlobalSize(mem) / 2);
        let len = units.iter().position(|&c| c == 0).unwrap_or(units.len());
        let text = String::from_utf16_lossy(&units[..len]);
        let _ = GlobalUnlock(mem);
        Some(text)
    }
}

/// Replaces the clipboard with `text`.
pub fn write_clipboard_text(owner: HWND, text: &str) -> bool {
    let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
    let Some(_open) = OpenGuard::open(owner) else {
        return false;
    };
    // SAFETY: The clipboard is open. The allocation is exactly `wide.len()` units, and ownership
    // passes to the system when SetClipboardData succeeds.
    unsafe {
        if EmptyClipboard().is_err() {
            return false;
        }
        let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2) else {
            return false;
        };
        let ptr = GlobalLock(mem).cast::<u16>();
        if ptr.is_null() {
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        let _ = GlobalUnlock(mem);
        SetClipboardData(CF_UNICODETEXT, HANDLE(mem.0)).is_ok()
    }
}

struct OpenGuard;

impl OpenGuard {
    fn open(owner: HWND) -> Option<Self> {
        // Another program may hold the clipboard for a moment.
        for _ in 0..8 {
            // SAFETY: `owner` is null or a window of this process.
            if unsafe { OpenClipboard(owner) }.is_ok() {
                return Some(Self);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }
}

impl Drop for OpenGuard {
    fn drop(&mut self) {
        // SAFETY: Balances the successful OpenClipboard in `open`.
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

/// Reports local clipboard changes and applies remote ones, without echoing them back.
pub struct ClipboardSync {
    set_tx: Sender<String>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ClipboardSync {
    /// `on_change` is called with new text copied on this PC after the call to `start`. Entries
    /// that password managers mark as private are not reported.
    pub fn start(
        max_bytes: usize,
        mut on_change: impl FnMut(String) + Send + 'static,
    ) -> std::io::Result<Self> {
        let (set_tx, set_rx) = channel::<String>();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        // SAFETY: No preconditions. Taken before the thread starts so that no change is missed.
        let baseline = unsafe { GetClipboardSequenceNumber() };
        let thread = std::thread::Builder::new()
            .name("dl-clipboard".into())
            .spawn(move || run(max_bytes, baseline, &mut on_change, &set_rx, &flag))?;
        Ok(Self {
            set_tx,
            stop,
            thread: Some(thread),
        })
    }

    /// Put text from the other PC on this clipboard.
    pub fn set(&self, text: String) {
        let _ = self.set_tx.send(text);
    }
}

impl Drop for ClipboardSync {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(
    max_bytes: usize,
    mut seen: u32,
    on_change: &mut dyn FnMut(String),
    set_rx: &Receiver<String>,
    stop: &AtomicBool,
) {
    // Setting clipboard data needs an owner window. A message-only window is never visible.
    // SAFETY: Uses the system STATIC class; destroyed at the end of this function.
    let owner = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!(""),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            None,
            None,
            None,
        )
    }
    .unwrap_or_default();
    // SAFETY: Registers (or looks up) a well-known format name.
    let private = unsafe { RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing")) };

    while !stop.load(Ordering::Relaxed) {
        let incoming = set_rx.recv_timeout(POLL).ok();
        // SAFETY: These queries have no preconditions.
        let (now, is_private) = unsafe {
            (
                GetClipboardSequenceNumber(),
                IsClipboardFormatAvailable(private).is_ok(),
            )
        };
        if let Some(text) = incoming {
            write_clipboard_text(owner, &text);
            // SAFETY: As above. Skipping past our own write is what prevents an echo.
            seen = unsafe { GetClipboardSequenceNumber() };
            continue;
        }
        if now != seen {
            seen = now;
            if !is_private {
                if let Some(text) = read_clipboard_text(owner) {
                    if !text.is_empty() && text.len() <= max_bytes {
                        on_change(text);
                    }
                }
            }
        }
    }
    // SAFETY: Created by this thread above.
    unsafe {
        let _ = DestroyWindow(owner);
    }
}
