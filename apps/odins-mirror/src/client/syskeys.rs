//! Sending system shortcuts (Windows key, Alt+Tab, Alt+Esc, Ctrl+Esc,
//! Ctrl+Shift+Esc, Alt+F4, Windows-key combinations) to the host instead of
//! this PC, while the viewer window is focused and the host allows it.
//!
//! Windows acts on these before a window ever sees them, so a low-level
//! keyboard hook takes them first: it swallows them and sends them on. Every
//! other key still goes through the window as usual. (Ctrl+Alt+Del can't be
//! intercepted by anything; the viewer sends it on request instead.)

#[cfg(windows)]
pub use imp::*;

#[cfg(not(windows))]
pub fn start(_keys: std::sync::Arc<super::held::Keys>) {}
#[cfg(not(windows))]
pub fn set_window(_hwnd: isize) {}
#[cfg(not(windows))]
pub fn set_enabled(_on: bool) {}

#[cfg(windows)]
mod imp {
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    use om_input::shortcuts::{is_system_shortcut, HID_LGUI, HID_RGUI};
    use om_proto::HidKey;
    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VIRTUAL_KEY, VK_CONTROL, VK_LWIN, VK_RWIN};
    use crate::client::held::Keys;
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetForegroundWindow, GetMessageW, SetWindowsHookExW, TranslateMessage, HC_ACTION,
        KBDLLHOOKSTRUCT, LLKHF_ALTDOWN, LLKHF_EXTENDED, LLKHF_INJECTED, MSG, WH_KEYBOARD_LL, WM_KEYDOWN, WM_SYSKEYDOWN,
    };

    static ENABLED: AtomicBool = AtomicBool::new(false);
    static WINDOW: AtomicIsize = AtomicIsize::new(0);
    static KEYS: OnceLock<Arc<Keys>> = OnceLock::new();

    /// Keys whose press we swallowed: their releases are swallowed too.
    #[derive(Default)]
    struct Taken(HashSet<u16>);

    impl Taken {
        /// Swallow this press? `shortcut`: it's one the host should get.
        /// `down_here`: this PC has the key down already, from a press it got
        /// before the viewer came to the front. It has to get the release as
        /// well, or the key would stay down here.
        fn press(&mut self, key: u16, shortcut: bool, down_here: bool) -> bool {
            let take = shortcut && !down_here;
            if take {
                self.0.insert(key);
            } else {
                // Its last release went unseen (the lock screen had it).
                self.0.remove(&key);
            }
            take
        }

        fn release(&mut self, key: u16) -> bool {
            self.0.remove(&key)
        }
    }

    fn taken() -> &'static Mutex<Taken> {
        static T: OnceLock<Mutex<Taken>> = OnceLock::new();
        T.get_or_init(Default::default)
    }

    /// Install the hook (once). Shortcuts go out through `keys` while enabled.
    pub fn start(keys: Arc<Keys>) {
        if KEYS.set(keys).is_err() {
            return;
        }
        let _ = std::thread::Builder::new().name("om-syskeys".into()).spawn(|| unsafe {
            if let Err(e) = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook), None, 0) {
                tracing::warn!("system shortcuts can't be sent to the host: {e}");
                return;
            }
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        });
    }

    /// The viewer window: shortcuts are only taken while it's in front.
    pub fn set_window(hwnd: isize) {
        WINDOW.store(hwnd, Ordering::Relaxed);
    }

    pub fn set_enabled(on: bool) {
        if ENABLED.swap(on, Ordering::Relaxed) != on {
            tracing::info!("system shortcuts {}", if on { "go to the host" } else { "stay on this PC" });
        }
    }

    unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            let down = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
            // Leave injected keys alone (including the host's, if this PC is
            // also being viewed).
            if info.flags.0 & LLKHF_INJECTED.0 == 0 && take(info, down) {
                return LRESULT(1);
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }

    /// Send this key to the host instead of this PC?
    unsafe fn take(info: &KBDLLHOOKSTRUCT, down: bool) -> bool {
        let Some(keys) = KEYS.get() else { return false };
        let sc = info.scanCode as u16 | if info.flags.0 & LLKHF_EXTENDED.0 != 0 { 0xE000 } else { 0 };
        let vk = info.vkCode as u16;
        let hid = om_input::keymap::windows_scancode_to_hid(sc).or(match vk {
            v if v == VK_LWIN.0 => Some(HID_LGUI),
            v if v == VK_RWIN.0 => Some(HID_RGUI),
            _ => None,
        });
        let Some(hid) = hid else { return false };
        let take = if down {
            // Presses only while the viewer is in front and the host takes
            // them; releases of keys we took always, or they'd stay held.
            let ours = WINDOW.load(Ordering::Relaxed);
            let here = ENABLED.load(Ordering::Relaxed) && ours != 0 && GetForegroundWindow().0 as isize == ours;
            let is_down = |vk: VIRTUAL_KEY| GetAsyncKeyState(vk.0 as i32) < 0;
            let gui = keys.is_held(HID_LGUI) || keys.is_held(HID_RGUI);
            let shortcut = here && is_system_shortcut(hid, info.flags.0 & LLKHF_ALTDOWN.0 != 0, is_down(VK_CONTROL), gui);
            // (In a hook, that's the key's state before this press.)
            taken().lock().unwrap().press(hid, shortcut, is_down(VIRTUAL_KEY(vk)))
        } else {
            taken().lock().unwrap().release(hid)
        };
        if take {
            keys.send(HidKey(hid), down);
        }
        take
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_press_and_its_release_go_to_the_same_computer() {
            let mut t = Taken::default();
            assert!(t.press(HID_LGUI, true, false));
            assert!(t.press(HID_LGUI, true, false), "repeating");
            assert!(t.release(HID_LGUI));
            // Pressed in another window, still down when the viewer comes up.
            assert!(!t.press(HID_LGUI, false, false));
            assert!(!t.press(HID_LGUI, true, true));
            assert!(!t.release(HID_LGUI));
            // The lock screen got the release: the next press starts afresh.
            assert!(t.press(HID_LGUI, true, false));
            assert!(!t.press(HID_LGUI, false, false));
            assert!(!t.release(HID_LGUI), "this PC got the press");
        }
    }
}
