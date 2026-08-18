//! Tracks currently-pressed keys and buttons so that focus loss, disconnect,
//! or `ReleaseAll` can synthesize the exact set of release events. Used on
//! both ends: client (to send releases on window blur) and host (to inject
//! releases when a session drops mid-keypress).

use std::collections::BTreeSet;
use stream_protocol::input::{InputEvent, MouseButton};

#[derive(Debug, Default)]
pub struct PressedState {
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u8>,
}

impl PressedState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Observe an event about to be injected/sent.
    pub fn observe(&mut self, ev: &InputEvent) {
        match ev {
            InputEvent::Key { code, down: true, .. } => {
                self.keys.insert(*code);
            }
            InputEvent::Key { code, down: false, .. } => {
                self.keys.remove(code);
            }
            InputEvent::MouseButton { button, down: true } => {
                self.buttons.insert(*button as u8);
            }
            InputEvent::MouseButton { button, down: false } => {
                self.buttons.remove(&(*button as u8));
            }
            _ => {}
        }
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty()
    }
    pub fn pressed_keys(&self) -> impl Iterator<Item = u16> + '_ {
        self.keys.iter().copied()
    }

    /// Produce release events for everything held, clearing the state.
    /// Buttons first (ends drags), then keys, modifiers last (so e.g. a held
    /// Ctrl+drag releases cleanly: button, C, then Ctrl).
    pub fn release_all(&mut self) -> Vec<InputEvent> {
        let mut out = Vec::with_capacity(self.keys.len() + self.buttons.len());
        for b in std::mem::take(&mut self.buttons) {
            if let Some(button) = MouseButton::from_u8(b) {
                out.push(InputEvent::MouseButton { button, down: false });
            }
        }
        let keys = std::mem::take(&mut self.keys);
        let (mods, plain): (Vec<u16>, Vec<u16>) = keys.into_iter().partition(|&k| crate::hid::is_modifier(k));
        for code in plain.into_iter().chain(mods) {
            out.push(InputEvent::Key { code, down: false, repeat: false, mods: Default::default() });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid;
    use stream_protocol::input::Modifiers;

    fn key(code: u16, down: bool) -> InputEvent {
        InputEvent::Key { code, down, repeat: false, mods: Modifiers::default() }
    }

    #[test]
    fn releases_everything_in_safe_order() {
        let mut p = PressedState::new();
        p.observe(&key(hid::LEFT_CTRL, true));
        p.observe(&key(hid::C, true));
        p.observe(&InputEvent::MouseButton { button: MouseButton::Left, down: true });
        let rel = p.release_all();
        assert_eq!(rel.len(), 3);
        assert!(matches!(rel[0], InputEvent::MouseButton { down: false, .. }));
        assert!(matches!(rel[1], InputEvent::Key { code, down: false, .. } if code == hid::C));
        assert!(matches!(rel[2], InputEvent::Key { code, down: false, .. } if code == hid::LEFT_CTRL));
        assert!(p.is_empty());
        assert!(p.release_all().is_empty());
    }

    #[test]
    fn up_events_clear() {
        let mut p = PressedState::new();
        p.observe(&key(hid::A, true));
        p.observe(&key(hid::A, false));
        assert!(p.is_empty());
    }
}
