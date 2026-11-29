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
pub fn start(_tx: tokio::sync::mpsc::UnboundedSender<om_proto::ClientMsg>) {}
#[cfg(not(windows))]
pub fn set_window(_hwnd: isize) {}
#[cfg(not(windows))]
pub fn set_enabled(_on: bool) {}

#[cfg(windows)]
mod imp {
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    use std::sync::{Mutex, OnceLock};

    use om_input::shortcuts::is_system_shortcut;
    use om_proto::{ClientMsg, HidKey, InputEvent};
    use tokio::sync::mpsc::UnboundedSender;
    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_LWIN, VK_RWIN};
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetForegroundWindow, GetMessageW, SetWindowsHookExW, TranslateMessage, HC_ACTION,
        KBDLLHOOKSTRUCT, LLKHF_ALTDOWN, LLKHF_EXTENDED, LLKHF_INJECTED, MSG, WH_KEYBOARD_LL, WM_KEYDOWN, WM_SYSKEYDOWN,
    };

    static ENABLED: AtomicBool = AtomicBool::new(false);
    static WINDOW: AtomicIsize = AtomicIsize::new(0);
    static TX: OnceLock<UnboundedSender<ClientMsg>> = OnceLock::new();

    struct State {
        /// Keys whose press we swallowed: their releases are swallowed too.
        taken: HashSet<u16>,
        win_held: bool,
    }

    fn state() -> &'static Mutex<State> {
        static S: OnceLock<Mutex<State>> = OnceLock::new();
        S.get_or_init(|| Mutex::new(State { taken: HashSet::new(), win_held: false }))
    }

    /// Install the hook (once). Shortcuts go out on `tx` while enabled.
    pub fn start(tx: UnboundedSender<ClientMsg>) {
        if TX.set(tx).is_err() {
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

    fn send(hid: u16, pressed: bool) {
        if let Some(tx) = TX.get() {
            let _ = tx.send(ClientMsg::Input { ev: InputEvent::Key { key: HidKey(hid), pressed }, pointer: None });
        }
    }

    unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 && ENABLED.load(Ordering::Relaxed) {
            let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            let ours = WINDOW.load(Ordering::Relaxed);
            let down = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
            // Presses only while the viewer is in front; releases of keys we
            // took always (or the host would keep them held).
            let focused = ours != 0 && GetForegroundWindow().0 as isize == ours;
            // Leave injected keys alone (including the host's, if this PC is
            // also being viewed).
            if (focused || !down) && info.flags.0 & LLKHF_INJECTED.0 == 0 {
                let sc = info.scanCode as u16 | if info.flags.0 & LLKHF_EXTENDED.0 != 0 { 0xE000 } else { 0 };
                let vk = info.vkCode as u16;
                let hid = om_input::keymap::windows_scancode_to_hid(sc).or(match vk {
                    v if v == VK_LWIN.0 => Some(om_input::shortcuts::HID_LGUI),
                    v if v == VK_RWIN.0 => Some(om_input::shortcuts::HID_RGUI),
                    _ => None,
                });
                if let Some(hid) = hid {
                    let mut st = state().lock().unwrap();
                    let is_win = vk == VK_LWIN.0 || vk == VK_RWIN.0;
                    let take = if down {
                        let alt = info.flags.0 & LLKHF_ALTDOWN.0 != 0;
                        let ctrl = GetAsyncKeyState(VK_CONTROL.0 as i32) < 0;
                        is_win || st.win_held || is_system_shortcut(hid, alt, ctrl, false)
                    } else {
                        st.taken.contains(&hid)
                    };
                    if take {
                        if is_win {
                            st.win_held = down;
                        }
                        if down {
                            st.taken.insert(hid);
                        } else {
                            st.taken.remove(&hid);
                        }
                        drop(st);
                        send(hid, down);
                        return LRESULT(1);
                    }
                }
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }
}
