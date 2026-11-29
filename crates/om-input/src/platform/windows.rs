use std::sync::OnceLock;
use std::sync::Mutex;

use anyhow::{anyhow, Result};
use om_proto::{InputEvent, MouseButton};
use windows::Win32::Foundation::{LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use super::{ActivityFn, Injector, ScreenMap};
use crate::{keymap, HostActivity, INJECTED_MARKER};

/// Make coordinates physical pixels everywhere. Safe to call repeatedly.
pub fn ensure_dpi_aware() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

// ---------------------------------------------------------------- monitor

struct HookState {
    cb: ActivityFn,
    /// Last cursor position seen from *any* source, so deltas of physical events
    /// aren't inflated by jumps caused by our own injected moves.
    last_pt: Mutex<Option<POINT>>,
}

static HOOK: OnceLock<HookState> = OnceLock::new();

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        if let Some(state) = HOOK.get() {
            let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
            let ours = info.dwExtraInfo == INJECTED_MARKER;
            let msg = wparam.0 as u32;
            let act = match msg {
                WM_MOUSEMOVE => {
                    let mut last = state.last_pt.lock().unwrap();
                    let prev = last.replace(info.pt);
                    prev.map(|p| HostActivity::Motion {
                        dx: (info.pt.x - p.x) as f64,
                        dy: (info.pt.y - p.y) as f64,
                    })
                }
                WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => {
                    Some(HostActivity::Button)
                }
                WM_MOUSEWHEEL | WM_MOUSEHWHEEL => Some(HostActivity::Scroll),
                _ => None,
            };
            if !ours {
                if let Some(a) = act {
                    (state.cb)(a);
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        if let Some(state) = HOOK.get() {
            let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            let msg = wparam.0 as u32;
            if info.dwExtraInfo != INJECTED_MARKER && (msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN) {
                (state.cb)(HostActivity::Key);
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

pub fn spawn_host_monitor(cb: ActivityFn) -> Result<Vec<std::thread::JoinHandle<()>>> {
    HOOK.set(HookState { cb, last_pt: Mutex::new(None) })
        .map_err(|_| anyhow!("host monitor already running"))?;
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();
    let t = std::thread::Builder::new().name("om-input-hook".into()).spawn(move || unsafe {
        // Low-level hooks are called on the installing thread's message loop.
        let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), None, 0);
        let kbd = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), None, 0);
        match (mouse, kbd) {
            (Ok(_), Ok(_)) => {
                let _ = ready_tx.send(Ok(()));
            }
            (m, k) => {
                let _ = ready_tx.send(Err(anyhow!("SetWindowsHookExW failed: {:?} {:?}", m.err(), k.err())));
                return;
            }
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    })?;
    ready_rx.recv()??;
    Ok(vec![t])
}

// ---------------------------------------------------------------- injector

struct WinInjector;

pub fn create_injector() -> Result<Box<dyn Injector>> {
    ensure_dpi_aware();
    Ok(Box::new(WinInjector))
}

fn mouse_input(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: INJECTED_MARKER,
            },
        },
    }
}

fn send(inputs: &[INPUT]) -> Result<()> {
    let n = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if n as usize != inputs.len() {
        // Typically UIPI: the foreground window belongs to an elevated process.
        return Err(anyhow!("SendInput injected {n}/{} events (run host elevated to control admin windows)", inputs.len()));
    }
    Ok(())
}

impl Injector for WinInjector {
    fn inject(&mut self, ev: &InputEvent, map: &ScreenMap) -> Result<()> {
        match *ev {
            InputEvent::MouseMoveAbs { x, y } => {
                let (gx, gy) = map.to_global(x, y);
                let (vx, vy, vw, vh) = unsafe {
                    (
                        GetSystemMetrics(SM_XVIRTUALSCREEN) as f64,
                        GetSystemMetrics(SM_YVIRTUALSCREEN) as f64,
                        GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2) as f64,
                        GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2) as f64,
                    )
                };
                let ax = ((gx - vx) * 65535.0 / (vw - 1.0)).round() as i32;
                let ay = ((gy - vy) * 65535.0 / (vh - 1.0)).round() as i32;
                send(&[mouse_input(ax, ay, 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK)])
            }
            InputEvent::MouseMoveRel { dx, dy } => send(&[mouse_input(dx, dy, 0, MOUSEEVENTF_MOVE)]),
            InputEvent::MouseButton { button, pressed } => {
                let (flags, data) = match (button, pressed) {
                    (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                    (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
                    (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                    (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
                    (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                    (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                    (MouseButton::Back, true) => (MOUSEEVENTF_XDOWN, XBUTTON1 as i32),
                    (MouseButton::Back, false) => (MOUSEEVENTF_XUP, XBUTTON1 as i32),
                    (MouseButton::Forward, true) => (MOUSEEVENTF_XDOWN, XBUTTON2 as i32),
                    (MouseButton::Forward, false) => (MOUSEEVENTF_XUP, XBUTTON2 as i32),
                };
                send(&[mouse_input(0, 0, data, flags)])
            }
            InputEvent::Scroll { dx, dy } => {
                let mut v = Vec::with_capacity(2);
                if dy != 0.0 {
                    v.push(mouse_input(0, 0, (dy * WHEEL_DELTA as f32) as i32, MOUSEEVENTF_WHEEL));
                }
                if dx != 0.0 {
                    v.push(mouse_input(0, 0, (dx * WHEEL_DELTA as f32) as i32, MOUSEEVENTF_HWHEEL));
                }
                if v.is_empty() { Ok(()) } else { send(&v) }
            }
            InputEvent::Key { key, pressed } => {
                let Some(sc) = keymap::hid_to_windows_scancode(key.0) else {
                    tracing::debug!("no Windows scancode for HID {:#x}", key.0);
                    return Ok(());
                };
                let mut flags = KEYEVENTF_SCANCODE;
                if sc & 0xFF00 == 0xE000 {
                    flags |= KEYEVENTF_EXTENDEDKEY;
                }
                if !pressed {
                    flags |= KEYEVENTF_KEYUP;
                }
                send(&[INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: sc & 0xFF,
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: INJECTED_MARKER,
                        },
                    },
                }])
            }
        }
    }
}
