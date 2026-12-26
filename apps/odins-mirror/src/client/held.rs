//! The keys the host has down for us.
//!
//! A release only gets here while the viewer is in front: press Alt, switch to
//! another window and let go there, and the host would keep Alt held. So when
//! the viewer stops hearing the keyboard, everything it had down is let go.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use om_proto::{ClientMsg, HidKey, InputEvent};
use tokio::sync::mpsc::UnboundedSender;

pub struct Keys {
    net: UnboundedSender<ClientMsg>,
    held: Mutex<BTreeSet<u16>>,
}

impl Keys {
    pub fn new(net: UnboundedSender<ClientMsg>) -> Arc<Self> {
        let keys = Arc::new(Self { net, held: Mutex::default() });
        // A UAC prompt or the lock screen takes the keyboard without the
        // window always being told that it lost it.
        if cfg!(windows) {
            let watched = Arc::downgrade(&keys);
            let _ = std::thread::Builder::new().name("om-held-keys".into()).spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_millis(200));
                let Some(keys) = watched.upgrade() else { return };
                if keys.any() && !om_input::desktop_showing() {
                    keys.let_go();
                }
            });
        }
        keys
    }

    fn any(&self) -> bool {
        !self.held.lock().unwrap().is_empty()
    }

    /// (Only the Windows shortcut hook asks.)
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn is_held(&self, key: u16) -> bool {
        self.held.lock().unwrap().contains(&key)
    }

    // (Sent with the lock held, so the host hears of them in the same order.)
    pub fn send(&self, key: HidKey, pressed: bool) {
        let mut held = self.held.lock().unwrap();
        if pressed {
            held.insert(key.0);
        } else {
            held.remove(&key.0);
        }
        let _ = self.net.send(ClientMsg::Input { ev: InputEvent::Key { key, pressed }, pointer: None });
    }

    /// Release everything.
    pub fn let_go(&self) {
        let mut held = self.held.lock().unwrap();
        if !held.is_empty() {
            tracing::debug!("the viewer lost the keyboard: letting go of {held:x?}");
        }
        for key in std::mem::take(&mut *held) {
            let ev = InputEvent::Key { key: HidKey(key), pressed: false };
            let _ = self.net.send(ClientMsg::Input { ev, pointer: None });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn losing_the_keyboard_lets_go_of_what_is_held() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let keys = Keys::new(tx);
        let (a, alt, win) = (HidKey(0x04), HidKey(0xE2), HidKey(0xE3));
        for (k, pressed) in [(a, true), (a, false), (alt, true), (win, true)] {
            keys.send(k, pressed);
        }
        keys.let_go();
        keys.let_go();
        let mut got = Vec::new();
        while let Ok(ClientMsg::Input { ev: InputEvent::Key { key, pressed }, .. }) = rx.try_recv() {
            got.push((key, pressed));
        }
        assert_eq!(got, [(a, true), (a, false), (alt, true), (win, true), (alt, false), (win, false)]);
        assert!(!keys.is_held(alt.0));
    }
}
