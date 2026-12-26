//! Making sure a key a viewer let go of really came up.
//!
//! Windows drops injected input while something out of reach is in front (a
//! UAC prompt, the lock screen, a program running as administrator), and
//! doesn't say so. A release lost that way leaves the key held with nobody
//! pressing it. So each release is looked at again a moment later, once the
//! key's state can be seen, and repeated if the key is still down.

use std::time::{Duration, Instant};

use om_proto::{HidKey, InputEvent};

/// Between a release and looking at the key (it may go by way of the helper).
const LOOK_EVERY: Duration = Duration::from_millis(60);

/// Is this key down on this computer? None: can't tell now, because what's in
/// front is out of this process's reach (a UAC prompt, the lock screen, a
/// program running as administrator). Windows drops input injected then
/// without saying so. Other systems don't: there no key is ever left down.
pub fn key_down(key: HidKey) -> Option<bool> {
    #[cfg(windows)]
    return crate::platform::key_down(key);
    #[cfg(not(windows))]
    {
        let _ = key;
        Some(false)
    }
}

/// The user's own desktop is showing, not a UAC prompt or the lock screen
/// (no keys are seen there, so one let go there is never heard of).
pub fn desktop_showing() -> bool {
    #[cfg(windows)]
    return crate::platform::desktop_showing();
    #[cfg(not(windows))]
    true
}

#[derive(Default)]
pub struct Owed {
    keys: Vec<HidKey>,
    look_at: Option<Instant>,
}

impl Owed {
    /// `ev` has just been injected.
    pub fn injected(&mut self, ev: &InputEvent, now: Instant) {
        let InputEvent::Key { key, pressed } = *ev else { return };
        self.keys.retain(|k| *k != key);
        if !pressed {
            self.keys.push(key);
            self.look_at = Some(now + LOOK_EVERY);
        }
    }

    /// Everything `due` asked for has been repeated: that was the one time.
    pub fn repeated(&mut self, again: &[InputEvent]) {
        self.keys.retain(|k| !again.contains(&InputEvent::Key { key: *k, pressed: false }));
    }

    /// The releases to repeat. `down`: whether a key is down, None while that
    /// can't be told. Each is repeated only once, when it's sure to arrive:
    /// from then on the key is down because someone at the computer holds it.
    pub fn due(&mut self, now: Instant, down: impl Fn(HidKey) -> Option<bool>) -> Vec<InputEvent> {
        if self.keys.is_empty() || self.look_at.is_some_and(|at| now < at) {
            return Vec::new();
        }
        self.look_at = Some(now + LOOK_EVERY);
        let mut again = Vec::new();
        self.keys.retain(|key| match down(*key) {
            None => true,
            Some(still) => {
                if still {
                    again.push(InputEvent::Key { key: *key, pressed: false });
                }
                false
            }
        });
        again
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALT: HidKey = HidKey(0xE2);

    fn key(pressed: bool) -> InputEvent {
        InputEvent::Key { key: ALT, pressed }
    }

    #[test]
    fn a_lost_release_is_repeated_once_it_can_arrive() {
        let (mut o, t) = (Owed::default(), Instant::now());
        o.injected(&key(true), t);
        o.injected(&key(false), t);
        assert!(o.due(t, |_| Some(true)).is_empty(), "give it a moment");
        assert!(o.due(t + LOOK_EVERY, |_| None).is_empty(), "a UAC prompt is up");
        assert_eq!(o.due(t + LOOK_EVERY * 2, |_| Some(true)), vec![key(false)]);
        o.injected(&key(false), t + LOOK_EVERY * 2);
        o.repeated(&[key(false)]);
        assert!(o.due(t + LOOK_EVERY * 4, |_| Some(true)).is_empty(), "now it's someone at the computer");
    }

    #[test]
    fn nothing_is_repeated_when_it_came_up_or_was_pressed_again() {
        let (mut o, t) = (Owed::default(), Instant::now());
        o.injected(&key(false), t);
        assert!(o.due(t + LOOK_EVERY, |_| Some(false)).is_empty());
        assert!(o.due(t + LOOK_EVERY * 2, |_| Some(true)).is_empty());
        o.injected(&key(false), t);
        o.injected(&key(true), t);
        assert!(o.due(t + LOOK_EVERY, |_| Some(true)).is_empty());
    }
}
