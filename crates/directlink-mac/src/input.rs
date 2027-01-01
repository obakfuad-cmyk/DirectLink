//! Decides where keys, clicks and scrolling go: to the interface or to the remote PC.
//!
//! Plain logic without system calls. The window feeds it and the app takes what has collected.

use std::collections::BTreeMap;
use std::path::PathBuf;

use directlink_proto::{ImePipelineMode, InputEvent};
use egui::{Event, Key, Modifiers, MouseWheelUnit, PointerButton, Pos2, Vec2};
use winit::keyboard::KeyCode;

/// Wheel units for one point of trackpad movement. 120 is one notch of a wheel.
const WHEEL_PER_POINT: f32 = 1.5;
const WHEEL_PER_LINE: f32 = 120.0;
const HID_CAPS_LOCK: u8 = 0x39;

/// The eight modifier keys: the bit that AppKit sets while each is down, the bit for either side,
/// and its HID number.
const MODIFIERS: [(u64, u64, u8); 8] = [
    (0x0001, CONTROL, 0xE0),
    (0x2000, CONTROL, 0xE4),
    (0x0002, SHIFT, 0xE1),
    (0x0004, SHIFT, 0xE5),
    (0x0020, OPTION, 0xE2),
    (0x0040, OPTION, 0xE6),
    (0x0008, COMMAND, 0xE3),
    (0x0010, COMMAND, 0xE7),
];
const SHIFT: u64 = 1 << 17;
const CONTROL: u64 = 1 << 18;
const OPTION: u64 = 1 << 19;
const COMMAND: u64 = 1 << 20;

/// Where input goes. Set by the app after every frame.
#[derive(Debug, Clone, Copy)]
pub struct Route {
    pub streaming: bool,
    /// The pointer is over the toolbar or a dialog.
    pub ui_pointer: bool,
    /// A text field of ours has the keyboard.
    pub ui_keyboard: bool,
    pub keyboard: ImePipelineMode,
    /// The Command key acts as Ctrl on the PC, and not as the Windows key.
    pub command_is_ctrl: bool,
    pub monitor: u8,
    /// Remote picture on the window, in pixels: x, y, width, height.
    pub video: (f32, f32, f32, f32),
    pub scale: f32,
}

impl Default for Route {
    fn default() -> Self {
        Self {
            streaming: false,
            ui_pointer: true,
            ui_keyboard: true,
            keyboard: ImePipelineMode::HostHardwareScancode,
            command_is_ctrl: true,
            monitor: 0,
            video: (0.0, 0.0, 1.0, 1.0),
            scale: 1.0,
        }
    }
}

/// What happened since the app last looked.
#[derive(Debug, Default)]
pub struct Happened {
    pub egui: Vec<Event>,
    pub remote: Vec<InputEvent>,
    /// Let go of everything on the PC, before `remote` is sent.
    pub release_remote: bool,
    pub dropped: Vec<PathBuf>,
    pub toggle_toolbar: bool,
    pub toggle_fullscreen: bool,
    pub close: bool,
}

#[derive(Debug, Default)]
pub struct Input {
    pub happened: Happened,
    pub modifiers: Modifiers,
    route: Route,
    /// Modifier keys that are down, as indices into `MODIFIERS`.
    modifiers_down: [bool; 8],
    /// Keys held on the PC, with the number each was sent as. Two Mac keys can stand for one PC
    /// key, so that one is released with the last of them.
    remote_keys: BTreeMap<MacKey, u8>,
    remote_buttons: u8,
    pointer: Pos2,
    /// Scrolling too small to send yet.
    wheel: Vec2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum MacKey {
    Modifier(usize),
    Key(u8),
}

impl Input {
    pub fn take(&mut self) -> Happened {
        std::mem::take(&mut self.happened)
    }

    pub fn set_route(&mut self, route: Route) {
        if self.route.streaming && !route.streaming {
            self.remote_keys.clear();
            self.remote_buttons = 0;
        }
        self.route = route;
    }

    fn keys_go_to_pc(&self) -> bool {
        self.route.streaming && !self.route.ui_keyboard
    }

    /// The Mac's own layout makes the characters, and the PC gets finished text.
    fn types_text(&self) -> bool {
        self.route.keyboard == ImePipelineMode::ClientComposedUnicode
    }

    fn press_remote(&mut self, key: MacKey, hid: u8) {
        self.remote_keys.insert(key, hid);
        self.happened.remote.push(InputEvent::HidKey { usage_id: hid, pressed: true, modifiers: 0 });
    }

    fn release_remote(&mut self, key: MacKey) {
        if let Some(hid) = self.remote_keys.remove(&key) {
            if !self.remote_keys.values().any(|h| *h == hid) {
                self.happened.remote.push(InputEvent::HidKey { usage_id: hid, pressed: false, modifiers: 0 });
            }
        }
    }

    /// `flags` are the raw modifier flags of an AppKit event, which tell left from right.
    pub fn modifiers_changed(&mut self, flags: u64) {
        let has = |bit: u64| flags & bit != 0;
        self.modifiers = Modifiers {
            alt: has(OPTION),
            ctrl: has(CONTROL),
            shift: has(SHIFT),
            mac_cmd: has(COMMAND),
            command: has(COMMAND),
        };
        for (i, &(own, either, hid)) in MODIFIERS.iter().enumerate() {
            let sides: u64 = MODIFIERS.iter().filter(|m| m.1 == either).map(|m| m.0).sum();
            // Events made by programs may not say which side. They count as the left one.
            let down = has(either) && (has(own) || (!has(sides) && i % 2 == 0));
            if down == std::mem::replace(&mut self.modifiers_down[i], down) {
                continue;
            }
            let key = MacKey::Modifier(i);
            if !down {
                self.release_remote(key);
            } else if self.keys_go_to_pc() && !(either == OPTION && self.types_text()) {
                // Ctrl in place of the Windows key is four less.
                let as_ctrl = either == COMMAND && self.route.command_is_ctrl;
                self.press_remote(key, if as_ctrl { hid - 3 } else { hid });
            }
        }
    }

    /// Caps Lock only reports that it was switched.
    pub fn caps_lock(&mut self) {
        if self.keys_go_to_pc() && !self.types_text() {
            for pressed in [true, false] {
                self.happened.remote.push(InputEvent::HidKey { usage_id: HID_CAPS_LOCK, pressed, modifiers: 0 });
            }
        }
    }

    /// A key other than a modifier. `text` is what it types.
    pub fn key(&mut self, code: KeyCode, pressed: bool, text: Option<&str>) {
        let m = self.modifiers;
        if pressed && m.mac_cmd && m.ctrl {
            match code {
                KeyCode::KeyM if self.route.streaming => return self.happened.toggle_toolbar = true,
                KeyCode::KeyF if self.route.streaming => return self.happened.toggle_fullscreen = true,
                _ => {}
            }
        }
        let hid = key_to_hid(code);
        let held = hid.is_some_and(|h| self.remote_keys.contains_key(&MacKey::Key(h)));
        if self.keys_go_to_pc() || (held && !pressed) {
            let Some(hid) = hid else { return };
            if !pressed {
                return self.release_remote(MacKey::Key(hid));
            }
            if self.types_text() && !held && types_character(hid) && !m.mac_cmd && !m.ctrl {
                return self.text(text.unwrap_or_default());
            }
            // Option was held back in case it was for a character. Here it is part of a shortcut.
            for i in 4..6 {
                let key = MacKey::Modifier(i);
                if self.modifiers_down[i] && !self.remote_keys.contains_key(&key) {
                    self.press_remote(key, MODIFIERS[i].2);
                }
            }
            return self.press_remote(MacKey::Key(hid), hid);
        }
        if pressed && m.mac_cmd && code == KeyCode::KeyW {
            return self.happened.close = true;
        }
        if let Some(key) = egui_key(code) {
            self.happened.egui.push(Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: m });
        }
        if pressed && !m.mac_cmd && !m.ctrl {
            self.text(text.unwrap_or_default());
        }
    }

    /// Finished text, from a key or an input method.
    pub fn text(&mut self, text: &str) {
        // Function and arrow keys "type" characters from a private range.
        if text.is_empty() || text.chars().any(|c| c.is_control() || ('\u{F700}'..='\u{F8FF}').contains(&c)) {
            return;
        }
        if !self.keys_go_to_pc() {
            self.happened.egui.push(Event::Text(text.into()));
        } else if self.types_text() {
            self.happened.remote.push(InputEvent::UnicodeText(text.into()));
        }
    }

    /// `x` and `y` are in pixels from the top left.
    pub fn pointer_moved(&mut self, x: f32, y: f32) {
        self.pointer = Pos2::new(x / self.route.scale, y / self.route.scale);
        self.happened.egui.push(Event::PointerMoved(self.pointer));
        // A drag that began on the remote screen continues over the toolbar.
        if self.route.streaming && (!self.route.ui_pointer || self.remote_buttons != 0) {
            let (vx, vy, vw, vh) = self.route.video;
            self.happened.remote.push(InputEvent::MouseMoveAbs {
                monitor_id: self.route.monitor,
                norm_x: ((x - vx) / vw.max(1.0)).clamp(0.0, 1.0),
                norm_y: ((y - vy) / vh.max(1.0)).clamp(0.0, 1.0),
            });
        }
    }

    pub fn pointer_left(&mut self) {
        self.happened.egui.push(Event::PointerGone);
    }

    /// 0 left, 1 right, 2 middle, 3 back, 4 forward.
    pub fn mouse_button(&mut self, button: u8, pressed: bool) {
        let bit = 1u8 << button;
        let was_remote = self.remote_buttons & bit != 0;
        if self.route.streaming && ((pressed && !self.route.ui_pointer) || (!pressed && was_remote)) {
            self.remote_buttons ^= if pressed == was_remote { 0 } else { bit };
            self.happened.remote.push(InputEvent::MouseButton { button, pressed });
        }
        self.happened.egui.push(Event::PointerButton {
            pos: self.pointer,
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

    /// Positive `x` and `y` move the content right and down. In points, or in lines for a wheel.
    pub fn scrolled(&mut self, x: f32, y: f32, lines: bool) {
        if !self.route.streaming || self.route.ui_pointer {
            let unit = if lines { MouseWheelUnit::Line } else { MouseWheelUnit::Point };
            let modifiers = self.modifiers;
            self.happened.egui.push(Event::MouseWheel { unit, delta: Vec2::new(x, y), modifiers });
            return;
        }
        // Windows counts horizontal scrolling the other way round.
        self.wheel += Vec2::new(-x, y) * if lines { WHEEL_PER_LINE } else { WHEEL_PER_POINT };
        let whole = Vec2::new(self.wheel.x.trunc(), self.wheel.y.trunc());
        self.wheel -= whole;
        let (dx, dy) = (whole.x as i16, whole.y as i16);
        if (dx, dy) != (0, 0) {
            self.happened.remote.push(InputEvent::MouseWheel { dx, dy });
        }
    }

    pub fn focus_changed(&mut self, focused: bool) {
        if !focused {
            self.happened.release_remote = true;
            self.happened.remote.clear();
            self.remote_keys.clear();
            self.remote_buttons = 0;
            self.modifiers = Modifiers::NONE;
            self.modifiers_down = [false; 8];
            self.wheel = Vec2::ZERO;
        }
        self.happened.egui.push(Event::WindowFocused(focused));
    }
}

/// Keys that make characters: letters, digits, space, punctuation and most of the number pad.
fn types_character(hid: u8) -> bool {
    matches!(hid, 0x04..=0x27 | 0x2C..=0x38 | 0x54..=0x57 | 0x59..=0x64 | 0x67 | 0x85 | 0x87 | 0x89)
}

/// USB HID usage number (page 7) of a key's place on the keyboard.
fn key_to_hid(code: KeyCode) -> Option<u8> {
    use KeyCode::*;
    const LETTERS: [KeyCode; 26] = [
        KeyA, KeyB, KeyC, KeyD, KeyE, KeyF, KeyG, KeyH, KeyI, KeyJ, KeyK, KeyL, KeyM, KeyN, KeyO, KeyP,
        KeyQ, KeyR, KeyS, KeyT, KeyU, KeyV, KeyW, KeyX, KeyY, KeyZ,
    ];
    const DIGITS: [KeyCode; 10] =
        [Digit1, Digit2, Digit3, Digit4, Digit5, Digit6, Digit7, Digit8, Digit9, Digit0];
    const F1_TO_F12: [KeyCode; 12] = [F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12];
    const PAD: [KeyCode; 10] =
        [Numpad1, Numpad2, Numpad3, Numpad4, Numpad5, Numpad6, Numpad7, Numpad8, Numpad9, Numpad0];
    for (keys, first) in [(&LETTERS[..], 0x04u8), (&DIGITS, 0x1E), (&F1_TO_F12, 0x3A), (&PAD, 0x59)] {
        if let Some(i) = keys.iter().position(|k| *k == code) {
            return Some(first + i as u8);
        }
    }
    Some(match code {
        Enter => 0x28,
        Escape => 0x29,
        Backspace => 0x2A,
        Tab => 0x2B,
        Space => 0x2C,
        Minus => 0x2D,
        Equal => 0x2E,
        BracketLeft => 0x2F,
        BracketRight => 0x30,
        Backslash => 0x31,
        Semicolon => 0x33,
        Quote => 0x34,
        Backquote => 0x35,
        Comma => 0x36,
        Period => 0x37,
        Slash => 0x38,
        // The places of Print Screen, Scroll Lock and Pause on a PC keyboard.
        F13 => 0x46,
        F14 => 0x47,
        F15 => 0x48,
        Insert | Help => 0x49,
        Home => 0x4A,
        PageUp => 0x4B,
        Delete => 0x4C,
        End => 0x4D,
        PageDown => 0x4E,
        ArrowRight => 0x4F,
        ArrowLeft => 0x50,
        ArrowDown => 0x51,
        ArrowUp => 0x52,
        NumLock => 0x53,
        NumpadDivide => 0x54,
        NumpadMultiply => 0x55,
        NumpadSubtract => 0x56,
        NumpadAdd => 0x57,
        NumpadEnter => 0x58,
        NumpadDecimal => 0x63,
        IntlBackslash => 0x64,
        ContextMenu => 0x65,
        _ => return None,
    })
}

fn egui_key(code: KeyCode) -> Option<Key> {
    Some(match code {
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Tab => Key::Tab,
        KeyCode::Enter | KeyCode::NumpadEnter => Key::Enter,
        KeyCode::Escape => Key::Escape,
        KeyCode::Space => Key::Space,
        KeyCode::End => Key::End,
        KeyCode::Home => Key::Home,
        KeyCode::ArrowLeft => Key::ArrowLeft,
        KeyCode::ArrowUp => Key::ArrowUp,
        KeyCode::ArrowRight => Key::ArrowRight,
        KeyCode::ArrowDown => Key::ArrowDown,
        KeyCode::Delete => Key::Delete,
        KeyCode::KeyA => Key::A,
        KeyCode::KeyC => Key::C,
        KeyCode::KeyV => Key::V,
        KeyCode::KeyX => Key::X,
        KeyCode::KeyY => Key::Y,
        KeyCode::KeyZ => Key::Z,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEFT_COMMAND: u64 = COMMAND | 0x8;
    const LEFT_CONTROL: u64 = CONTROL | 0x1;
    const LEFT_OPTION: u64 = OPTION | 0x20;

    fn stream(keyboard: ImePipelineMode, command_is_ctrl: bool) -> Input {
        let mut i = Input::default();
        i.set_route(Route {
            streaming: true,
            ui_pointer: false,
            ui_keyboard: false,
            keyboard,
            command_is_ctrl,
            monitor: 2,
            video: (100.0, 0.0, 200.0, 100.0),
            scale: 2.0,
        });
        i
    }

    fn keys() -> Input {
        stream(ImePipelineMode::HostHardwareScancode, true)
    }

    fn hid(usage_id: u8, pressed: bool) -> InputEvent {
        InputEvent::HidKey { usage_id, pressed, modifiers: 0 }
    }

    #[test]
    fn releases_follow_the_press_to_the_pc() {
        let mut i = keys();
        i.mouse_button(0, true);
        i.key(KeyCode::KeyA, true, Some("a"));
        // The pointer reaches the toolbar and a text field takes the keyboard.
        i.route.ui_pointer = true;
        i.route.ui_keyboard = true;
        i.mouse_button(0, false);
        i.key(KeyCode::KeyA, false, None);
        i.mouse_button(0, true);
        let button = |pressed| InputEvent::MouseButton { button: 0, pressed };
        assert_eq!(i.take().remote, [button(true), hid(4, true), button(false), hid(4, false)]);
    }

    #[test]
    fn command_is_ctrl_or_the_windows_key() {
        for (as_ctrl, left, right) in [(true, 0xE0, 0xE4), (false, 0xE3, 0xE7)] {
            let mut i = stream(ImePipelineMode::HostHardwareScancode, as_ctrl);
            i.modifiers_changed(LEFT_COMMAND);
            i.key(KeyCode::KeyC, true, Some("c"));
            i.key(KeyCode::KeyC, false, None);
            i.modifiers_changed(LEFT_COMMAND | 0x10); // and the right one
            i.modifiers_changed(0);
            let want = [hid(left, true), hid(6, true), hid(6, false), hid(right, true), hid(left, false), hid(right, false)];
            assert_eq!(i.take().remote, want);
        }
    }

    #[test]
    fn a_pc_key_is_released_with_the_last_mac_key_that_holds_it() {
        let mut i = keys();
        i.modifiers_changed(LEFT_COMMAND);
        i.modifiers_changed(LEFT_COMMAND | LEFT_CONTROL);
        i.modifiers_changed(LEFT_CONTROL);
        assert_eq!(i.take().remote, [hid(0xE0, true), hid(0xE0, true)]);
        i.modifiers_changed(0);
        assert_eq!(i.take().remote, [hid(0xE0, false)]);
    }

    #[test]
    fn mac_layout_sends_text_but_keeps_shortcuts_and_editing_keys() {
        let mut i = stream(ImePipelineMode::ClientComposedUnicode, true);
        i.key(KeyCode::KeyA, true, Some("ক"));
        i.key(KeyCode::KeyA, false, None);
        i.text("খ্র"); // from an input method
        i.modifiers_changed(LEFT_OPTION);
        i.key(KeyCode::KeyS, true, Some("ß"));
        i.key(KeyCode::KeyS, false, None);
        i.modifiers_changed(0);
        i.key(KeyCode::Backspace, true, Some("\u{8}"));
        i.key(KeyCode::Backspace, false, None);
        i.modifiers_changed(LEFT_OPTION);
        i.key(KeyCode::ArrowLeft, true, Some("\u{F702}"));
        i.key(KeyCode::ArrowLeft, false, None);
        i.modifiers_changed(0);
        i.modifiers_changed(LEFT_COMMAND);
        i.key(KeyCode::KeyC, true, Some("c"));
        let text = |t: &str| InputEvent::UnicodeText(t.into());
        let want = [
            text("ক"), text("খ্র"), text("ß"),
            hid(0x2A, true), hid(0x2A, false),
            hid(0xE2, true), hid(0x50, true), hid(0x50, false), hid(0xE2, false),
            hid(0xE0, true), hid(6, true),
        ];
        assert_eq!(i.take().remote, want);
    }

    #[test]
    fn losing_focus_lets_go_of_everything() {
        let mut i = keys();
        i.modifiers_changed(LEFT_COMMAND);
        i.key(KeyCode::Tab, true, None);
        i.focus_changed(false);
        let h = i.take();
        assert!(h.release_remote && h.remote.is_empty());
        // The releases arrive late or never. Either way the next press counts again.
        i.key(KeyCode::Tab, false, None);
        i.modifiers_changed(LEFT_COMMAND);
        assert_eq!(i.take().remote, [hid(0xE0, true)]);
    }

    #[test]
    fn caps_lock_is_pressed_and_released() {
        let mut i = keys();
        i.caps_lock();
        assert_eq!(i.take().remote, [hid(0x39, true), hid(0x39, false)]);
    }

    #[test]
    fn pointer_maps_to_the_picture() {
        let mut i = keys();
        i.pointer_moved(150.0, 50.0);
        assert_eq!(i.take().remote, [InputEvent::MouseMoveAbs { monitor_id: 2, norm_x: 0.25, norm_y: 0.5 }]);
    }

    #[test]
    fn small_scroll_steps_add_up() {
        let mut i = keys();
        for _ in 0..10 {
            i.scrolled(0.0, -0.4, false);
        }
        let total: i32 = i.take().remote.iter().map(|e| match e {
            InputEvent::MouseWheel { dx: 0, dy } => i32::from(*dy),
            other => panic!("{other:?}"),
        }).sum();
        assert!((-6..=-5).contains(&total), "{total}");
        i.wheel = Vec2::ZERO;
        i.scrolled(1.0, 1.0, true);
        assert_eq!(i.take().remote, [InputEvent::MouseWheel { dx: -120, dy: 120 }]);
    }

    #[test]
    fn our_shortcuts_and_text_fields_stay_here() {
        let mut i = keys();
        i.modifiers_changed(LEFT_COMMAND | LEFT_CONTROL);
        i.take();
        i.key(KeyCode::KeyF, true, None);
        i.key(KeyCode::KeyF, false, None);
        let h = i.take();
        assert!(h.toggle_fullscreen && h.remote.is_empty());
        i.modifiers_changed(0);
        i.set_route(Route::default());
        i.take();
        i.key(KeyCode::Digit4, true, Some("4"));
        let h = i.take();
        assert_eq!(h.egui, [Event::Text("4".into())]);
        assert!(h.remote.is_empty());
    }
}
