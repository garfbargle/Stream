//! Web `KeyboardEvent.code` (physical key strings) → HID usage. Used by the
//! Tauri desktop clients, whose UI layer receives DOM key events.

use crate::hid::*;

pub fn code_to_hid(code: &str) -> Option<u16> {
    Some(match code {
        "KeyA" => A, "KeyB" => B, "KeyC" => C, "KeyD" => D, "KeyE" => E, "KeyF" => F,
        "KeyG" => G, "KeyH" => H, "KeyI" => I, "KeyJ" => J, "KeyK" => K, "KeyL" => L,
        "KeyM" => M, "KeyN" => N, "KeyO" => O, "KeyP" => P, "KeyQ" => Q, "KeyR" => R,
        "KeyS" => S, "KeyT" => T, "KeyU" => U, "KeyV" => V, "KeyW" => W, "KeyX" => X,
        "KeyY" => Y, "KeyZ" => Z,
        "Digit1" => D1, "Digit2" => D2, "Digit3" => D3, "Digit4" => D4, "Digit5" => D5,
        "Digit6" => D6, "Digit7" => D7, "Digit8" => D8, "Digit9" => D9, "Digit0" => D0,
        "Enter" => ENTER, "Escape" => ESCAPE, "Backspace" => BACKSPACE, "Tab" => TAB,
        "Space" => SPACE, "Minus" => MINUS, "Equal" => EQUAL, "BracketLeft" => LEFT_BRACKET,
        "BracketRight" => RIGHT_BRACKET, "Backslash" => BACKSLASH, "Semicolon" => SEMICOLON,
        "Quote" => QUOTE, "Backquote" => GRAVE, "Comma" => COMMA, "Period" => PERIOD,
        "Slash" => SLASH, "CapsLock" => CAPS_LOCK,
        "F1" => F1, "F2" => F2, "F3" => F3, "F4" => F4, "F5" => F5, "F6" => F6, "F7" => F7,
        "F8" => F8, "F9" => F9, "F10" => F10, "F11" => F11, "F12" => F12,
        "PrintScreen" => PRINT_SCREEN, "ScrollLock" => SCROLL_LOCK, "Pause" => PAUSE,
        "Insert" => INSERT, "Home" => HOME, "PageUp" => PAGE_UP, "Delete" => DELETE,
        "End" => END, "PageDown" => PAGE_DOWN,
        "ArrowRight" => ARROW_RIGHT, "ArrowLeft" => ARROW_LEFT, "ArrowDown" => ARROW_DOWN,
        "ArrowUp" => ARROW_UP,
        "NumLock" => NUM_LOCK, "NumpadDivide" => KP_DIVIDE, "NumpadMultiply" => KP_MULTIPLY,
        "NumpadSubtract" => KP_MINUS, "NumpadAdd" => KP_PLUS, "NumpadEnter" => KP_ENTER,
        "Numpad1" => KP_1, "Numpad2" => KP_2, "Numpad3" => KP_3, "Numpad4" => KP_4,
        "Numpad5" => KP_5, "Numpad6" => KP_6, "Numpad7" => KP_7, "Numpad8" => KP_8,
        "Numpad9" => KP_9, "Numpad0" => KP_0, "NumpadDecimal" => KP_PERIOD,
        "IntlBackslash" => INTL_BACKSLASH, "ContextMenu" => MENU,
        "IntlRo" => INTL_RO, "IntlYen" => INTL_YEN, "Lang1" => LANG1, "Lang2" => LANG2,
        "ControlLeft" => LEFT_CTRL, "ShiftLeft" => LEFT_SHIFT, "AltLeft" => LEFT_ALT,
        "MetaLeft" => LEFT_META, "ControlRight" => RIGHT_CTRL, "ShiftRight" => RIGHT_SHIFT,
        "AltRight" => RIGHT_ALT, "MetaRight" => RIGHT_META,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn covers_core() {
        assert_eq!(code_to_hid("KeyA"), Some(A));
        assert_eq!(code_to_hid("MetaLeft"), Some(LEFT_META));
        assert_eq!(code_to_hid("NumpadEnter"), Some(KP_ENTER));
        assert_eq!(code_to_hid("Unidentified"), None);
    }
}
