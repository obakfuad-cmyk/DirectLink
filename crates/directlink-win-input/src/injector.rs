use std::collections::BTreeSet;

use directlink_core::{CoreError, DisplayTopology, InputInjector, InputPipelineStatus};
use directlink_proto::InputEvent;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    VIRTUAL_KEY,
};

use crate::scancode::{hid_modifier_bit, hid_to_scancode, HID_KEY_PAUSE};
use crate::vhf_client::{DlvhfGamepadReport, DlvhfKeyboardReport, DlvhfMouseReport, VhfClient};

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
