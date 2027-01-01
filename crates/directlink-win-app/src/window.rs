//! The Win32 window: messages, input for the UI and the remote PC, tray icon and dialogs.
//!
//! Window messages only record what happened in [`Input`]. The app picks it up with [`take_input`].
//! No Win32 call that can send messages is made while `Input` is borrowed.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use directlink_proto::{ImePipelineMode, InputEvent};
use directlink_win_input::scancode_to_hid;
use egui::{Event, Key, Modifiers, MouseWheelUnit, PointerButton, Pos2, Vec2};
use windows::core::{w, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    GetLastError, COLORREF, ERROR_ALREADY_EXISTS, HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_CAPTION_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, OFN_ALLOWMULTISELECT, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR,
    OPENFILENAMEW,
};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, RegisterHotKey, ReleaseCapture, SetCapture, TrackMouseEvent, UnregisterHotKey,
    MAPVK_VK_TO_VSC, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::Shell::{
    DragAcceptFiles, DragFinish, DragQueryFileW, Shell_NotifyIconW, HDROP, NIF_ICON, NIF_INFO,
    NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::*;

const CLASS: PCWSTR = w!("DirectLinkMainWindow");
const WM_WAKE: u32 = WM_APP + 1;
const WM_TRAY: u32 = WM_APP + 2;
const WM_SHOW_FROM_OTHER: u32 = WM_APP + 3;
const PANIC_HOTKEY: i32 = 1;
const LIVE_TIMER: usize = 1;
const TRAY_OPEN: usize = 1;
const TRAY_STOP: usize = 2;
const TRAY_QUIT: usize = 3;

/// Everything that happened since the last [`take_input`], plus the state needed to interpret
/// what comes next.
pub struct Input {
    pub egui: Vec<Event>,
    pub modifiers: Modifiers,
    pub remote: Vec<InputEvent>,
    pub release_remote: bool,
    pub dropped: Vec<PathBuf>,
    pub resized: Option<(u32, u32)>,
    pub close: bool,
    pub show: bool,
    pub quit: bool,
    pub stop_sharing: bool,
    pub panic: bool,
    pub toggle_toolbar: bool,
    pub toggle_fullscreen: bool,
    pub theme_changed: bool,
    /// Something needs a redraw.
    pub dirty: bool,
    route: Route,
    /// Keys and buttons pressed on the remote PC, so that each release goes to the same place.
    remote_keys: BTreeSet<u8>,
    remote_buttons: u8,
    buttons_down: u8,
    high_surrogate: u16,
    tracking_leave: bool,
    cursor: HCURSOR,
}

/// Where input goes. Set by the app after every frame.
#[derive(Debug, Clone, Copy)]
pub struct Route {
    pub streaming: bool,
    /// The pointer is over the toolbar or a dialog.
    pub ui_pointer: bool,
    /// A text field of ours has the keyboard.
    pub ui_keyboard: bool,
    /// Send Alt+Tab and the Windows key to the remote PC.
    pub system_keys: bool,
    pub keyboard: ImePipelineMode,
    pub monitor: u8,
    /// Remote picture on the window, in pixels: x, y, width, height.
    pub video: (f32, f32, f32, f32),
    pub scale: f32,
}

thread_local! {
    static INPUT: RefCell<Input> = RefCell::new(Input {
        egui: Vec::new(),
        modifiers: Modifiers::NONE,
        remote: Vec::new(),
        release_remote: false,
        dropped: Vec::new(),
        resized: None,
        close: false,
        show: false,
        quit: false,
        stop_sharing: false,
        panic: false,
        toggle_toolbar: false,
        toggle_fullscreen: false,
        theme_changed: false,
        dirty: true,
        route: Route {
            streaming: false,
            ui_pointer: true,
            ui_keyboard: true,
            system_keys: false,
            keyboard: ImePipelineMode::HostHardwareScancode,
            monitor: 0,
            video: (0.0, 0.0, 1.0, 1.0),
            scale: 1.0,
        },
        remote_keys: BTreeSet::new(),
        remote_buttons: 0,
        buttons_down: 0,
        high_surrogate: 0,
        tracking_leave: false,
        cursor: HCURSOR::default(),
    });
    /// Draws a frame. Called from Windows' own message loop while the window is moved or resized.
    static LIVE_FRAME: RefCell<Option<fn()>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Input) -> R) -> R {
    INPUT.with(|i| f(&mut i.borrow_mut()))
}

pub fn is_dirty() -> bool {
    with(|i| i.dirty)
}

/// Take what happened and start collecting anew.
pub fn take_input(f: impl FnOnce(&mut Input)) {
    with(|i| {
        f(i);
        i.egui.clear();
        i.remote.clear();
        i.dropped.clear();
        i.resized = None;
        for flag in [
            &mut i.release_remote,
            &mut i.close,
            &mut i.show,
            &mut i.quit,
            &mut i.stop_sharing,
            &mut i.panic,
            &mut i.toggle_toolbar,
            &mut i.toggle_fullscreen,
            &mut i.theme_changed,
            &mut i.dirty,
        ] {
            *flag = false;
        }
    });
}

pub fn set_route(route: Route) {
    with(|i| {
        if i.route.streaming && !route.streaming {
            i.remote_keys.clear();
            i.remote_buttons = 0;
        }
        i.route = route;
    });
}

/// Pointer shape inside the window. `None` hides it.
pub fn set_cursor(id: Option<PCWSTR>) {
    // SAFETY: System cursors are shared and always available.
    let cursor = id.map_or(HCURSOR::default(), |id| unsafe {
        LoadCursorW(None, id).unwrap_or_default()
    });
    let changed = with(|i| std::mem::replace(&mut i.cursor, cursor) != cursor);
    if changed {
        // SAFETY: Plain queries. The pointer is only touched while it is over our window.
        unsafe {
            let mut pos = POINT::default();
            if GetCursorPos(&mut pos).is_ok() {
                let over = WindowFromPoint(pos);
                if over.0 as isize == WAKE_HWND.load(Ordering::Relaxed) && !over.is_invalid() {
                    let hit = SendMessageW(over, WM_NCHITTEST, None, LPARAM(pack(pos.x, pos.y)));
                    if hit.0 as u32 == HTCLIENT {
                        SetCursor(cursor);
                    }
                }
            }
        }
    }
}

fn pack(x: i32, y: i32) -> isize {
    ((y as u16 as u32) << 16 | (x as u16 as u32)) as isize
}

static WAKE_HWND: AtomicIsize = AtomicIsize::new(0);
static WAKE_PENDING: AtomicBool = AtomicBool::new(false);

/// Ask for a redraw. Callable from any thread.
pub fn wake() {
    let hwnd = WAKE_HWND.load(Ordering::Relaxed);
    if hwnd != 0 && !WAKE_PENDING.swap(true, Ordering::AcqRel) {
        // SAFETY: Posting to a destroyed window fails harmlessly.
        unsafe {
            let _ = PostMessageW(HWND(hwnd as *mut _), WM_WAKE, WPARAM(0), LPARAM(0));
        }
    }
}

/// True for the first copy of DirectLink using this settings folder. Otherwise the running copy is
/// brought to the front.
pub fn claim_single_instance(key: &str) -> bool {
    let tag = blake3::hash(key.to_lowercase().as_bytes()).to_hex();
    // Per folder, so that a test copy with its own settings can run alongside.
    let name = HSTRING::from(format!("Local\\DirectLink-{}", &tag[..16]));
    // SAFETY: The mutex is meant to live as long as the process.
    unsafe {
        let mutex = CreateMutexW(None, false, &name);
        if mutex.is_ok() && GetLastError() != ERROR_ALREADY_EXISTS {
            return true;
        }
        if let Ok(other) = FindWindowW(CLASS, None) {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            let _ = PostMessageW(other, WM_SHOW_FROM_OTHER, WPARAM(0), LPARAM(0));
        }
    }
    false
}

pub fn system_uses_dark() -> bool {
    let (mut light, mut size) = (1u32, 4u32);
    // SAFETY: The buffer is a u32 and `size` says so.
    unsafe {
        let _ = RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut light as *mut u32).cast()),
            Some(&mut size),
        );
    }
    light == 0
}

/// Show a message box, for problems before the window exists.
pub fn fatal_message(text: &str) {
    // SAFETY: Both strings outlive the call.
    unsafe {
        MessageBoxW(None, &HSTRING::from(text), w!("DirectLink"), MB_OK | MB_ICONERROR);
    }
}

pub struct Window {
    pub hwnd: HWND,
    icon: HICON,
    hook: Option<HHOOK>,
    /// Style and position to return to when leaving full screen.
    windowed: Option<(isize, WINDOWPLACEMENT)>,
    tray: bool,
}

impl Window {
    pub fn create(live_frame: fn()) -> windows::core::Result<Self> {
        LIVE_FRAME.with(|f| *f.borrow_mut() = Some(live_frame));
        // SAFETY: Standard window creation. The class and its strings are static.
        unsafe {
            let instance = GetModuleHandleW(None)?;
            let icon = load_icon(instance, SM_CXSMICON);
            RegisterClassExW(&WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wnd_proc),
                hInstance: instance.into(),
                lpszClassName: CLASS,
                hIcon: load_icon(instance, SM_CXICON),
                hIconSm: icon,
                ..Default::default()
            });
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                CLASS,
                w!("DirectLink"),
                WS_OVERLAPPEDWINDOW,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                980,
                680,
                None,
                None,
                instance,
                None,
            )?;
            WAKE_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
            let scale = GetDpiForWindow(hwnd).max(96) as i32;
            let (w, h) = (980 * scale / 96, 680 * scale / 96);
            let _ = SetWindowPos(hwnd, None, 0, 0, w, h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
            DragAcceptFiles(hwnd, true);
            Ok(Self { hwnd, icon, hook: None, windowed: None, tray: false })
        }
    }

    pub fn client_size(&self) -> (u32, u32) {
        let mut r = RECT::default();
        // SAFETY: Live window and a valid out pointer.
        let _ = unsafe { GetClientRect(self.hwnd, &mut r) };
        (r.right.max(1) as u32, r.bottom.max(1) as u32)
    }

    pub fn scale(&self) -> f32 {
        // SAFETY: Live window.
        (unsafe { GetDpiForWindow(self.hwnd) }.max(96) as f32 / 96.0).min(4.0)
    }

    /// On screen, as opposed to hidden or minimized.
    pub fn is_visible(&self) -> bool {
        // SAFETY: Live window.
        unsafe { IsWindowVisible(self.hwnd).as_bool() && !IsIconic(self.hwnd).as_bool() }
    }

    pub fn show(&self) {
        // SAFETY: Live window.
        unsafe {
            let how = if IsIconic(self.hwnd).as_bool() { SW_RESTORE } else { SW_SHOW };
            let _ = ShowWindow(self.hwnd, how);
            let _ = SetForegroundWindow(self.hwnd);
        }
        with(|i| i.dirty = true);
    }

    pub fn hide(&self) {
        // SAFETY: Live window.
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }

    /// Match the title bar to the content.
    pub fn set_title_color(&self, dark: bool, c: egui::Color32) {
        let flag = u32::from(dark);
        let color = COLORREF(u32::from_le_bytes([c.r(), c.g(), c.b(), 0]));
        // SAFETY: Each attribute is given a 4-byte value. Older Windows versions return an error.
        unsafe {
            let flag = (&flag as *const u32).cast();
            let _ = DwmSetWindowAttribute(self.hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, flag, 4);
            let color = (&color as *const COLORREF).cast();
            let _ = DwmSetWindowAttribute(self.hwnd, DWMWA_CAPTION_COLOR, color, 4);
        }
    }

    pub fn set_title(&self, text: &str) {
        // SAFETY: Live window. The string outlives the call.
        unsafe {
            let _ = SetWindowTextW(self.hwnd, &HSTRING::from(text));
        }
    }

    pub fn is_fullscreen(&self) -> bool {
        self.windowed.is_some()
    }

    pub fn set_fullscreen(&mut self, on: bool) {
        if on == self.is_fullscreen() {
            return;
        }
        let flags = SWP_NOZORDER | SWP_FRAMECHANGED | SWP_NOOWNERZORDER;
        // SAFETY: Live window. All structures have their size set.
        unsafe {
            if let Some((style, place)) = self.windowed.take() {
                SetWindowLongPtrW(self.hwnd, GWL_STYLE, style);
                let _ = SetWindowPlacement(self.hwnd, &place);
                let _ = SetWindowPos(self.hwnd, None, 0, 0, 0, 0, flags | SWP_NOMOVE | SWP_NOSIZE);
                return;
            }
            let mut place = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let monitor = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
            if GetWindowPlacement(self.hwnd, &mut place).is_err()
                || !GetMonitorInfoW(monitor, &mut info).as_bool()
            {
                return;
            }
            let style = GetWindowLongPtrW(self.hwnd, GWL_STYLE);
            self.windowed = Some((style, place));
            SetWindowLongPtrW(self.hwnd, GWL_STYLE, style & !(WS_OVERLAPPEDWINDOW.0 as isize));
            let r = info.rcMonitor;
            let _ = SetWindowPos(self.hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, flags);
        }
    }

    /// Install the keyboard hook only while it is needed, because every key press on the PC passes
    /// through it.
    pub fn set_system_key_capture(&mut self, on: bool) {
        // SAFETY: The hook procedure lives in this module. Hooks run on this thread.
        unsafe {
            if on && self.hook.is_none() {
                self.hook = GetModuleHandleW(None)
                    .and_then(|m| SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), m, 0))
                    .ok();
            } else if !on {
                if let Some(h) = self.hook.take() {
                    let _ = UnhookWindowsHookEx(h);
                }
            }
        }
    }

    /// Reserve Ctrl+Alt+Shift+Backspace system-wide while sharing.
    pub fn set_panic_hotkey(&self, on: bool) {
        // SAFETY: Live window owned by this thread.
        unsafe {
            if on {
                let mods = MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT;
                let _ = RegisterHotKey(self.hwnd, PANIC_HOTKEY, mods, 0x08);
            } else {
                let _ = UnregisterHotKey(self.hwnd, PANIC_HOTKEY);
            }
        }
    }

    fn tray_data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            ..Default::default()
        }
    }

    pub fn set_tray(&mut self, on: bool, tip: &str) {
        let mut d = self.tray_data();
        d.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        d.uCallbackMessage = WM_TRAY;
        d.hIcon = self.icon;
        copy_wide(&mut d.szTip, tip);
        // SAFETY: `d` is fully initialized with its size set.
        unsafe {
            if !on {
                let _ = Shell_NotifyIconW(NIM_DELETE, &d);
                self.tray = false;
            } else if !self.tray || !Shell_NotifyIconW(NIM_MODIFY, &d).as_bool() {
                self.tray = Shell_NotifyIconW(NIM_ADD, &d).as_bool();
            }
        }
    }

    pub fn has_tray(&self) -> bool {
        self.tray
    }

    pub fn tray_notice(&self, title: &str, text: &str) {
        let mut d = self.tray_data();
        d.uFlags = NIF_INFO;
        copy_wide(&mut d.szInfoTitle, title);
        copy_wide(&mut d.szInfo, text);
        // SAFETY: `d` is fully initialized with its size set.
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &d);
        }
    }

    /// Ask for files to send.
    pub fn pick_files(&self) -> Vec<PathBuf> {
        choose_files(self.hwnd)
    }
}

/// Ask for files above all other windows, on the monitor with the pointer. For use on a thread
/// without windows.
pub fn pick_files_on_top() -> Vec<PathBuf> {
    let mut at = POINT::default();
    // SAFETY: The window belongs to this thread, and is destroyed after the modal dialog it owns.
    unsafe {
        let _ = GetCursorPos(&mut at);
        let ex = WS_EX_TOPMOST | WS_EX_TOOLWINDOW;
        let owner = CreateWindowExW(ex, w!("STATIC"), w!("DirectLink"), WS_POPUP, at.x, at.y, 0, 0, None, None, None, None);
        let Ok(owner) = owner else { return Vec::new() };
        let _ = SetForegroundWindow(owner);
        let files = choose_files(owner);
        let _ = DestroyWindow(owner);
        files
    }
}

fn choose_files(owner: HWND) -> Vec<PathBuf> {
    let mut buf = vec![0u16; 32 * 1024];
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: w!("All files\0*.*\0"),
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrTitle: w!("Send files"),
        Flags: OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR | OFN_ALLOWMULTISELECT,
        ..Default::default()
    };
    // SAFETY: All pointers in `dialog` outlive the modal call.
    if !unsafe { GetOpenFileNameW(&mut dialog) }.as_bool() {
        return Vec::new();
    }
    // Either one full path, or a folder followed by the chosen names.
    let parts: Vec<String> = buf
        .split(|&c| c == 0)
        .take_while(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
        .collect();
    match parts.as_slice() {
        [one] => vec![PathBuf::from(one)],
        [dir, names @ ..] => names.iter().map(|n| PathBuf::from(dir).join(n)).collect(),
        [] => Vec::new(),
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        self.set_system_key_capture(false);
        self.set_tray(false, "");
    }
}

fn copy_wide(dst: &mut [u16], text: &str) {
    let max = dst.len() - 1;
    for (d, c) in dst[..max].iter_mut().zip(text.encode_utf16()) {
        *d = c;
    }
}

/// Process all waiting window messages.
pub fn pump_messages() {
    let mut msg = MSG::default();
    // SAFETY: Standard message loop on the window's thread.
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Sleep until a message arrives or the time is up.
pub fn wait_for_message(timeout_ms: u32) {
    // SAFETY: Waits on the message queue only.
    unsafe {
        MsgWaitForMultipleObjectsEx(None, timeout_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
    }
}

/// The app icon, which `build.rs` puts into the program, at the size Windows uses for `metric`.
fn load_icon(instance: HMODULE, metric: SYSTEM_METRICS_INDEX) -> HICON {
    // SAFETY: Resource 1 is an icon group. Without it the call fails and there is no icon.
    unsafe {
        let n = GetSystemMetrics(metric);
        let icon = LoadImageW(instance, PCWSTR(1 as *const u16), IMAGE_ICON, n, n, LR_DEFAULTCOLOR);
        icon.map(|h| HICON(h.0)).unwrap_or_default()
    }
}

fn show_tray_menu(hwnd: HWND) {
    // SAFETY: The menu is created, shown and destroyed here. Live window.
    let choice = unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, TRAY_OPEN, w!("Open DirectLink"));
        let _ = AppendMenuW(menu, MF_STRING, TRAY_STOP, w!("Stop sharing this PC"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, TRAY_QUIT, w!("Quit"));
        let mut pos = POINT::default();
        let _ = GetCursorPos(&mut pos);
        // Needed for the menu to close when the user clicks elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let choice = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pos.x, pos.y, 0, hwnd, None);
        let _ = DestroyMenu(menu);
        choice.0 as usize
    };
    with(|i| {
        i.dirty = true;
        match choice {
            TRAY_OPEN => i.show = true,
            TRAY_STOP => i.stop_sharing = true,
            TRAY_QUIT => i.quit = true,
            _ => {}
        }
    });
}

fn live_frame() {
    if let Some(f) = LIVE_FRAME.with(|f| *f.borrow()) {
        f();
    }
}

/// Keys whose text arrives as WM_CHAR.
fn produces_text(vk: u32) -> bool {
    matches!(vk, 0x20 | 0x30..=0x39 | 0x41..=0x5A | 0x60..=0x6F | 0xBA..=0xC0 | 0xDB..=0xDF | 0xE2 | 0xE5 | 0xE7)
}

impl Input {
    /// Handle a key. Returns whether it is ours, in which case Windows must not act on it.
    fn key(&mut self, vk: u32, scan: u16, extended: bool, pressed: bool) -> bool {
        self.dirty = true;
        match vk {
            0x10 | 0xA0 | 0xA1 => self.modifiers.shift = pressed,
            0x11 | 0xA2 | 0xA3 => {
                self.modifiers.ctrl = pressed;
                self.modifiers.command = pressed;
            }
            0x12 | 0xA4 | 0xA5 => self.modifiers.alt = pressed,
            _ => {}
        }
        let m = self.modifiers;
        if self.route.streaming && pressed && m.ctrl && m.shift {
            if vk == 0x4D && !m.alt {
                self.toggle_toolbar = true;
                return true;
            }
            if vk == 0x46 && m.alt {
                self.toggle_fullscreen = true;
                return true;
            }
        }
        // The hook reports Right Shift as extended, unlike window messages.
        let hid = scancode_to_hid(scan, extended && scan != 0x36);
        let was_remote = hid.is_some_and(|h| self.remote_keys.contains(&h));
        if self.route.streaming && (!self.route.ui_keyboard || (was_remote && !pressed)) {
            let Some(hid) = hid else { return true };
            // With this PC's layout, typed text is sent as text. Ctrl+Alt is AltGr, which also
            // makes characters.
            let as_text = self.route.keyboard == ImePipelineMode::ClientComposedUnicode
                && produces_text(vk)
                && m.ctrl == m.alt;
            if pressed && as_text && !was_remote {
                return true;
            }
            if pressed {
                self.remote_keys.insert(hid);
            } else if !self.remote_keys.remove(&hid) {
                return true;
            }
            self.remote.push(InputEvent::HidKey { usage_id: hid, pressed, modifiers: 0 });
            return true;
        }
        if let Some(key) = egui_key(vk) {
            self.egui.push(Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: m,
            });
        }
        false
    }

    fn character(&mut self, unit: u16) {
        let text = match unit {
            0xD800..=0xDBFF => {
                self.high_surrogate = unit;
                return;
            }
            0xDC00..=0xDFFF => String::from_utf16(&[self.high_surrogate, unit]),
            _ => String::from_utf16(&[unit]),
        };
        let Ok(text) = text else { return };
        if text.chars().any(char::is_control) {
            return;
        }
        self.dirty = true;
        if self.route.streaming && !self.route.ui_keyboard {
            if self.route.keyboard == ImePipelineMode::ClientComposedUnicode {
                self.remote.push(InputEvent::UnicodeText(text));
            }
        } else {
            self.egui.push(Event::Text(text));
        }
    }

    fn pointer_moved(&mut self, x: f32, y: f32) {
        self.dirty = true;
        self.egui.push(Event::PointerMoved(self.to_points(x, y)));
        // A drag that began on the remote screen continues over the toolbar.
        if self.route.streaming && (!self.route.ui_pointer || self.remote_buttons != 0) {
            let (vx, vy, vw, vh) = self.route.video;
            self.remote.push(InputEvent::MouseMoveAbs {
                monitor_id: self.route.monitor,
                norm_x: ((x - vx) / vw.max(1.0)).clamp(0.0, 1.0),
                norm_y: ((y - vy) / vh.max(1.0)).clamp(0.0, 1.0),
            });
        }
    }

    fn to_points(&self, x: f32, y: f32) -> Pos2 {
        Pos2::new(x / self.route.scale, y / self.route.scale)
    }

    fn mouse_button(&mut self, button: u8, pressed: bool, pos: Pos2) {
        self.dirty = true;
        let bit = 1u8 << button;
        if pressed {
            self.buttons_down |= bit;
        } else {
            self.buttons_down &= !bit;
        }
        let was_remote = self.remote_buttons & bit != 0;
        if self.route.streaming && ((pressed && !self.route.ui_pointer) || (!pressed && was_remote)) {
            if pressed {
                self.remote_buttons |= bit;
            } else {
                self.remote_buttons &= !bit;
            }
            self.remote.push(InputEvent::MouseButton { button, pressed });
        }
        self.egui.push(Event::PointerButton {
            pos,
            button: [
                PointerButton::Primary,
                PointerButton::Secondary,
                PointerButton::Middle,
                PointerButton::Extra1,
                PointerButton::Extra2,
            ][usize::from(button)],
            pressed,
            modifiers: self.modifiers,
        });
    }

    fn lost_focus(&mut self) {
        self.dirty = true;
        self.release_remote = true;
        self.remote.clear();
        self.remote_keys.clear();
        self.remote_buttons = 0;
        self.modifiers = Modifiers::NONE;
        self.egui.push(Event::WindowFocused(false));
    }
}

/// Catches the shortcuts that Windows would act on before the window sees them.
unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: For HC_ACTION, `lparam` points to a KBDLLHOOKSTRUCT.
        let k = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let pressed = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
        let injected = k.flags.contains(LLKHF_INJECTED);
        let handled = !injected
            && with(|i| {
                if !i.route.system_keys || i.route.ui_keyboard {
                    return false;
                }
                let alt = k.flags.contains(LLKHF_ALTDOWN);
                let system = matches!(k.vkCode, 0x5B | 0x5C)
                    || (alt && matches!(k.vkCode, 0x09 | 0x1B))
                    || (i.modifiers.ctrl && k.vkCode == 0x1B);
                let extended = k.flags.contains(LLKHF_EXTENDED);
                system && i.key(k.vkCode, k.scanCode as u16, extended, pressed)
            });
        if handled {
            return LRESULT(1);
        }
    }
    // SAFETY: Passes the unchanged arguments on.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let low = (lparam.0 & 0xFFFF) as i16;
    let high = ((lparam.0 >> 16) & 0xFFFF) as i16;
    let wheel = (wparam.0 >> 16) as u16 as i16;
    // SAFETY: Each message is read as documented, on the thread that owns the window.
    unsafe {
        match msg {
            WM_WAKE => {
                WAKE_PENDING.store(false, Ordering::Release);
                with(|i| i.dirty = true);
                return LRESULT(0);
            }
            WM_SIZE => {
                if wparam.0 as u32 != SIZE_MINIMIZED {
                    let size = (low as u16 as u32, high as u16 as u32);
                    with(|i| {
                        i.resized = Some(size);
                        i.dirty = true;
                    });
                    live_frame();
                }
                return LRESULT(0);
            }
            WM_ENTERSIZEMOVE => {
                SetTimer(hwnd, LIVE_TIMER, 15, None);
            }
            WM_EXITSIZEMOVE => {
                let _ = KillTimer(hwnd, LIVE_TIMER);
            }
            WM_TIMER if wparam.0 == LIVE_TIMER => {
                live_frame();
                return LRESULT(0);
            }
            WM_PAINT => with(|i| i.dirty = true),
            WM_ERASEBKGND => return LRESULT(1),
            WM_DPICHANGED => {
                let r = &*(lparam.0 as *const RECT);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                return LRESULT(0);
            }
            WM_GETMINMAXINFO => {
                let scale = GetDpiForWindow(hwnd).max(96) as i32;
                let info = &mut *(lparam.0 as *mut MINMAXINFO);
                info.ptMinTrackSize = POINT { x: 720 * scale / 96, y: 480 * scale / 96 };
                return LRESULT(0);
            }
            WM_SETTINGCHANGE => with(|i| {
                i.theme_changed = true;
                i.dirty = true;
            }),
            WM_SETCURSOR if low as u16 as u32 == HTCLIENT => {
                SetCursor(with(|i| i.cursor));
                return LRESULT(1);
            }
            WM_MOUSEMOVE => {
                let track = with(|i| {
                    i.pointer_moved(f32::from(low), f32::from(high));
                    !std::mem::replace(&mut i.tracking_leave, true)
                });
                if track {
                    let _ = TrackMouseEvent(&mut TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    });
                }
                return LRESULT(0);
            }
            WM_MOUSELEAVE => {
                with(|i| {
                    i.tracking_leave = false;
                    i.egui.push(Event::PointerGone);
                    i.dirty = true;
                });
                return LRESULT(0);
            }
            WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
            | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
                let pressed =
                    matches!(msg, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN);
                let button = match msg {
                    WM_LBUTTONDOWN | WM_LBUTTONUP => 0,
                    WM_RBUTTONDOWN | WM_RBUTTONUP => 1,
                    WM_MBUTTONDOWN | WM_MBUTTONUP => 2,
                    _ => 2 + (wheel as u8).clamp(1, 2),
                };
                let any_down = with(|i| {
                    let pos = i.to_points(f32::from(low), f32::from(high));
                    i.mouse_button(button, pressed, pos);
                    i.buttons_down != 0
                });
                // Keeps a drag going when the pointer leaves the window.
                if pressed {
                    SetCapture(hwnd);
                } else if !any_down {
                    let _ = ReleaseCapture();
                }
                return LRESULT(0);
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                with(|i| {
                    i.dirty = true;
                    let horizontal = msg == WM_MOUSEHWHEEL;
                    if i.route.streaming && !i.route.ui_pointer {
                        let (dx, dy) = if horizontal { (wheel, 0) } else { (0, wheel) };
                        i.remote.push(InputEvent::MouseWheel { dx, dy });
                    } else {
                        let points = f32::from(wheel) * 0.5;
                        let modifiers = i.modifiers;
                        i.egui.push(Event::MouseWheel {
                            unit: MouseWheelUnit::Point,
                            delta: if horizontal { Vec2::new(-points, 0.0) } else { Vec2::new(0.0, points) },
                            modifiers,
                        });
                    }
                });
                return LRESULT(0);
            }
            WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
                let pressed = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
                let vk = wparam.0 as u32;
                let mut scan = ((lparam.0 >> 16) & 0xFF) as u16;
                if scan == 0 {
                    scan = MapVirtualKeyW(vk, MAPVK_VK_TO_VSC) as u16; // on-screen keyboards
                }
                let extended = lparam.0 & (1 << 24) != 0;
                let ours = with(|i| i.key(vk, scan, extended, pressed));
                // Otherwise Alt would open the window menu and Alt+F4 would close this window.
                if ours {
                    return LRESULT(0);
                }
            }
            WM_CHAR => {
                with(|i| i.character(wparam.0 as u16));
                return LRESULT(0);
            }
            WM_SYSCHAR if with(|i| i.route.streaming) => {
                return LRESULT(0);
            }
            WM_KILLFOCUS => {
                with(Input::lost_focus);
                return LRESULT(0);
            }
            WM_SETFOCUS => {
                with(|i| {
                    i.egui.push(Event::WindowFocused(true));
                    i.dirty = true;
                });
                return LRESULT(0);
            }
            WM_DROPFILES => {
                let drop = HDROP(wparam.0 as _);
                let mut files = Vec::new();
                for n in 0..DragQueryFileW(drop, u32::MAX, None) {
                    let mut buf = vec![0u16; DragQueryFileW(drop, n, None) as usize + 1];
                    let len = DragQueryFileW(drop, n, Some(&mut buf)) as usize;
                    files.push(PathBuf::from(String::from_utf16_lossy(&buf[..len])));
                }
                DragFinish(drop);
                with(|i| {
                    i.dropped.extend(files);
                    i.dirty = true;
                });
                return LRESULT(0);
            }
            WM_HOTKEY if wparam.0 as i32 == PANIC_HOTKEY => {
                with(|i| {
                    i.panic = true;
                    i.dirty = true;
                });
                return LRESULT(0);
            }
            WM_TRAY => {
                match lparam.0 as u32 {
                    WM_LBUTTONUP => with(|i| {
                        i.show = true;
                        i.dirty = true;
                    }),
                    WM_RBUTTONUP => show_tray_menu(hwnd),
                    _ => {}
                }
                return LRESULT(0);
            }
            WM_SHOW_FROM_OTHER => {
                with(|i| {
                    i.show = true;
                    i.dirty = true;
                });
                return LRESULT(0);
            }
            WM_CLOSE => {
                with(|i| {
                    i.close = true;
                    i.dirty = true;
                });
                return LRESULT(0);
            }
            WM_DESTROY => {
                with(|i| {
                    i.quit = true;
                    i.dirty = true;
                });
                return LRESULT(0);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

fn egui_key(vk: u32) -> Option<Key> {
    Some(match vk {
        0x08 => Key::Backspace,
        0x09 => Key::Tab,
        0x0D => Key::Enter,
        0x1B => Key::Escape,
        0x20 => Key::Space,
        0x23 => Key::End,
        0x24 => Key::Home,
        0x25 => Key::ArrowLeft,
        0x26 => Key::ArrowUp,
        0x27 => Key::ArrowRight,
        0x28 => Key::ArrowDown,
        0x2E => Key::Delete,
        0x41 => Key::A,
        0x43 => Key::C,
        0x56 => Key::V,
        0x58 => Key::X,
        0x59 => Key::Y,
        0x5A => Key::Z,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(keyboard: ImePipelineMode) {
        set_route(Route {
            streaming: true,
            ui_pointer: false,
            ui_keyboard: false,
            system_keys: false,
            keyboard,
            monitor: 2,
            video: (100.0, 0.0, 200.0, 100.0),
            scale: 2.0,
        });
    }

    fn remote() -> Vec<InputEvent> {
        let mut out = Vec::new();
        take_input(|i| out = i.remote.clone());
        out
    }

    #[test]
    fn releases_follow_the_press_to_the_remote_pc() {
        stream(ImePipelineMode::HostHardwareScancode);
        with(|i| {
            i.mouse_button(0, true, Pos2::ZERO);
            i.key(0x41, 0x1E, false, true);
            // The pointer reaches the toolbar and a text field takes the keyboard.
            i.route.ui_pointer = true;
            i.route.ui_keyboard = true;
            i.mouse_button(0, false, Pos2::ZERO);
            i.key(0x41, 0x1E, false, false);
            i.mouse_button(0, true, Pos2::ZERO);
        });
        assert_eq!(
            remote(),
            [
                InputEvent::MouseButton { button: 0, pressed: true },
                InputEvent::HidKey { usage_id: 4, pressed: true, modifiers: 0 },
                InputEvent::MouseButton { button: 0, pressed: false },
                InputEvent::HidKey { usage_id: 4, pressed: false, modifiers: 0 },
            ]
        );
    }

    #[test]
    fn local_layout_sends_text_but_keeps_shortcuts_and_editing_keys() {
        stream(ImePipelineMode::ClientComposedUnicode);
        with(|i| {
            i.key(0x41, 0x1E, false, true);
            i.character('ক' as u16);
            i.key(0x41, 0x1E, false, false);
            i.key(0x08, 0x0E, false, true);
            i.key(0x08, 0x0E, false, false);
            i.key(0x11, 0x1D, false, true);
            i.key(0x43, 0x2E, false, true);
        });
        let hid = |usage_id, pressed| InputEvent::HidKey { usage_id, pressed, modifiers: 0 };
        assert_eq!(
            remote(),
            [
                InputEvent::UnicodeText("ক".into()),
                hid(0x2A, true),
                hid(0x2A, false),
                hid(0xE0, true),
                hid(0x06, true),
            ]
        );
    }

    #[test]
    fn pointer_maps_to_the_picture() {
        stream(ImePipelineMode::HostHardwareScancode);
        with(|i| i.pointer_moved(150.0, 50.0));
        assert_eq!(
            remote(),
            [InputEvent::MouseMoveAbs { monitor_id: 2, norm_x: 0.25, norm_y: 0.5 }]
        );
    }
}
