//! Android `KeyEvent` keycodes → HID usages. Android keycodes are physical for
//! external keyboards when taken from `KeyEvent.getScanCode()`? No — scanCodes
//! are evdev codes; `keyCode` is layout-mapped. For scan-code semantics the
//! Android client prefers `getScanCode()` (evdev) and falls back to `keyCode`.

/// evdev scancode (KeyEvent.getScanCode()) → HID usage. Inverse of `hid::to_evdev`.
pub fn evdev_to_hid(scan: u16) -> Option<u16> {
    // Build the inverse of the table in hid.rs.
    macro_rules! inv {
        ($($hid:expr),* $(,)?) => {{
            $(if crate::hid::to_evdev($hid) == Some(scan) { return Some($hid); })*
            None
        }};
    }
    use crate::hid::*;
    inv!(
        A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q, R, S, T, U, V, W, X, Y, Z,
        D1, D2, D3, D4, D5, D6, D7, D8, D9, D0,
        ENTER, ESCAPE, BACKSPACE, TAB, SPACE, MINUS, EQUAL, LEFT_BRACKET, RIGHT_BRACKET,
        BACKSLASH, SEMICOLON, QUOTE, GRAVE, COMMA, PERIOD, SLASH, CAPS_LOCK,
        F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12,
        PRINT_SCREEN, SCROLL_LOCK, PAUSE, INSERT, HOME, PAGE_UP, DELETE, END, PAGE_DOWN,
        ARROW_RIGHT, ARROW_LEFT, ARROW_DOWN, ARROW_UP,
        NUM_LOCK, KP_DIVIDE, KP_MULTIPLY, KP_MINUS, KP_PLUS, KP_ENTER,
        KP_1, KP_2, KP_3, KP_4, KP_5, KP_6, KP_7, KP_8, KP_9, KP_0, KP_PERIOD,
        INTL_BACKSLASH, MENU,
        LEFT_CTRL, LEFT_SHIFT, LEFT_ALT, LEFT_META, RIGHT_CTRL, RIGHT_SHIFT, RIGHT_ALT, RIGHT_META,
    )
}

/// Android `KeyEvent.keyCode` → HID usage (fallback when scanCode is 0, e.g.
/// software keyboards emitting key events).
pub fn keycode_to_hid(key_code: i32) -> Option<u16> {
    use crate::hid::*;
    Some(match key_code {
        // KEYCODE_A..Z = 29..54
        29..=54 => A + (key_code - 29) as u16,
        // KEYCODE_0..9 = 7..16
        7 => D0,
        8..=16 => D1 + (key_code - 8) as u16,
        66 => ENTER,
        111 => ESCAPE,
        67 => BACKSPACE,
        61 => TAB,
        62 => SPACE,
        69 => MINUS,
        70 => EQUAL,
        71 => LEFT_BRACKET,
        72 => RIGHT_BRACKET,
        73 => BACKSLASH,
        74 => SEMICOLON,
        75 => QUOTE,
        68 => GRAVE,
        55 => COMMA,
        56 => PERIOD,
        76 => SLASH,
        115 => CAPS_LOCK,
        // KEYCODE_F1..F12 = 131..142
        131..=142 => F1 + (key_code - 131) as u16,
        120 => PRINT_SCREEN,
        116 => SCROLL_LOCK,
        121 => PAUSE,
        124 => INSERT,
        122 => HOME,
        92 => PAGE_UP,
        112 => DELETE,
        123 => END,
        93 => PAGE_DOWN,
        22 => ARROW_RIGHT,
        21 => ARROW_LEFT,
        20 => ARROW_DOWN,
        19 => ARROW_UP,
        143 => NUM_LOCK,
        154 => KP_DIVIDE,
        155 => KP_MULTIPLY,
        156 => KP_MINUS,
        157 => KP_PLUS,
        160 => KP_ENTER,
        // KEYCODE_NUMPAD_0..9 = 144..153
        144 => KP_0,
        145..=153 => KP_1 + (key_code - 145) as u16,
        158 => KP_PERIOD,
        82 => MENU,
        113 => LEFT_CTRL,
        59 => LEFT_SHIFT,
        57 => LEFT_ALT,
        117 => LEFT_META,
        114 => RIGHT_CTRL,
        60 => RIGHT_SHIFT,
        58 => RIGHT_ALT,
        118 => RIGHT_META,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid;

    #[test]
    fn evdev_inverse_roundtrips() {
        for k in [hid::A, hid::SPACE, hid::LEFT_META, hid::KP_5, hid::F11, hid::ARROW_LEFT] {
            let scan = hid::to_evdev(k).unwrap();
            assert_eq!(evdev_to_hid(scan), Some(k));
        }
    }

    #[test]
    fn keycode_ranges() {
        assert_eq!(keycode_to_hid(29), Some(hid::A));
        assert_eq!(keycode_to_hid(54), Some(hid::Z));
        assert_eq!(keycode_to_hid(7), Some(hid::D0));
        assert_eq!(keycode_to_hid(16), Some(hid::D9));
        assert_eq!(keycode_to_hid(131), Some(hid::F1));
        assert_eq!(keycode_to_hid(142), Some(hid::F12));
        assert_eq!(keycode_to_hid(117), Some(hid::LEFT_META));
    }
}
