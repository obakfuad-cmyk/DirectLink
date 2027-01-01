//! Carries out a viewer's keyboard and mouse input.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use directlink_core::{CoreError, DisplayTopology, InputInjector, InputPipelineStatus};
use directlink_proto::InputEvent;
use objc2_core_foundation::{CFRetained, CGPoint};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventTapLocation, CGEventType,
    CGMouseButton, CGScrollEventUnit,
};

/// Units of a PC's mouse wheel for one point of scrolling, as the Mac viewer sends them.
const WHEEL_PER_POINT: f64 = 1.5;
/// Two clicks within this time and distance are a double click.
const DOUBLE_CLICK_TIME: Duration = Duration::from_millis(500);
const DOUBLE_CLICK_DISTANCE: f64 = 4.0;
/// The system takes at most this many UTF-16 units for one key event.
const TEXT_PER_EVENT: usize = 20;
const HID_CAPS_LOCK: u8 = 0x39;

/// Modifier keys by HID number: the Mac key and its flags. Ctrl acts as Command, so that Ctrl+C
/// copies, and the Windows key as Control.
const MODIFIERS: [(u8, u16, u64); 8] = [
    (0xE0, 0x37, COMMAND | 0x08),
    (0xE4, 0x36, COMMAND | 0x10),
    (0xE1, 0x38, SHIFT | 0x02),
    (0xE5, 0x3C, SHIFT | 0x04),
    (0xE2, 0x3A, OPTION | 0x20),
    (0xE6, 0x3D, OPTION | 0x40),
    (0xE3, 0x3B, CONTROL | 0x01),
    (0xE7, 0x3E, CONTROL | 0x2000),
];
const CAPS: u64 = 1 << 16;
const SHIFT: u64 = 1 << 17;
const CONTROL: u64 = 1 << 18;
const OPTION: u64 = 1 << 19;
const COMMAND: u64 = 1 << 20;
const PAD: u64 = 1 << 21;
const FN: u64 = 1 << 23;

/// Where events go. Tests replace it, so that they cannot type on the computer they run on.
type Post = Box<dyn FnMut(&CGEvent) + Send>;

struct Source(Option<CFRetained<CGEventSource>>);
// SAFETY: Only used through `&mut self`, by one thread at a time.
unsafe impl Send for Source {}

pub struct MacInputInjector {
    post: Post,
    source: Source,
    held_keys: BTreeSet<u8>,
    held_buttons: u8,
    /// Caps Lock applies to what the viewer types and leaves the Mac's own alone.
    caps: bool,
    pointer: CGPoint,
    last_click: Option<(Instant, CGPoint, u8)>,
    clicks: i64,
    /// Scrolling too small to send yet, in points.
    scroll: (f64, f64),
}

impl MacInputInjector {
    pub fn new(_topology: Option<DisplayTopology>) -> Self {
        Self::with(Box::new(|e| CGEvent::post(CGEventTapLocation::HIDEventTap, Some(e))))
    }

    /// Does nothing on the computer. For tests.
    pub fn new_dry_run(_topology: Option<DisplayTopology>) -> Self {
        Self::with(Box::new(|_| {}))
    }

    fn with(post: Post) -> Self {
        Self {
            post,
            source: Source(CGEventSource::new(CGEventSourceStateID::HIDSystemState)),
            held_keys: BTreeSet::new(),
            held_buttons: 0,
            caps: false,
            pointer: CGPoint::new(0.0, 0.0),
            last_click: None,
            clicks: 0,
            scroll: (0.0, 0.0),
        }
    }

    /// Displays are looked up for each movement, so there is nothing to remember.
    pub fn set_topology(&mut self, _topology: DisplayTopology) {}

    fn flags(&self) -> u64 {
        let held = MODIFIERS.iter().filter(|m| self.held_keys.contains(&m.0)).map(|m| m.2);
        held.fold(if self.caps { CAPS } else { 0 }, |all, f| all | f)
    }

    fn send(&mut self, event: Option<CFRetained<CGEvent>>, extra: u64) {
        if let Some(e) = event {
            CGEvent::set_flags(Some(&e), CGEventFlags(self.flags() | extra));
            (self.post)(&e);
        }
    }

    fn key(&mut self, hid: u8, pressed: bool) {
        if hid == HID_CAPS_LOCK {
            self.caps ^= pressed && self.held_keys.insert(hid);
            if !pressed {
                self.held_keys.remove(&hid);
            }
            return;
        }
        let modifier = MODIFIERS.iter().find(|m| m.0 == hid);
        let Some(code) = modifier.map(|m| m.1).or_else(|| hid_to_mac(hid)) else { return };
        let repeated = if pressed { !self.held_keys.insert(hid) } else { !self.held_keys.remove(&hid) };
        // A release without a press would reach keys that the person at the Mac holds.
        if repeated && (!pressed || modifier.is_some()) {
            return;
        }
        let event = CGEvent::new_keyboard_event(self.source.0.as_deref(), code, pressed);
        if modifier.is_some() {
            CGEvent::set_type(event.as_deref(), CGEventType::FlagsChanged);
        }
        CGEvent::set_integer_value_field(event.as_deref(), CGEventField::KeyboardEventAutorepeat, i64::from(repeated));
        let extra = match hid {
            0x4F..=0x52 => PAD | FN,
            0x3A..=0x45 | 0x49..=0x4E | 0x68..=0x6F => FN,
            0x53..=0x63 | 0x67 => PAD,
            _ => 0,
        };
        self.send(event, extra);
    }

    fn text(&mut self, text: &str) {
        let mut units: Vec<u16> = Vec::with_capacity(TEXT_PER_EVENT);
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            units.extend_from_slice(c.encode_utf16(&mut [0; 2]));
            let more = chars.peek().map_or(TEXT_PER_EVENT + 1, |c| c.len_utf16());
            if units.len() + more <= TEXT_PER_EVENT {
                continue;
            }
            for pressed in [true, false] {
                let event = CGEvent::new_keyboard_event(self.source.0.as_deref(), 0, pressed);
                // SAFETY: The count is that of `units`. Plain text, so no modifiers apply.
                unsafe { CGEvent::keyboard_set_unicode_string(event.as_deref(), units.len() as _, units.as_ptr()) };
                if let Some(e) = event {
                    CGEvent::set_flags(Some(&e), CGEventFlags(0));
                    (self.post)(&e);
                }
            }
            units.clear();
        }
    }

    fn move_to(&mut self, to: CGPoint) {
        self.pointer = to;
        let (kind, button) = match self.held_buttons {
            0 => (CGEventType::MouseMoved, 0),
            b if b & 1 != 0 => (CGEventType::LeftMouseDragged, 0),
            b if b & 2 != 0 => (CGEventType::RightMouseDragged, 1),
            b => (CGEventType::OtherMouseDragged, b.trailing_zeros()),
        };
        let event = CGEvent::new_mouse_event(self.source.0.as_deref(), kind, to, CGMouseButton(button));
        self.send(event, 0);
    }

    fn button(&mut self, button: u8, pressed: bool) {
        let button = button.min(4);
        let bit = 1 << button;
        if (self.held_buttons & bit != 0) == pressed {
            return;
        }
        self.held_buttons ^= bit;
        if pressed {
            let now = Instant::now();
            let again = self.last_click.is_some_and(|(at, p, b)| {
                b == button
                    && now.duration_since(at) < DOUBLE_CLICK_TIME
                    && (p.x - self.pointer.x).hypot(p.y - self.pointer.y) < DOUBLE_CLICK_DISTANCE
            });
            self.clicks = if again { self.clicks + 1 } else { 1 };
            self.last_click = Some((now, self.pointer, button));
        }
        let kind = match (button, pressed) {
            (0, true) => CGEventType::LeftMouseDown,
            (0, false) => CGEventType::LeftMouseUp,
            (1, true) => CGEventType::RightMouseDown,
            (1, false) => CGEventType::RightMouseUp,
            (_, true) => CGEventType::OtherMouseDown,
            (_, false) => CGEventType::OtherMouseUp,
        };
        let event =
            CGEvent::new_mouse_event(self.source.0.as_deref(), kind, self.pointer, CGMouseButton(button.into()));
        CGEvent::set_integer_value_field(event.as_deref(), CGEventField::MouseEventClickState, self.clicks);
        self.send(event, 0);
    }

    fn wheel(&mut self, dx: i16, dy: i16) {
        // Windows counts horizontal scrolling the other way round.
        self.scroll.0 -= f64::from(dx) / WHEEL_PER_POINT;
        self.scroll.1 += f64::from(dy) / WHEEL_PER_POINT;
        let (x, y) = (self.scroll.0.trunc(), self.scroll.1.trunc());
        self.scroll = (self.scroll.0 - x, self.scroll.1 - y);
        if (x, y) != (0.0, 0.0) {
            let event = CGEvent::new_scroll_wheel_event2(
                self.source.0.as_deref(), CGScrollEventUnit::Pixel, 2, y as i32, x as i32, 0,
            );
            self.send(event, 0);
        }
    }
}

impl InputInjector for MacInputInjector {
    fn pipeline_status(&self) -> InputPipelineStatus {
        InputPipelineStatus::PortableSendInputFallback
    }

    fn inject_event(&mut self, event: &InputEvent) -> Result<(), CoreError> {
        match event {
            InputEvent::HidKey { usage_id, pressed, .. } => self.key(*usage_id, *pressed),
            InputEvent::UnicodeText(text) => self.text(text),
            InputEvent::MouseMoveAbs { monitor_id, norm_x, norm_y } => {
                if let Some(d) = crate::displays().get(usize::from(*monitor_id)) {
                    self.move_to(place(d.bounds, *norm_x, *norm_y));
                }
            }
            InputEvent::MouseMoveRel { dx, dy } => {
                let at = CGEvent::location(CGEvent::new(None).as_deref());
                self.move_to(CGPoint::new(at.x + f64::from(*dx), at.y + f64::from(*dy)));
            }
            InputEvent::MouseButton { button, pressed } => self.button(*button, *pressed),
            InputEvent::MouseWheel { dx, dy } => self.wheel(*dx, *dy),
            InputEvent::GamepadState { .. }
            | InputEvent::GamepadRumble { .. }
            | InputEvent::Stylus { .. }
            | InputEvent::CursorModeSwitch { .. } => {}
        }
        Ok(())
    }

    fn release_all(&mut self) -> Result<(), CoreError> {
        for button in 0..5 {
            self.button(button, false);
        }
        for hid in self.held_keys.clone() {
            self.key(hid, false);
        }
        Ok(())
    }
}

/// The last point still on the display is one short of its size.
fn place(r: objc2_core_foundation::CGRect, x: f32, y: f32) -> CGPoint {
    let along = |start: f64, size: f64, n: f32| start + (f64::from(n.clamp(0.0, 1.0)) * size).min(size - 1.0);
    CGPoint::new(along(r.origin.x, r.size.width, x), along(r.origin.y, r.size.height, y))
}

/// The Mac's number for a key, by its place on the keyboard.
fn hid_to_mac(hid: u8) -> Option<u16> {
    const LETTERS: [u16; 26] = [
        0x00, 0x0B, 0x08, 0x02, 0x0E, 0x03, 0x05, 0x04, 0x22, 0x26, 0x28, 0x25, 0x2E, 0x2D, 0x1F, 0x23, 0x0C, 0x0F,
        0x01, 0x11, 0x20, 0x09, 0x0D, 0x07, 0x10, 0x06,
    ];
    const DIGITS: [u16; 10] = [0x12, 0x13, 0x14, 0x15, 0x17, 0x16, 0x1A, 0x1C, 0x19, 0x1D];
    const F1_TO_F12: [u16; 12] = [0x7A, 0x78, 0x63, 0x76, 0x60, 0x61, 0x62, 0x64, 0x65, 0x6D, 0x67, 0x6F];
    const PAD: [u16; 10] = [0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5B, 0x5C, 0x52];
    Some(match hid {
        0x04..=0x1D => LETTERS[usize::from(hid - 0x04)],
        0x1E..=0x27 => DIGITS[usize::from(hid - 0x1E)],
        0x28 => 0x24, // Enter
        0x29 => 0x35, // Escape
        0x2A => 0x33, // Backspace
        0x2B => 0x30, // Tab
        0x2C => 0x31, // Space
        0x2D => 0x1B, // -
        0x2E => 0x18, // =
        0x2F => 0x21, // [
        0x30 => 0x1E, // ]
        0x31 | 0x32 => 0x2A, // Backslash
        0x33 => 0x29, // ;
        0x34 => 0x27, // '
        0x35 => 0x32, // `
        0x36 => 0x2B, // ,
        0x37 => 0x2F, // .
        0x38 => 0x2C, // /
        0x3A..=0x45 => F1_TO_F12[usize::from(hid - 0x3A)],
        0x46 => 0x69, // Print Screen, as F13
        0x47 => 0x6B, // Scroll Lock, as F14
        0x48 => 0x71, // Pause, as F15
        0x49 => 0x72, // Insert, as Help
        0x4A => 0x73, // Home
        0x4B => 0x74, // Page Up
        0x4C => 0x75, // Delete
        0x4D => 0x77, // End
        0x4E => 0x79, // Page Down
        0x4F => 0x7C, // Right
        0x50 => 0x7B, // Left
        0x51 => 0x7D, // Down
        0x52 => 0x7E, // Up
        0x53 => 0x47, // Num Lock, as Clear
        0x54 => 0x4B, // Number pad /
        0x55 => 0x43, // Number pad *
        0x56 => 0x4E, // Number pad -
        0x57 => 0x45, // Number pad +
        0x58 => 0x4C, // Number pad Enter
        0x59..=0x62 => PAD[usize::from(hid - 0x59)],
        0x63 => 0x41, // Number pad .
        0x64 => 0x0A, // Between left Shift and Z
        0x65 => 0x6E, // Menu
        0x67 => 0x51, // Number pad =
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use objc2_core_foundation::{CGRect, CGSize};

    use super::*;

    type Log = Arc<Mutex<Vec<(CGEventType, i64, u64)>>>;

    /// Records the events instead of posting them.
    fn recorder() -> (MacInputInjector, Log) {
        let log = Log::default();
        let to = Arc::clone(&log);
        let post = move |e: &CGEvent| {
            let code = CGEvent::integer_value_field(Some(e), CGEventField::KeyboardEventKeycode);
            to.lock().expect("log").push((CGEvent::r#type(Some(e)), code, CGEvent::flags(Some(e)).0));
        };
        (MacInputInjector::with(Box::new(post)), log)
    }

    fn take(log: &Log) -> Vec<(CGEventType, i64, u64)> {
        std::mem::take(&mut *log.lock().expect("log"))
    }

    fn key(i: &mut MacInputInjector, hid: u8, pressed: bool) {
        i.inject_event(&InputEvent::HidKey { usage_id: hid, pressed, modifiers: 0 }).expect("key");
    }

    #[test]
    fn ctrl_c_from_a_pc_is_command_c() {
        let (mut i, log) = recorder();
        for (hid, pressed) in [(0xE0, true), (0x06, true), (0x06, false), (0xE0, false)] {
            key(&mut i, hid, pressed);
        }
        let with = COMMAND | 0x08;
        let want = [
            (CGEventType::FlagsChanged, 0x37, with),
            (CGEventType::KeyDown, 0x08, with),
            (CGEventType::KeyUp, 0x08, with),
            (CGEventType::FlagsChanged, 0x37, 0),
        ];
        assert_eq!(take(&log), want);
    }

    #[test]
    fn everything_held_is_released_once() {
        let (mut i, log) = recorder();
        key(&mut i, 0xE1, true);
        key(&mut i, 0x04, true);
        i.button(0, true);
        take(&log);
        i.release_all().expect("release");
        let kinds: Vec<_> = take(&log).iter().map(|e| (e.0, e.1)).collect();
        assert_eq!(kinds.len(), 3, "{kinds:?}");
        assert_eq!(kinds[0].0, CGEventType::LeftMouseUp);
        assert!(kinds.contains(&(CGEventType::KeyUp, 0)) && kinds.contains(&(CGEventType::FlagsChanged, 0x38)));
        i.release_all().expect("release");
        key(&mut i, 0x04, false); // was not pressed
        assert!(take(&log).is_empty());
    }

    #[test]
    fn caps_lock_stays_with_the_viewer() {
        let (mut i, log) = recorder();
        for pressed in [true, true, false] {
            key(&mut i, HID_CAPS_LOCK, pressed);
        }
        assert!(take(&log).is_empty());
        key(&mut i, 0x04, true);
        assert_eq!(take(&log), [(CGEventType::KeyDown, 0, CAPS)]);
    }

    #[test]
    fn text_is_split_between_characters() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let to = Arc::clone(&seen);
        let mut i = MacInputInjector::with(Box::new(move |e| {
            let (mut n, mut units) = (0, [0u16; 64]);
            // SAFETY: The buffer has room for 64 units.
            unsafe { CGEvent::keyboard_get_unicode_string(Some(e), 64, &mut n, units.as_mut_ptr()) };
            if CGEvent::r#type(Some(e)) == CGEventType::KeyDown {
                to.lock().expect("seen").push(String::from_utf16(&units[..n as usize]).expect("whole characters"));
            }
        }));
        let text = "আমার সোনার বাংলা 🙂 আমি তোমায় ভালোবাসি 🙂🙂🙂🙂🙂🙂🙂🙂🙂🙂🙂";
        i.inject_event(&InputEvent::UnicodeText(text.into())).expect("text");
        assert_eq!(seen.lock().expect("seen").concat(), text);
    }

    #[test]
    fn two_quick_clicks_are_a_double_click() {
        let clicks = Arc::new(Mutex::new(Vec::new()));
        let to = Arc::clone(&clicks);
        let mut i = MacInputInjector::with(Box::new(move |e| {
            to.lock().expect("clicks").push(CGEvent::integer_value_field(Some(e), CGEventField::MouseEventClickState));
        }));
        for _ in 0..2 {
            i.button(0, true);
            i.button(0, false);
        }
        i.pointer.x += 50.0;
        i.button(0, true);
        assert_eq!(*clicks.lock().expect("clicks"), [1, 1, 2, 2, 1]);
    }

    #[test]
    fn the_pointer_stays_on_its_display() {
        let second = CGRect::new(CGPoint::new(-1920.0, 100.0), CGSize::new(1920.0, 1080.0));
        assert_eq!(place(second, 0.5, 0.5), CGPoint::new(-960.0, 640.0));
        assert_eq!(place(second, 1.0, 1.0), CGPoint::new(-1.0, 1179.0));
    }
}
