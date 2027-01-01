use std::collections::{BTreeSet, HashMap};

use directlink_core::{CoreError, DisplayTopology, InputInjector, InputPipelineStatus};
use directlink_proto::{Capabilities, InputEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    VIRTUAL_KEY,
};

use crate::scancode::{
    hid_modifier_bit, hid_to_scancode, HID_KEY_BACKSPACE, HID_KEY_PAUSE, MOD_LALT, MOD_LCTRL, MOD_LSHIFT,
    MOD_RALT, MOD_RCTRL, MOD_RSHIFT,
};
use crate::vhf_client::{
    DlvhfGamepadReport, DlvhfKeyboardReport, DlvhfMouseReport, VhfClient, DLVHF_WATCHDOG_TIMEOUT_MS,
};

/// Which of the two Avro-safe keyboard injection pipelines handles an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyboardDispatchRoute {
    /// Pipeline 1: USB HID scancode -> KMDF VHF driver (no `LLKHF_INJECTED` -> native Avro).
    Pipeline1VhfHardware,
    /// Pipeline 1 fallback: `SendInput(KEYEVENTF_SCANCODE)` when VHF driver is absent.
    Pipeline1SendInputFallback,
    /// Pipeline 2: `SendInput(KEYEVENTF_UNICODE)` (intentionally sets `LLKHF_INJECTED` so Host Avro skips).
    Pipeline2DirectUnicode,
}

/// Pure classifier proving Pipeline 1 vs Pipeline 2 routing rules.
pub fn classify_keyboard_route(
    event: &InputEvent,
    vhf_available: bool,
) -> Option<KeyboardDispatchRoute> {
    match event {
        InputEvent::HidKey { .. } => Some(if vhf_available {
            KeyboardDispatchRoute::Pipeline1VhfHardware
        } else {
            KeyboardDispatchRoute::Pipeline1SendInputFallback
        }),
        InputEvent::UnicodeText(_) => Some(KeyboardDispatchRoute::Pipeline2DirectUnicode),
        _ => None,
    }
}

/// Detect the Global Host Panic Hotkey (`Ctrl+Alt+Shift+Backspace`).
pub fn is_panic_hotkey(modifiers: u8, usage_id: u8, pressed: bool) -> bool {
    let ctrl = (modifiers & (MOD_LCTRL | MOD_RCTRL)) != 0;
    let alt = (modifiers & (MOD_LALT | MOD_RALT)) != 0;
    let shift = (modifiers & (MOD_LSHIFT | MOD_RSHIFT)) != 0;
    pressed && ctrl && alt && shift && usage_id == HID_KEY_BACKSPACE
}

/// Windows Dual-Pipeline Host Input Injector.
///
/// Auto-detects `\\.\DirectLinkVhf` at startup and falls back gracefully to `SendInput`.
pub struct WindowsInputInjector {
    vhf: VhfClient,
    topology: Option<DisplayTopology>,
    held_hid_keys: BTreeSet<u8>,
    held_modifiers: u8,
    held_mouse_buttons: u8,
    dry_run: bool,
}

impl WindowsInputInjector {
    pub fn new(topology: Option<DisplayTopology>) -> Self {
        Self {
            vhf: VhfClient::try_open(),
            topology,
            held_hid_keys: BTreeSet::new(),
            held_modifiers: 0,
            held_mouse_buttons: 0,
            dry_run: false,
        }
    }

    /// Create a dry-run injector for automated unit/integration testing without OS input side effects.
    pub fn new_dry_run(topology: Option<DisplayTopology>) -> Self {
        Self {
            vhf: VhfClient::disconnected(),
            topology,
            held_hid_keys: BTreeSet::new(),
            held_modifiers: 0,
            held_mouse_buttons: 0,
            dry_run: true,
        }
    }

    pub fn set_topology(&mut self, topology: DisplayTopology) {
        self.topology = Some(topology);
    }

    pub fn held_key_count(&self) -> usize {
        self.held_hid_keys.len()
    }

    /// Keys and mouse buttons currently held on behalf of the peer.
    pub fn held_input_count(&self) -> usize {
        self.held_hid_keys.len() + self.held_mouse_buttons.count_ones() as usize
    }

    fn build_kbd_report(&self) -> DlvhfKeyboardReport {
        let mut r = DlvhfKeyboardReport {
            report_id: 1,
            modifiers: self.held_modifiers,
            ..Default::default()
        };
        for (i, &hid) in self.held_hid_keys.iter().enumerate() {
            if i < 6 {
                r.boot_keys[i] = hid;
            }
            if hid < 128 {
                r.nkro_bitmap[(hid / 8) as usize] |= 1 << (hid % 8);
            }
        }
        r
    }

    fn send_unicode_string(&self, text: &str) {
        if self.dry_run {
            return;
        }
        let mut inputs = Vec::with_capacity(text.len() * 2);
        for code_unit in text.encode_utf16() {
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: code_unit,
                        dwFlags: KEYEVENTF_UNICODE,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: code_unit,
                        dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        if !inputs.is_empty() {
            // SAFETY: Valid slice of initialized INPUT structs passed to SendInput.
            unsafe {
                let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
            }
        }
    }

    fn send_scancode_fallback(&self, hid: u8, pressed: bool) {
        if self.dry_run {
            return;
        }
        // Pause has no single-scancode form, so it goes by virtual key.
        let (vk, scan, extended) = match hid {
            HID_KEY_PAUSE => (VIRTUAL_KEY(0x13), 0, false),
            _ => match hid_to_scancode(hid) {
                Some((scan, extended)) => (VIRTUAL_KEY(0), scan, extended),
                None => return,
            },
        };
        let mut flags = if vk.0 == 0 { KEYEVENTF_SCANCODE } else { Default::default() };
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !pressed {
            flags |= KEYEVENTF_KEYUP;
        }
        let inp = [INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }];
        // SAFETY: Valid single INPUT struct passed to SendInput.
        unsafe {
            let _ = SendInput(&inp, std::mem::size_of::<INPUT>() as i32);
        }
    }
}

impl InputInjector for WindowsInputInjector {
    fn pipeline_status(&self) -> InputPipelineStatus {
        self.vhf.status()
    }

    fn inject_event(&mut self, event: &InputEvent) -> Result<(), CoreError> {
        match event {
            InputEvent::HidKey {
                usage_id,
                pressed,
                modifiers,
            } => {
                // Modifier keys arrive as their own key events, which is what tracks them. The
                // field only adds to that, for peers that describe a chord in a single event.
                let chord = *modifiers;
                if let Some(bit) = hid_modifier_bit(*usage_id) {
                    if *pressed {
                        self.held_modifiers |= bit;
                    } else {
                        self.held_modifiers &= !bit;
                    }
                }
                if *pressed {
                    self.held_hid_keys.insert(*usage_id);
                } else {
                    self.held_hid_keys.remove(usage_id);
                }

                if self.vhf.is_connected() && !self.dry_run {
                    let mut report = self.build_kbd_report();
                    report.modifiers |= chord;
                    let _ = self.vhf.submit_keyboard(&report);
                } else {
                    self.send_scancode_fallback(*usage_id, *pressed);
                }
            }
            InputEvent::UnicodeText(text) => {
                // Pipeline 2: ALWAYS inject via SendInput(KEYEVENTF_UNICODE) so Host Avro skips.
                self.send_unicode_string(text);
            }
            InputEvent::MouseMoveAbs {
                monitor_id,
                norm_x,
                norm_y,
            } => {
                if self.dry_run {
                    return Ok(());
                }
                let mapped = self.topology.as_ref().and_then(|t| {
                    // SAFETY: Standard Win32 virtual screen bounds query.
                    let (v_left, v_top, v_w, v_h) = unsafe {
                        use windows::Win32::UI::WindowsAndMessaging::{
                            GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
                            SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
                        };
                        (
                            GetSystemMetrics(SM_XVIRTUALSCREEN),
                            GetSystemMetrics(SM_YVIRTUALSCREEN),
                            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1) as u32,
                            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1) as u32,
                        )
                    };
                    t.normalized_to_sendinput_abs_with_bounds(
                        *monitor_id,
                        *norm_x,
                        *norm_y,
                        v_left,
                        v_top,
                        v_w,
                        v_h,
                    )
                });
                let (ax, ay, flags) = match mapped {
                    Some((x, y)) => (
                        x,
                        y,
                        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    ),
                    // Safe fallback: omit MOUSEEVENTF_VIRTUALDESK so coords stay on primary monitor
                    // instead of stretching across all 3 monitors!
                    None => (
                        (norm_x.clamp(0.0, 1.0) * 65535.0).round() as i32,
                        (norm_y.clamp(0.0, 1.0) * 65535.0).round() as i32,
                        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
                    ),
                };
                let inp = [INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: ax,
                            dy: ay,
                            dwFlags: flags,
                            ..Default::default()
                        },
                    },
                }];
                // SAFETY: Valid INPUT struct.
                unsafe {
                    let _ = SendInput(&inp, std::mem::size_of::<INPUT>() as i32);
                }
            }
            InputEvent::MouseMoveRel { dx, dy } => {
                if self.vhf.is_connected() && !self.dry_run {
                    let r = DlvhfMouseReport {
                        report_id: 2,
                        buttons: self.held_mouse_buttons,
                        is_absolute: 0,
                        x: (*dx).clamp(-32767, 32767) as i16,
                        y: (*dy).clamp(-32767, 32767) as i16,
                        wheel: 0,
                        hwheel: 0,
                    };
                    let _ = self.vhf.submit_mouse(&r);
                } else if !self.dry_run {
                    let inp = [INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dx: *dx,
                                dy: *dy,
                                dwFlags: MOUSEEVENTF_MOVE,
                                ..Default::default()
                            },
                        },
                    }];
                    // SAFETY: Valid INPUT struct.
                    unsafe {
                        let _ = SendInput(&inp, std::mem::size_of::<INPUT>() as i32);
                    }
                }
            }
            InputEvent::MouseButton { button, pressed } => {
                let bit = 1u8 << (*button).min(4);
                if *pressed {
                    self.held_mouse_buttons |= bit;
                } else {
                    self.held_mouse_buttons &= !bit;
                }
                if !self.dry_run {
                    let (dw_flags, mouse_data) = match (*button, *pressed) {
                        (0, true) => (MOUSEEVENTF_LEFTDOWN, 0u32),
                        (0, false) => (MOUSEEVENTF_LEFTUP, 0u32),
                        (1, true) => (MOUSEEVENTF_RIGHTDOWN, 0u32),
                        (1, false) => (MOUSEEVENTF_RIGHTUP, 0u32),
                        (2, true) => (MOUSEEVENTF_MIDDLEDOWN, 0u32),
                        (2, false) => (MOUSEEVENTF_MIDDLEUP, 0u32),
                        (3, true) => (MOUSEEVENTF_XDOWN, 1u32),
                        (3, false) => (MOUSEEVENTF_XUP, 1u32),
                        (4, true) => (MOUSEEVENTF_XDOWN, 2u32),
                        _ => (MOUSEEVENTF_XUP, 2u32),
                    };
                    let inp = [INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                mouseData: mouse_data,
                                dwFlags: dw_flags,
                                ..Default::default()
                            },
                        },
                    }];
                    // SAFETY: Valid INPUT struct.
                    unsafe {
                        let _ = SendInput(&inp, std::mem::size_of::<INPUT>() as i32);
                    }
                }
            }
            InputEvent::MouseWheel { dx, dy } => {
                if !self.dry_run {
                    if *dy != 0 {
                        let inp = [INPUT {
                            r#type: INPUT_MOUSE,
                            Anonymous: INPUT_0 {
                                mi: MOUSEINPUT {
                                    mouseData: *dy as i32 as u32,
                                    dwFlags: MOUSEEVENTF_WHEEL,
                                    ..Default::default()
                                },
                            },
                        }];
                        // SAFETY: Valid INPUT struct.
                        unsafe {
                            let _ = SendInput(&inp, std::mem::size_of::<INPUT>() as i32);
                        }
                    }
                    if *dx != 0 {
                        let inp = [INPUT {
                            r#type: INPUT_MOUSE,
                            Anonymous: INPUT_0 {
                                mi: MOUSEINPUT {
                                    mouseData: *dx as i32 as u32,
                                    dwFlags: MOUSEEVENTF_HWHEEL,
                                    ..Default::default()
                                },
                            },
                        }];
                        // SAFETY: Valid INPUT struct.
                        unsafe {
                            let _ = SendInput(&inp, std::mem::size_of::<INPUT>() as i32);
                        }
                    }
                }
            }
            InputEvent::GamepadState {
                slot,
                buttons,
                left_trigger,
                right_trigger,
                thumb_lx,
                thumb_ly,
                thumb_rx,
                thumb_ry,
            } => {
                if self.vhf.is_connected() && !self.dry_run {
                    let r = DlvhfGamepadReport {
                        report_id: 3,
                        slot: *slot,
                        buttons: *buttons,
                        left_trigger: *left_trigger,
                        right_trigger: *right_trigger,
                        thumb_lx: *thumb_lx,
                        thumb_ly: *thumb_ly,
                        thumb_rx: *thumb_rx,
                        thumb_ry: *thumb_ry,
                    };
                    let _ = self.vhf.submit_gamepad(&r);
                }
            }
            InputEvent::GamepadRumble { .. }
            | InputEvent::Stylus { .. }
            | InputEvent::CursorModeSwitch { .. } => {}
        }
        Ok(())
    }

    fn release_all(&mut self) -> Result<(), CoreError> {
        let keys: Vec<u8> = self.held_hid_keys.iter().copied().collect();
        self.held_hid_keys.clear();
        self.held_modifiers = 0;
        for button in 0..5u8 {
            if self.held_mouse_buttons & (1 << button) != 0 {
                self.inject_event(&InputEvent::MouseButton {
                    button,
                    pressed: false,
                })?;
            }
        }
        if self.vhf.is_connected() && !self.dry_run {
            let _ = self.vhf.release_all();
        } else {
            for k in keys {
                self.send_scancode_fallback(k, false);
            }
        }
        Ok(())
    }
}

/// Per-peer permission & deadman watchdog state inside `CoopInputRouter`.
struct PeerInputSession {
    capabilities: Capabilities,
    assigned_gamepad_slot: u8,
    last_event_ms: u64,
}

/// Host-side multi-peer Co-Op input router enforcing `Capabilities`, isolated gamepad slots,
/// 500 ms stuck-key deadman watchdog, and the Global Host Panic Hotkey (`Ctrl+Alt+Shift+Backspace`).
pub struct CoopInputRouter<I: InputInjector> {
    injector: I,
    peers: HashMap<u64, PeerInputSession>,
    panic_triggered: bool,
}

impl<I: InputInjector> CoopInputRouter<I> {
    pub fn new(injector: I) -> Self {
        Self {
            injector,
            peers: HashMap::new(),
            panic_triggered: false,
        }
    }

    pub fn injector(&self) -> &I {
        &self.injector
    }

    pub fn injector_mut(&mut self) -> &mut I {
        &mut self.injector
    }

    pub fn register_peer(&mut self, peer_id: u64, capabilities: Capabilities, assigned_gamepad_slot: u8) {
        self.peers.insert(
            peer_id,
            PeerInputSession {
                capabilities,
                assigned_gamepad_slot: assigned_gamepad_slot.min(7),
                last_event_ms: 0,
            },
        );
    }

    /// Change what a peer may do, effective immediately. Anything it holds is released, so taking
    /// the keyboard away cannot leave a key down.
    pub fn set_capabilities(&mut self, peer_id: u64, caps: Capabilities) -> Result<(), CoreError> {
        if let Some(p) = self.peers.get_mut(&peer_id) {
            if p.capabilities != caps {
                p.capabilities = caps;
                return self.injector.release_all();
            }
        }
        Ok(())
    }

    /// Note that a peer is alive without dispatching anything, which holds off the watchdog.
    pub fn touch(&mut self, peer_id: u64, now_ms: u64) {
        if let Some(p) = self.peers.get_mut(&peer_id) {
            p.last_event_ms = now_ms;
        }
    }

    /// Release everything held, for when a session ends.
    pub fn release_all(&mut self) -> Result<(), CoreError> {
        self.injector.release_all()
    }

    pub fn panic_triggered(&self) -> bool {
        self.panic_triggered
    }

    /// Trigger emergency panic revoke (`Ctrl+Alt+Shift+Backspace`): release all inputs and clear peers.
    pub fn trigger_panic(&mut self) -> Result<(), CoreError> {
        self.panic_triggered = true;
        self.peers.clear();
        self.injector.release_all()
    }

    /// Dispatch a peer input event ONLY if granted by that peer's Host-owned `Capabilities`.
    pub fn dispatch(&mut self, peer_id: u64, now_ms: u64, event: &InputEvent) -> Result<bool, CoreError> {
        let Some(session) = self.peers.get_mut(&peer_id) else {
            return Ok(false);
        };

        if let InputEvent::HidKey {
            usage_id,
            pressed,
            modifiers,
        } = event
        {
            if is_panic_hotkey(*modifiers, *usage_id, *pressed) {
                self.trigger_panic()?;
                return Ok(false);
            }
        }

        let required = match event {
            InputEvent::HidKey { .. } => Capabilities::KEYBOARD_SCANCODE,
            InputEvent::UnicodeText(_) => Capabilities::KEYBOARD_UNICODE,
            InputEvent::MouseMoveAbs { .. }
            | InputEvent::MouseMoveRel { .. }
            | InputEvent::MouseButton { .. }
            | InputEvent::MouseWheel { .. } => Capabilities::MOUSE,
            InputEvent::GamepadState { .. } => Capabilities::GAMEPAD,
            InputEvent::Stylus { .. } => Capabilities::STYLUS,
            InputEvent::GamepadRumble { .. } | InputEvent::CursorModeSwitch { .. } => {
                return Ok(false);
            }
        };

        if !session.capabilities.contains(required) {
            return Ok(false);
        }

        session.last_event_ms = now_ms;

        // Isolate co-op guest gamepad writes strictly to the Host-assigned slot.
        if let InputEvent::GamepadState {
            buttons,
            left_trigger,
            right_trigger,
            thumb_lx,
            thumb_ly,
            thumb_rx,
            thumb_ry,
            ..
        } = event
        {
            let isolated = InputEvent::GamepadState {
                slot: session.assigned_gamepad_slot,
                buttons: *buttons,
                left_trigger: *left_trigger,
                right_trigger: *right_trigger,
                thumb_lx: *thumb_lx,
                thumb_ly: *thumb_ly,
                thumb_rx: *thumb_rx,
                thumb_ry: *thumb_ry,
            };
            self.injector.inject_event(&isolated)?;
            return Ok(true);
        }

        self.injector.inject_event(event)?;
        Ok(true)
    }

    /// Run the 500 ms deadman stuck-key watchdog; returns `true` if `release_all()` was fired.
    pub fn poll_watchdog(&mut self, now_ms: u64) -> Result<bool, CoreError> {
        let stale = self
            .peers
            .values()
            .any(|s| s.last_event_ms > 0 && now_ms.saturating_sub(s.last_event_ms) >= DLVHF_WATCHDOG_TIMEOUT_MS);
        if stale {
            self.injector.release_all()?;
            return Ok(true);
        }
        Ok(false)
    }
}
