//! USB HID keyboard usage codes (page 0x07) — the wire representation for
//! `InputEvent::Key.code` — and conversions to host virtual keycodes.

#![allow(missing_docs)]

// Letters
pub const A: u16 = 0x04;
pub const B: u16 = 0x05;
pub const C: u16 = 0x06;
pub const D: u16 = 0x07;
pub const E: u16 = 0x08;
pub const F: u16 = 0x09;
pub const G: u16 = 0x0A;
pub const H: u16 = 0x0B;
pub const I: u16 = 0x0C;
pub const J: u16 = 0x0D;
pub const K: u16 = 0x0E;
pub const L: u16 = 0x0F;
pub const M: u16 = 0x10;
pub const N: u16 = 0x11;
pub const O: u16 = 0x12;
pub const P: u16 = 0x13;
pub const Q: u16 = 0x14;
pub const R: u16 = 0x15;
pub const S: u16 = 0x16;
pub const T: u16 = 0x17;
pub const U: u16 = 0x18;
pub const V: u16 = 0x19;
pub const W: u16 = 0x1A;
pub const X: u16 = 0x1B;
pub const Y: u16 = 0x1C;
pub const Z: u16 = 0x1D;
// Digits
pub const D1: u16 = 0x1E;
pub const D2: u16 = 0x1F;
pub const D3: u16 = 0x20;
pub const D4: u16 = 0x21;
pub const D5: u16 = 0x22;
pub const D6: u16 = 0x23;
pub const D7: u16 = 0x24;
pub const D8: u16 = 0x25;
pub const D9: u16 = 0x26;
pub const D0: u16 = 0x27;
// Controls
pub const ENTER: u16 = 0x28;
pub const ESCAPE: u16 = 0x29;
pub const BACKSPACE: u16 = 0x2A;
pub const TAB: u16 = 0x2B;
pub const SPACE: u16 = 0x2C;
pub const MINUS: u16 = 0x2D;
pub const EQUAL: u16 = 0x2E;
pub const LEFT_BRACKET: u16 = 0x2F;
pub const RIGHT_BRACKET: u16 = 0x30;
pub const BACKSLASH: u16 = 0x31;
pub const SEMICOLON: u16 = 0x33;
pub const QUOTE: u16 = 0x34;
pub const GRAVE: u16 = 0x35;
pub const COMMA: u16 = 0x36;
pub const PERIOD: u16 = 0x37;
pub const SLASH: u16 = 0x38;
pub const CAPS_LOCK: u16 = 0x39;
// Function
pub const F1: u16 = 0x3A;
pub const F2: u16 = 0x3B;
pub const F3: u16 = 0x3C;
pub const F4: u16 = 0x3D;
pub const F5: u16 = 0x3E;
pub const F6: u16 = 0x3F;
pub const F7: u16 = 0x40;
pub const F8: u16 = 0x41;
pub const F9: u16 = 0x42;
pub const F10: u16 = 0x43;
pub const F11: u16 = 0x44;
pub const F12: u16 = 0x45;
pub const PRINT_SCREEN: u16 = 0x46;
pub const SCROLL_LOCK: u16 = 0x47;
pub const PAUSE: u16 = 0x48;
pub const INSERT: u16 = 0x49;
pub const HOME: u16 = 0x4A;
pub const PAGE_UP: u16 = 0x4B;
pub const DELETE: u16 = 0x4C;
pub const END: u16 = 0x4D;
pub const PAGE_DOWN: u16 = 0x4E;
pub const ARROW_RIGHT: u16 = 0x4F;
pub const ARROW_LEFT: u16 = 0x50;
pub const ARROW_DOWN: u16 = 0x51;
pub const ARROW_UP: u16 = 0x52;
// Keypad
pub const NUM_LOCK: u16 = 0x53;
pub const KP_DIVIDE: u16 = 0x54;
pub const KP_MULTIPLY: u16 = 0x55;
pub const KP_MINUS: u16 = 0x56;
pub const KP_PLUS: u16 = 0x57;
pub const KP_ENTER: u16 = 0x58;
pub const KP_1: u16 = 0x59;
pub const KP_2: u16 = 0x5A;
pub const KP_3: u16 = 0x5B;
pub const KP_4: u16 = 0x5C;
pub const KP_5: u16 = 0x5D;
pub const KP_6: u16 = 0x5E;
pub const KP_7: u16 = 0x5F;
pub const KP_8: u16 = 0x60;
pub const KP_9: u16 = 0x61;
pub const KP_0: u16 = 0x62;
pub const KP_PERIOD: u16 = 0x63;
pub const INTL_BACKSLASH: u16 = 0x64; // ISO key next to left shift
pub const MENU: u16 = 0x65;
// International (JIS etc.)
pub const INTL_RO: u16 = 0x87;
pub const INTL_YEN: u16 = 0x89;
pub const LANG1: u16 = 0x90; // Hangul / kana
pub const LANG2: u16 = 0x91; // Hanja / eisu
// Modifiers
pub const LEFT_CTRL: u16 = 0xE0;
pub const LEFT_SHIFT: u16 = 0xE1;
pub const LEFT_ALT: u16 = 0xE2;
pub const LEFT_META: u16 = 0xE3;
pub const RIGHT_CTRL: u16 = 0xE4;
pub const RIGHT_SHIFT: u16 = 0xE5;
pub const RIGHT_ALT: u16 = 0xE6;
pub const RIGHT_META: u16 = 0xE7;

pub fn is_modifier(code: u16) -> bool {
    (LEFT_CTRL..=RIGHT_META).contains(&code)
}

/// HID usage → macOS virtual keycode (kVK_*). Returns None for unmapped keys.
pub fn to_macos_vk(hid: u16) -> Option<u16> {
    Some(match hid {
        A => 0x00, S => 0x01, D => 0x02, F => 0x03, H => 0x04, G => 0x05, Z => 0x06, X => 0x07,
        C => 0x08, V => 0x09, INTL_BACKSLASH => 0x0A, B => 0x0B, Q => 0x0C, W => 0x0D, E => 0x0E,
        R => 0x0F, Y => 0x10, T => 0x11, D1 => 0x12, D2 => 0x13, D3 => 0x14, D4 => 0x15, D6 => 0x16,
        D5 => 0x17, EQUAL => 0x18, D9 => 0x19, D7 => 0x1A, MINUS => 0x1B, D8 => 0x1C, D0 => 0x1D,
        RIGHT_BRACKET => 0x1E, O => 0x1F, U => 0x20, LEFT_BRACKET => 0x21, I => 0x22, P => 0x23,
        ENTER => 0x24, L => 0x25, J => 0x26, QUOTE => 0x27, K => 0x28, SEMICOLON => 0x29,
        BACKSLASH => 0x2A, COMMA => 0x2B, SLASH => 0x2C, N => 0x2D, M => 0x2E, PERIOD => 0x2F,
        TAB => 0x30, SPACE => 0x31, GRAVE => 0x32, BACKSPACE => 0x33, ESCAPE => 0x35,
        RIGHT_META => 0x36, LEFT_META => 0x37, LEFT_SHIFT => 0x38, CAPS_LOCK => 0x39,
        LEFT_ALT => 0x3A, LEFT_CTRL => 0x3B, RIGHT_SHIFT => 0x3C, RIGHT_ALT => 0x3D,
        RIGHT_CTRL => 0x3E, KP_PERIOD => 0x41, KP_MULTIPLY => 0x43, KP_PLUS => 0x45,
        NUM_LOCK => 0x47, KP_DIVIDE => 0x4B, KP_ENTER => 0x4C, KP_MINUS => 0x4E, KP_0 => 0x52,
        KP_1 => 0x53, KP_2 => 0x54, KP_3 => 0x55, KP_4 => 0x56, KP_5 => 0x57, KP_6 => 0x58,
        KP_7 => 0x59, KP_8 => 0x5B, KP_9 => 0x5C, F5 => 0x60, F6 => 0x61, F7 => 0x62, F3 => 0x63,
        F8 => 0x64, F9 => 0x65, F11 => 0x67, F10 => 0x6D, MENU => 0x6E, F12 => 0x6F, INSERT => 0x72,
        HOME => 0x73, PAGE_UP => 0x74, DELETE => 0x75, F4 => 0x76, END => 0x77, F2 => 0x78,
        PAGE_DOWN => 0x79, F1 => 0x7A, ARROW_LEFT => 0x7B, ARROW_RIGHT => 0x7C, ARROW_DOWN => 0x7D,
        ARROW_UP => 0x7E, INTL_YEN => 0x5D, INTL_RO => 0x5E, LANG1 => 0x68, LANG2 => 0x66,
        _ => return None,
    })
}

/// HID usage → Windows virtual-key (VK_*).
pub fn to_windows_vk(hid: u16) -> Option<u16> {
    Some(match hid {
        A..=Z => b'A' as u16 + (hid - A),
        D1..=D9 => b'1' as u16 + (hid - D1),
        D0 => b'0' as u16,
        ENTER => 0x0D, ESCAPE => 0x1B, BACKSPACE => 0x08, TAB => 0x09, SPACE => 0x20,
        MINUS => 0xBD, EQUAL => 0xBB, LEFT_BRACKET => 0xDB, RIGHT_BRACKET => 0xDD,
        BACKSLASH => 0xDC, SEMICOLON => 0xBA, QUOTE => 0xDE, GRAVE => 0xC0, COMMA => 0xBC,
        PERIOD => 0xBE, SLASH => 0xBF, CAPS_LOCK => 0x14,
        F1..=F12 => 0x70 + (hid - F1),
        PRINT_SCREEN => 0x2C, SCROLL_LOCK => 0x91, PAUSE => 0x13, INSERT => 0x2D, HOME => 0x24,
        PAGE_UP => 0x21, DELETE => 0x2E, END => 0x23, PAGE_DOWN => 0x22,
        ARROW_RIGHT => 0x27, ARROW_LEFT => 0x25, ARROW_DOWN => 0x28, ARROW_UP => 0x26,
        NUM_LOCK => 0x90, KP_DIVIDE => 0x6F, KP_MULTIPLY => 0x6A, KP_MINUS => 0x6D,
        KP_PLUS => 0x6B, KP_ENTER => 0x0D, KP_PERIOD => 0x6E,
        KP_1..=KP_9 => 0x61 + (hid - KP_1),
        KP_0 => 0x60,
        MENU => 0x5D,
        LEFT_CTRL => 0xA2, LEFT_SHIFT => 0xA0, LEFT_ALT => 0xA4, LEFT_META => 0x5B,
        RIGHT_CTRL => 0xA3, RIGHT_SHIFT => 0xA1, RIGHT_ALT => 0xA5, RIGHT_META => 0x5C,
        _ => return None,
    })
}

/// HID usage → Linux evdev key code (input-event-codes.h). evdev = HID is a
/// well-known fixed table for the common range; this covers the same set as
/// the other targets.
pub fn to_evdev(hid: u16) -> Option<u16> {
    Some(match hid {
        A => 30, B => 48, C => 46, D => 32, E => 18, F => 33, G => 34, H => 35, I => 23, J => 36,
        K => 37, L => 38, M => 50, N => 49, O => 24, P => 25, Q => 16, R => 19, S => 31, T => 20,
        U => 22, V => 47, W => 17, X => 45, Y => 21, Z => 44,
        D1 => 2, D2 => 3, D3 => 4, D4 => 5, D5 => 6, D6 => 7, D7 => 8, D8 => 9, D9 => 10, D0 => 11,
        ENTER => 28, ESCAPE => 1, BACKSPACE => 14, TAB => 15, SPACE => 57, MINUS => 12, EQUAL => 13,
        LEFT_BRACKET => 26, RIGHT_BRACKET => 27, BACKSLASH => 43, SEMICOLON => 39, QUOTE => 40,
        GRAVE => 41, COMMA => 51, PERIOD => 52, SLASH => 53, CAPS_LOCK => 58,
        F1 => 59, F2 => 60, F3 => 61, F4 => 62, F5 => 63, F6 => 64, F7 => 65, F8 => 66, F9 => 67,
        F10 => 68, F11 => 87, F12 => 88,
        PRINT_SCREEN => 99, SCROLL_LOCK => 70, PAUSE => 119, INSERT => 110, HOME => 102,
        PAGE_UP => 104, DELETE => 111, END => 107, PAGE_DOWN => 109,
        ARROW_RIGHT => 106, ARROW_LEFT => 105, ARROW_DOWN => 108, ARROW_UP => 103,
        NUM_LOCK => 69, KP_DIVIDE => 98, KP_MULTIPLY => 55, KP_MINUS => 74, KP_PLUS => 78,
        KP_ENTER => 96, KP_1 => 79, KP_2 => 80, KP_3 => 81, KP_4 => 75, KP_5 => 76, KP_6 => 77,
        KP_7 => 71, KP_8 => 72, KP_9 => 73, KP_0 => 82, KP_PERIOD => 83,
        INTL_BACKSLASH => 86, MENU => 127,
        LEFT_CTRL => 29, LEFT_SHIFT => 42, LEFT_ALT => 56, LEFT_META => 125,
        RIGHT_CTRL => 97, RIGHT_SHIFT => 54, RIGHT_ALT => 100, RIGHT_META => 126,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn modifiers_detected() {
        assert!(is_modifier(LEFT_CTRL));
        assert!(is_modifier(RIGHT_META));
        assert!(!is_modifier(A));
    }
    #[test]
    fn tables_cover_core_keys() {
        for k in [A, Z, D0, D9, ENTER, ESCAPE, TAB, SPACE, F1, F12, HOME, END, PAGE_UP, PAGE_DOWN, INSERT, DELETE, ARROW_UP, ARROW_DOWN, ARROW_LEFT, ARROW_RIGHT, LEFT_CTRL, LEFT_ALT, LEFT_META, LEFT_SHIFT, RIGHT_CTRL, RIGHT_ALT, RIGHT_META, RIGHT_SHIFT] {
            assert!(to_macos_vk(k).is_some(), "macos missing {k:#x}");
            assert!(to_windows_vk(k).is_some(), "windows missing {k:#x}");
            assert!(to_evdev(k).is_some(), "evdev missing {k:#x}");
        }
    }
    #[test]
    fn windows_ranges() {
        assert_eq!(to_windows_vk(A), Some(b'A' as u16));
        assert_eq!(to_windows_vk(Z), Some(b'Z' as u16));
        assert_eq!(to_windows_vk(F12), Some(0x7B));
        assert_eq!(to_windows_vk(KP_9), Some(0x69));
    }
}
