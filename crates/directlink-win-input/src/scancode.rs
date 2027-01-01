//! Bidirectional mapping between Win32 PS/2 Set-1 scan codes (+ extended `E0` flag)
//! and canonical USB HID Usage Page `0x07` Usage IDs.
//!
//! Includes letters, digits, function keys (incl. `F12` Avro toggle), modifiers, arrows, and nav keys.

/// Modifier bitmask matching USB HID boot keyboard report byte 0.
pub const MOD_LCTRL: u8 = 1 << 0;
pub const MOD_LSHIFT: u8 = 1 << 1;
pub const MOD_LALT: u8 = 1 << 2;
pub const MOD_LGUI: u8 = 1 << 3;
pub const MOD_RCTRL: u8 = 1 << 4;
pub const MOD_RSHIFT: u8 = 1 << 5;
pub const MOD_RALT: u8 = 1 << 6;
pub const MOD_RGUI: u8 = 1 << 7;

/// Special well-known HID Usage IDs used by Avro / DirectLink shortcuts.
pub const HID_KEY_BACKSPACE: u8 = 0x2A;
pub const HID_KEY_F12: u8 = 0x45;
pub const HID_KEY_SCROLL_LOCK: u8 = 0x47;
pub const HID_KEY_PAUSE: u8 = 0x48;
pub const HID_KEY_LCTRL: u8 = 0xE0;
pub const HID_KEY_LSHIFT: u8 = 0xE1;
pub const HID_KEY_LALT: u8 = 0xE2;
pub const HID_KEY_LGUI: u8 = 0xE3;
pub const HID_KEY_RCTRL: u8 = 0xE4;
pub const HID_KEY_RSHIFT: u8 = 0xE5;
pub const HID_KEY_RALT: u8 = 0xE6;
pub const HID_KEY_RGUI: u8 = 0xE7;

/// Convert a Win32 Set-1 scancode (`(scan, is_extended_e0)`) into a USB HID Usage Page `0x07` ID.
pub fn scancode_to_hid(scan: u16, extended: bool) -> Option<u8> {
    if extended {
        return match scan {
            0x1D => Some(HID_KEY_RCTRL),
            0x38 => Some(HID_KEY_RALT),
            0x5B => Some(HID_KEY_LGUI),
            0x5C => Some(HID_KEY_RGUI),
            0x1C => Some(0x58), // KP Enter
            0x35 => Some(0x54), // KP /
            0x47 => Some(0x4A), // Home
            0x48 => Some(0x52), // Up
            0x49 => Some(0x4B), // Page Up
            0x4B => Some(0x50), // Left
            0x4D => Some(0x4F), // Right
            0x4F => Some(0x4D), // End
            0x50 => Some(0x51), // Down
            0x51 => Some(0x4E), // Page Down
            0x52 => Some(0x49), // Insert
            0x53 => Some(0x4C), // Delete
            0x37 => Some(0x46), // Print Screen
            0x46 => Some(0x48), // Pause (Ctrl+Break form)
            0x45 => Some(0x53), // Num Lock (WM_KEYDOWN reports it as extended)
            0x5D => Some(0x65), // Menu
            _ => None,
        };
    }

    match scan {
        0x01 => Some(0x29), // Esc
        0x02..=0x0A => Some((scan - 0x02) as u8 + 0x1E), // 1..9
        0x0B => Some(0x27), // 0
        0x0C => Some(0x2D), // -
        0x0D => Some(0x2E), // =
        0x0E => Some(HID_KEY_BACKSPACE),
        0x0F => Some(0x2B), // Tab
        0x10 => Some(0x14), // Q
        0x11 => Some(0x1A), // W
        0x12 => Some(0x08), // E
        0x13 => Some(0x15), // R
        0x14 => Some(0x17), // T
        0x15 => Some(0x1C), // Y
        0x16 => Some(0x18), // U
        0x17 => Some(0x0C), // I
        0x18 => Some(0x12), // O
        0x19 => Some(0x13), // P
        0x1A => Some(0x2F), // [
        0x1B => Some(0x30), // ]
        0x1C => Some(0x28), // Enter
        0x1D => Some(HID_KEY_LCTRL),
        0x1E => Some(0x04), // A
        0x1F => Some(0x16), // S
        0x20 => Some(0x07), // D
        0x21 => Some(0x09), // F
        0x22 => Some(0x0A), // G
        0x23 => Some(0x0B), // H
        0x24 => Some(0x0D), // J
        0x25 => Some(0x0E), // K
        0x26 => Some(0x0F), // L
        0x27 => Some(0x33), // ;
        0x28 => Some(0x34), // '
        0x29 => Some(0x35), // `
        0x2A => Some(HID_KEY_LSHIFT),
        0x2B => Some(0x31), // \
        0x2C => Some(0x1D), // Z
        0x2D => Some(0x1B), // X
        0x2E => Some(0x06), // C
        0x2F => Some(0x19), // V
        0x30 => Some(0x05), // B
        0x31 => Some(0x11), // N
        0x32 => Some(0x10), // M
        0x33 => Some(0x36), // ,
        0x34 => Some(0x37), // .
        0x35 => Some(0x38), // /
        0x36 => Some(HID_KEY_RSHIFT),
        0x38 => Some(HID_KEY_LALT),
        0x39 => Some(0x2C), // Space
        0x3A => Some(0x39), // CapsLock
        0x3B..=0x44 => Some((scan - 0x3B) as u8 + 0x3A), // F1..F10
        0x46 => Some(HID_KEY_SCROLL_LOCK),
        0x45 => Some(0x48), // Pause (WM_KEYDOWN reports it as non-extended)
        0x37 => Some(0x55), // KP *
        0x4A => Some(0x56), // KP -
        0x4E => Some(0x57), // KP +
        0x4F..=0x51 => Some((scan - 0x4F) as u8 + 0x59), // KP 1..3
        0x4B..=0x4D => Some((scan - 0x4B) as u8 + 0x5C), // KP 4..6
        0x47..=0x49 => Some((scan - 0x47) as u8 + 0x5F), // KP 7..9
        0x52 => Some(0x62), // KP 0
        0x53 => Some(0x63), // KP .
        0x56 => Some(0x64), // ISO key beside left Shift
        0x57 => Some(0x44), // F11
        0x58 => Some(HID_KEY_F12),
        _ => None,
    }
}

/// Convert a USB HID Usage Page `0x07` ID back to a Win32 Set-1 `(scancode, extended_e0)`.
pub fn hid_to_scancode(hid: u8) -> Option<(u16, bool)> {
    match hid {
        0x04 => Some((0x1E, false)), // A
        0x05 => Some((0x30, false)), // B
        0x06 => Some((0x2E, false)), // C
        0x07 => Some((0x20, false)), // D
        0x08 => Some((0x12, false)), // E
        0x09 => Some((0x21, false)), // F
        0x0A => Some((0x22, false)), // G
        0x0B => Some((0x23, false)), // H
        0x0C => Some((0x17, false)), // I
        0x0D => Some((0x24, false)), // J
        0x0E => Some((0x25, false)), // K
        0x0F => Some((0x26, false)), // L
        0x10 => Some((0x32, false)), // M
        0x11 => Some((0x31, false)), // N
        0x12 => Some((0x18, false)), // O
        0x13 => Some((0x19, false)), // P
        0x14 => Some((0x10, false)), // Q
        0x15 => Some((0x13, false)), // R
        0x16 => Some((0x1F, false)), // S
        0x17 => Some((0x14, false)), // T
        0x18 => Some((0x16, false)), // U
        0x19 => Some((0x2F, false)), // V
        0x1A => Some((0x11, false)), // W
        0x1B => Some((0x2D, false)), // X
        0x1C => Some((0x15, false)), // Y
        0x1D => Some((0x2C, false)), // Z
        0x1E..=0x26 => Some((u16::from(hid - 0x1E) + 0x02, false)), // 1..9
        0x27 => Some((0x0B, false)), // 0
        0x28 => Some((0x1C, false)), // Enter
        0x29 => Some((0x01, false)), // Esc
        HID_KEY_BACKSPACE => Some((0x0E, false)),
        0x2B => Some((0x0F, false)), // Tab
        0x2C => Some((0x39, false)), // Space
        0x2D => Some((0x0C, false)), // -
        0x2E => Some((0x0D, false)), // =
        0x2F => Some((0x1A, false)), // [
        0x30 => Some((0x1B, false)), // ]
        0x31 => Some((0x2B, false)), // \
        0x33 => Some((0x27, false)), // ;
        0x34 => Some((0x28, false)), // '
        0x35 => Some((0x29, false)), // `
        0x36 => Some((0x33, false)), // ,
        0x37 => Some((0x34, false)), // .
        0x38 => Some((0x35, false)), // /
        0x39 => Some((0x3A, false)), // CapsLock
        0x3A..=0x43 => Some((u16::from(hid - 0x3A) + 0x3B, false)), // F1..F10
        0x44 => Some((0x57, false)), // F11
        HID_KEY_F12 => Some((0x58, false)),
        HID_KEY_SCROLL_LOCK => Some((0x46, false)),
        0x49 => Some((0x52, true)), // Insert
        0x4A => Some((0x47, true)), // Home
        0x4B => Some((0x49, true)), // Page Up
        0x4C => Some((0x53, true)), // Delete
        0x4D => Some((0x4F, true)), // End
        0x4E => Some((0x51, true)), // Page Down
        0x4F => Some((0x4D, true)), // Right
        0x50 => Some((0x4B, true)), // Left
        0x51 => Some((0x50, true)), // Down
        0x52 => Some((0x48, true)), // Up
        0x54 => Some((0x35, true)), // KP /
        0x58 => Some((0x1C, true)), // KP Enter
        0x46 => Some((0x37, true)),  // Print Screen
        0x53 => Some((0x45, false)), // Num Lock
        0x55 => Some((0x37, false)), // KP *
        0x56 => Some((0x4A, false)), // KP -
        0x57 => Some((0x4E, false)), // KP +
        0x59..=0x5B => Some((u16::from(hid - 0x59) + 0x4F, false)), // KP 1..3
        0x5C..=0x5E => Some((u16::from(hid - 0x5C) + 0x4B, false)), // KP 4..6
        0x5F..=0x61 => Some((u16::from(hid - 0x5F) + 0x47, false)), // KP 7..9
        0x62 => Some((0x52, false)), // KP 0
        0x63 => Some((0x53, false)), // KP .
        0x64 => Some((0x56, false)), // ISO key beside left Shift
        0x65 => Some((0x5D, true)),  // Menu
        HID_KEY_LCTRL => Some((0x1D, false)),
        HID_KEY_LSHIFT => Some((0x2A, false)),
        HID_KEY_LALT => Some((0x38, false)),
        HID_KEY_LGUI => Some((0x5B, true)),
        HID_KEY_RCTRL => Some((0x1D, true)),
        HID_KEY_RSHIFT => Some((0x36, false)),
        HID_KEY_RALT => Some((0x38, true)),
        HID_KEY_RGUI => Some((0x5C, true)),
        _ => None,
    }
}

/// Map a modifier HID key (`0xE0..=0xE7`) to its report-byte-0 bit flag.
pub fn hid_modifier_bit(hid: u8) -> Option<u8> {
    match hid {
        HID_KEY_LCTRL => Some(MOD_LCTRL),
        HID_KEY_LSHIFT => Some(MOD_LSHIFT),
        HID_KEY_LALT => Some(MOD_LALT),
        HID_KEY_LGUI => Some(MOD_LGUI),
        HID_KEY_RCTRL => Some(MOD_RCTRL),
        HID_KEY_RSHIFT => Some(MOD_RSHIFT),
        HID_KEY_RALT => Some(MOD_RALT),
        HID_KEY_RGUI => Some(MOD_RGUI),
        _ => None,
    }
}
