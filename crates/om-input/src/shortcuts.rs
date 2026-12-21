//! System keyboard shortcuts (Windows key, Alt+Tab, Ctrl+Esc, Alt+F4…).
//!
//! The viewer sends them to the host when the host allows it; the host checks
//! too, with [`SystemKeyFilter`], so a viewer can't get them through when the
//! host has turned them off.

use om_proto::{HidKey, InputEvent};

pub const HID_TAB: u16 = 0x2B;
pub const HID_ESCAPE: u16 = 0x29;
pub const HID_F4: u16 = 0x3D;
pub const HID_LCTRL: u16 = 0xE0;
pub const HID_LSHIFT: u16 = 0xE1;
pub const HID_LALT: u16 = 0xE2;
pub const HID_LGUI: u16 = 0xE3;
pub const HID_RCTRL: u16 = 0xE4;
pub const HID_RALT: u16 = 0xE6;
pub const HID_RGUI: u16 = 0xE7;

pub fn is_gui(hid: u16) -> bool {
    hid == HID_LGUI || hid == HID_RGUI
}

/// Is pressing `hid` with these modifiers held a system shortcut?
pub fn is_system_shortcut(hid: u16, alt: bool, ctrl: bool, gui: bool) -> bool {
    is_gui(hid) || gui || (alt && matches!(hid, HID_TAB | HID_ESCAPE | HID_F4)) || (ctrl && hid == HID_ESCAPE)
}

/// Drops system shortcuts from one viewer's key events (host side) while
/// `block` is set. Tracks held keys either way, so a key pressed while they
/// were allowed can still be released after they're turned off.
#[derive(Default)]
pub struct SystemKeyFilter {
    held: std::collections::HashSet<u16>,
}

impl SystemKeyFilter {
    pub fn allow(&mut self, ev: &InputEvent, block: bool) -> bool {
        let InputEvent::Key { key: HidKey(k), pressed } = *ev else { return true };
        if !pressed {
            return self.held.remove(&k) || !block;
        }
        let alt = self.held.contains(&HID_LALT) || self.held.contains(&HID_RALT);
        let ctrl = self.held.contains(&HID_LCTRL) || self.held.contains(&HID_RCTRL);
        if block && is_system_shortcut(k, alt, ctrl, false) {
            return false;
        }
        self.held.insert(k);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(k: u16, pressed: bool) -> InputEvent {
        InputEvent::Key { key: HidKey(k), pressed }
    }

    #[test]
    fn blocks_shortcuts_but_not_typing() {
        let mut f = SystemKeyFilter::default();
        assert!(!f.allow(&key(HID_LGUI, true), true), "Windows key");
        assert!(!f.allow(&key(HID_LGUI, false), true), "its release never got through either");
        assert!(f.allow(&key(HID_LALT, true), true));
        assert!(!f.allow(&key(HID_TAB, true), true), "Alt+Tab");
        assert!(!f.allow(&key(HID_TAB, false), true));
        assert!(!f.allow(&key(HID_F4, true), true), "Alt+F4");
        assert!(f.allow(&key(HID_LALT, false), true));
        assert!(f.allow(&key(HID_TAB, true), true), "plain Tab is fine");
        assert!(f.allow(&key(HID_TAB, false), true));
        assert!(f.allow(&key(HID_RCTRL, true), true));
        assert!(!f.allow(&key(HID_ESCAPE, true), true), "Ctrl+Esc");
        assert!(f.allow(&key(0x04, true), true), "Ctrl+A");
        assert!(f.allow(&key(0x04, false), true));
        assert!(f.allow(&InputEvent::MouseMoveRel { dx: 1, dy: 1 }, true));
    }

    #[test]
    fn release_after_turning_off() {
        let mut f = SystemKeyFilter::default();
        assert!(f.allow(&key(HID_LGUI, true), false), "allowed while on");
        assert!(f.allow(&key(HID_LGUI, false), true), "its release still goes through");
    }
}
