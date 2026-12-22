//! A viewer's mouse and keys, as fingers and typing on this phone.
//!
//! The left button is a finger where the pointer is; the wheel moves what's
//! under it; right-click is Back and the middle button Home. Of the keys,
//! Escape is Back, the Windows key Home and Alt+Tab the recent apps.

use om_input::keymap::char_to_hid;
use om_input::ScreenMap;
use om_proto::{InputEvent, MouseButton};

use crate::phone::{Button, Do, Finger};

/// One notch of a wheel, of the screen's height.
const NOTCH: f32 = 0.07;

const SHIFT: i32 = 1;
const ALT: i32 = 2;
const CTRL: i32 = 0x1000;
const META: i32 = 0x10000;

pub struct Hands<F: FnMut(Do)> {
    act: F,
    at: (f32, f32),
    /// Modifiers held down (Android's bits).
    held: i32,
    caps: bool,
    /// The Windows key is down and nothing else was pressed since.
    home: bool,
}

fn modifier(k: u16) -> Option<i32> {
    Some(match k {
        0xE0 | 0xE4 => CTRL,
        0xE1 | 0xE5 => SHIFT,
        0xE2 | 0xE6 => ALT,
        0xE3 | 0xE7 => META,
        _ => return None,
    })
}

/// What a US keyboard types with this key.
fn character(k: u16, shift: bool) -> Option<char> {
    (' '..='~').find(|c| char_to_hid(*c).is_some_and(|(h, s)| h.0 == k && (s == shift || *c == ' ')))
}

/// Android's code for a key.
fn code(k: u16) -> Option<i32> {
    Some(match k {
        0x04..=0x1D => 29 + (k as i32 - 0x04),
        0x1E..=0x26 => 8 + (k as i32 - 0x1E),
        0x27 => 7,
        0x28 | 0x58 => 66, // Enter
        0x2A => 67,        // Backspace
        0x2B => 61,        // Tab
        0x2C => 62,
        0x2D => 69,
        0x2E => 70,
        0x2F => 71,
        0x30 => 72,
        0x31 => 73,
        0x33 => 74,
        0x34 => 75,
        0x35 => 68,
        0x36 => 55,
        0x37 => 56,
        0x38 => 76,
        0x3A..=0x45 => 131 + (k as i32 - 0x3A), // F1..F12
        0x49 => 124,
        0x4A => 122,
        0x4B => 92,
        0x4C => 112,
        0x4D => 123,
        0x4E => 93,
        0x4F => 22,
        0x50 => 21,
        0x51 => 20,
        0x52 => 19,
        _ => return None,
    })
}

impl<F: FnMut(Do)> Hands<F> {
    pub fn new(act: F) -> Self {
        Self { act, at: (0.5, 0.5), held: 0, caps: false, home: false }
    }

    pub fn event(&mut self, ev: &InputEvent, map: &ScreenMap) {
        match *ev {
            InputEvent::MouseMoveAbs { x, y } => self.move_to(x, y),
            InputEvent::MouseMoveRel { dx, dy } => {
                let (w, h) = (map.monitor.w.max(1.0) as f32, map.monitor.h.max(1.0) as f32);
                self.move_to(self.at.0 + dx as f32 / w, self.at.1 + dy as f32 / h);
            }
            InputEvent::MouseButton { button: MouseButton::Left, pressed } => {
                (self.act)(Do::Touch(if pressed { Finger::Down } else { Finger::Up }, self.at.0, self.at.1));
            }
            InputEvent::MouseButton { button, pressed: true } => match button {
                MouseButton::Right | MouseButton::Back => (self.act)(Do::Press(Button::Back)),
                MouseButton::Middle => (self.act)(Do::Press(Button::Home)),
                MouseButton::Left | MouseButton::Forward => {}
            },
            InputEvent::MouseButton { .. } => {}
            InputEvent::Scroll { dx, dy } => {
                // Wheel up shows what's above, as pulling the page down does.
                let across = map.monitor.h as f32 / map.monitor.w.max(1.0) as f32;
                (self.act)(Do::Scroll { x: self.at.0, y: self.at.1, dx: -dx * NOTCH * across, dy: dy * NOTCH });
            }
            InputEvent::Text('\n') => self.tap(0x28),
            InputEvent::Text('\t') => self.tap(0x2B),
            InputEvent::Text(c) => self.text(c),
            InputEvent::Key { key, pressed } => self.key(key.0, pressed),
        }
    }

    fn move_to(&mut self, x: f32, y: f32) {
        self.at = (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0));
        // Only a finger that's down goes anywhere.
        (self.act)(Do::Touch(Finger::Move, self.at.0, self.at.1));
    }

    fn text(&mut self, c: char) {
        (self.act)(Do::Text(c.encode_utf8(&mut [0; 4])));
    }

    fn tap(&mut self, k: u16) {
        self.key(k, true);
        self.key(k, false);
    }

    fn key(&mut self, k: u16, pressed: bool) {
        if let Some(m) = modifier(k) {
            if pressed {
                self.home = m == META && self.held == 0;
                self.held |= m;
            } else {
                self.held &= !m;
                if m == META && std::mem::take(&mut self.home) {
                    (self.act)(Do::Press(Button::Home));
                }
            }
            return;
        }
        self.home = false;
        let plain = self.held & !SHIFT == 0;
        match k {
            0x29 if pressed => (self.act)(Do::Press(Button::Back)),
            0x39 if pressed => self.caps = !self.caps,
            0x29 | 0x39 => {}
            0x2B if self.held & ALT != 0 => {
                if pressed {
                    (self.act)(Do::Press(Button::Recents));
                }
            }
            _ => {
                let shift = self.held & SHIFT != 0;
                if let Some(c) = character(k, shift).filter(|_| plain) {
                    if pressed {
                        let c = match self.caps && c.is_ascii_alphabetic() {
                            true if shift => c.to_ascii_lowercase(),
                            true => c.to_ascii_uppercase(),
                            false => c,
                        };
                        self.text(c);
                    }
                } else if let Some(code) = code(k) {
                    (self.act)(Do::Key { code, meta: self.held, down: pressed });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use om_input::Rect;
    use om_proto::HidKey;

    fn did(evs: &[InputEvent]) -> Vec<String> {
        let r = Rect { x: 0.0, y: 0.0, w: 1000.0, h: 2000.0 };
        let map = ScreenMap { monitor: r, desktop: r };
        let mut out = Vec::new();
        let mut h = Hands::new(|d| out.push(format!("{d:?}")));
        for e in evs {
            h.event(e, &map);
        }
        drop(h);
        out
    }

    fn key(k: u16, pressed: bool) -> InputEvent {
        InputEvent::Key { key: HidKey(k), pressed }
    }

    #[test]
    fn keys_type_what_they_say() {
        let shifted = [key(0xE1, true), key(0x04, true), key(0x04, false), key(0x1E, true), key(0xE1, false), key(0x04, true), key(0x2C, true)];
        assert_eq!(did(&shifted), [r#"Text("A")"#, r#"Text("!")"#, r#"Text("a")"#, r#"Text(" ")"#]);
        assert_eq!(did(&[InputEvent::Text('£')]), [r#"Text("£")"#]);
        // Caps Lock, and Shift undoing it.
        assert_eq!(did(&[key(0x39, true), key(0x39, false), key(0x04, true), key(0xE1, true), key(0x04, true)]), [r#"Text("A")"#, r#"Text("a")"#]);
    }

    #[test]
    fn shortcuts_are_keys() {
        let copy = [key(0xE0, true), key(0x06, true), key(0x06, false), key(0xE0, false)];
        assert_eq!(did(&copy), ["Key { code: 31, meta: 4096, down: true }", "Key { code: 31, meta: 4096, down: false }"]);
    }

    #[test]
    fn a_phones_own_buttons() {
        assert_eq!(did(&[key(0x29, true), key(0x29, false)]), ["Press(Back)"]);
        assert_eq!(did(&[key(0xE3, true), key(0xE3, false)]), ["Press(Home)"]);
        assert_eq!(did(&[key(0xE2, true), key(0x2B, true), key(0x2B, false), key(0xE2, false)]), ["Press(Recents)"]);
        // Windows key with something else isn't Home.
        assert!(!did(&[key(0xE3, true), key(0x04, true), key(0x04, false), key(0xE3, false)]).contains(&"Press(Home)".to_string()));
        let right = |pressed| InputEvent::MouseButton { button: MouseButton::Right, pressed };
        assert_eq!(did(&[right(true), right(false)]), ["Press(Back)"]);
    }

    #[test]
    fn clicks_land_where_the_pointer_is() {
        let left = |pressed| InputEvent::MouseButton { button: MouseButton::Left, pressed };
        let evs = [InputEvent::MouseMoveAbs { x: 0.25, y: 0.5 }, left(true), InputEvent::MouseMoveRel { dx: 250, dy: 500 }, left(false)];
        assert_eq!(did(&evs), ["Touch(Move, 0.25, 0.5)", "Touch(Down, 0.25, 0.5)", "Touch(Move, 0.5, 0.75)", "Touch(Up, 0.5, 0.75)"]);
        // Wheel up: the page is pulled down.
        assert_eq!(did(&[InputEvent::Scroll { dx: 0.0, dy: 1.0 }]), ["Scroll { x: 0.5, y: 0.5, dx: -0.0, dy: 0.07 }"]);
    }
}
