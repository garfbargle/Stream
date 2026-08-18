//! Configurable modifier mapping between the client's physical keyboard
//! semantics and the host OS's expectations. Applied client-side, before
//! events go on the wire, so the host injects exactly what it receives.
//!
//! Example: DeX keyboard controlling a Mac with `PcToMac`:
//!   physical Ctrl  → remote Cmd   (so Ctrl+C copies)
//!   physical Meta  → remote Ctrl
//!   physical Alt   → remote Option (unchanged)

use crate::hid;
use serde::{Deserialize, Serialize};

/// Which physical modifier a slot maps to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mod {
    Ctrl,
    Alt,
    Shift,
    Meta,
}

/// A full mapping: where each physical modifier goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModMap {
    pub ctrl: Mod,
    pub alt: Mod,
    pub shift: Mod,
    pub meta: Mod,
}

/// Preset schemes; `Custom` mappings serialize as a plain `ModMap`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ModifierScheme {
    /// No remapping (PC-style client → PC-style host, or user preference).
    #[default]
    Identity,
    /// PC/Android/Linux client → macOS host: Ctrl↔Meta swapped so shortcuts feel native.
    PcToMac,
    /// macOS client → PC host: Cmd behaves as Ctrl.
    MacToPc,
}

impl ModifierScheme {
    pub fn map(self) -> ModMap {
        match self {
            ModifierScheme::Identity => ModMap { ctrl: Mod::Ctrl, alt: Mod::Alt, shift: Mod::Shift, meta: Mod::Meta },
            ModifierScheme::PcToMac => ModMap { ctrl: Mod::Meta, alt: Mod::Alt, shift: Mod::Shift, meta: Mod::Ctrl },
            ModifierScheme::MacToPc => ModMap { ctrl: Mod::Ctrl, alt: Mod::Alt, shift: Mod::Shift, meta: Mod::Ctrl },
        }
    }
}

impl ModMap {
    /// Remap a HID key code (modifier keys only; others pass through).
    /// Left/right sidedness is preserved.
    pub fn apply_key(&self, code: u16) -> u16 {
        let (m, right) = match code {
            hid::LEFT_CTRL => (Mod::Ctrl, false),
            hid::RIGHT_CTRL => (Mod::Ctrl, true),
            hid::LEFT_ALT => (Mod::Alt, false),
            hid::RIGHT_ALT => (Mod::Alt, true),
            hid::LEFT_SHIFT => (Mod::Shift, false),
            hid::RIGHT_SHIFT => (Mod::Shift, true),
            hid::LEFT_META => (Mod::Meta, false),
            hid::RIGHT_META => (Mod::Meta, true),
            _ => return code,
        };
        let target = match m {
            Mod::Ctrl => self.ctrl,
            Mod::Alt => self.alt,
            Mod::Shift => self.shift,
            Mod::Meta => self.meta,
        };
        match (target, right) {
            (Mod::Ctrl, false) => hid::LEFT_CTRL,
            (Mod::Ctrl, true) => hid::RIGHT_CTRL,
            (Mod::Alt, false) => hid::LEFT_ALT,
            (Mod::Alt, true) => hid::RIGHT_ALT,
            (Mod::Shift, false) => hid::LEFT_SHIFT,
            (Mod::Shift, true) => hid::RIGHT_SHIFT,
            (Mod::Meta, false) => hid::LEFT_META,
            (Mod::Meta, true) => hid::RIGHT_META,
        }
    }

    /// Remap a modifier bitfield (`Modifiers.0`).
    pub fn apply_mods(&self, mods: u8) -> u8 {
        use stream_protocol::input::Modifiers as M;
        let mut out = mods & !(M::CTRL | M::ALT | M::SHIFT | M::META);
        let mut set = |src_on: bool, target: Mod| {
            if src_on {
                out |= match target {
                    Mod::Ctrl => M::CTRL,
                    Mod::Alt => M::ALT,
                    Mod::Shift => M::SHIFT,
                    Mod::Meta => M::META,
                };
            }
        };
        set(mods & M::CTRL != 0, self.ctrl);
        set(mods & M::ALT != 0, self.alt);
        set(mods & M::SHIFT != 0, self.shift);
        set(mods & M::META != 0, self.meta);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stream_protocol::input::Modifiers as M;

    #[test]
    fn pc_to_mac_swaps_ctrl_meta() {
        let m = ModifierScheme::PcToMac.map();
        assert_eq!(m.apply_key(hid::LEFT_CTRL), hid::LEFT_META);
        assert_eq!(m.apply_key(hid::LEFT_META), hid::LEFT_CTRL);
        assert_eq!(m.apply_key(hid::RIGHT_CTRL), hid::RIGHT_META);
        assert_eq!(m.apply_key(hid::LEFT_ALT), hid::LEFT_ALT);
        assert_eq!(m.apply_key(hid::A), hid::A);
        assert_eq!(m.apply_mods(M::CTRL | M::SHIFT), M::META | M::SHIFT);
    }

    #[test]
    fn mac_to_pc_folds_cmd_into_ctrl() {
        let m = ModifierScheme::MacToPc.map();
        assert_eq!(m.apply_key(hid::LEFT_META), hid::LEFT_CTRL);
        assert_eq!(m.apply_mods(M::META), M::CTRL);
    }

    #[test]
    fn identity_is_noop() {
        let m = ModifierScheme::Identity.map();
        for k in [hid::LEFT_CTRL, hid::RIGHT_META, hid::A] {
            assert_eq!(m.apply_key(k), k);
        }
        assert_eq!(m.apply_mods(M::CTRL | M::META), M::CTRL | M::META);
    }
}
