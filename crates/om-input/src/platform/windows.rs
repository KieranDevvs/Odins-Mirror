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

/// Watch the host's physical input. Raw Input first: it sees each device's
/// own events and, unlike low-level hooks, sits outside the input path, so it
/// never delays anyone's mouse (ours or the host user's). Hooks are the
/// fallback.
pub fn spawn_host_monitor(cb: ActivityFn) -> Result<Vec<std::thread::JoinHandle<()>>> {
    let raw_cb = cb.clone();
    match raw::spawn(
        raw::Devices { mouse: true, keyboard: true },
        Box::new(move |ev, injected| {
            if injected {
                return;
            }
            raw_cb(match ev {
                // Tablets and remote-desktop pointers report positions:
                // count any as real movement.
                raw::RawEvent::Motion { absolute: true, .. } => HostActivity::Motion { dx: 10.0, dy: 0.0 },
                raw::RawEvent::Motion { dx, dy, .. } => HostActivity::Motion { dx: dx as f64, dy: dy as f64 },
                raw::RawEvent::Button => HostActivity::Button,
                raw::RawEvent::Wheel => HostActivity::Scroll,
                raw::RawEvent::Key => HostActivity::Key,
            })
        }),
    ) {
        Ok(t) => return Ok(vec![t]),
        Err(e) => tracing::warn!("raw input unavailable ({e:#}); watching the host's mouse with hooks instead"),
    }
    spawn_hook_monitor(cb)
}

fn spawn_hook_monitor(cb: ActivityFn) -> Result<Vec<std::thread::JoinHandle<()>>> {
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

// ---------------------------------------------------------------- raw input

/// Windows Raw Input on a thread of its own: device-level mouse counts (before
/// pointer acceleration) the moment they arrive, never waiting on a window's
/// drawing. One registration per process per device type: this replaces
/// winit's (only its `DeviceEvent`s for that type stop).
pub mod raw {
    use std::cell::RefCell;

    use anyhow::{anyhow, Result};
    use windows::core::w;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::*;
    use windows::Win32::UI::WindowsAndMessaging::*;

    #[derive(Debug, Clone, Copy, PartialEq)]
    pub enum RawEvent {
        /// Counts moved; `absolute`: the device reports positions instead
        /// (tablets, remote desktop), and dx/dy are that position.
        Motion { dx: i32, dy: i32, absolute: bool },
        Button,
        Wheel,
        Key,
    }

    #[derive(Debug, Clone, Copy)]
    pub struct Devices {
        pub mouse: bool,
        pub keyboard: bool,
    }

    /// Called on the raw input thread with each event and whether it was
    /// synthesised (SendInput and the like) rather than from a device.
    pub type RawFn = Box<dyn Fn(RawEvent, bool) + Send + 'static>;

    thread_local! {
        static CALLBACK: RefCell<Option<RawFn>> = const { RefCell::new(None) };
    }

    const RI_MOUSE_BUTTON_DOWNS: u16 = 0x0001 | 0x0004 | 0x0010 | 0x0040 | 0x0100;
    const RI_MOUSE_WHEEL: u16 = 0x0400;
    const RI_MOUSE_HWHEEL: u16 = 0x0800;
    const RI_KEY_BREAK: u16 = 1;
    const TIMER_REREGISTER: usize = 1;

    fn register(hwnd: HWND, d: Devices) -> Result<()> {
        let mut list = Vec::new();
        if d.mouse {
            list.push(RAWINPUTDEVICE { usUsagePage: 0x01, usUsage: 0x02, dwFlags: RIDEV_INPUTSINK, hwndTarget: hwnd });
        }
        if d.keyboard {
            list.push(RAWINPUTDEVICE { usUsagePage: 0x01, usUsage: 0x06, dwFlags: RIDEV_INPUTSINK, hwndTarget: hwnd });
        }
        unsafe { RegisterRawInputDevices(&list, std::mem::size_of::<RAWINPUTDEVICE>() as u32) }
            .map_err(|e| anyhow!("RegisterRawInputDevices: {e}"))
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_INPUT => {
                let mut raw = RAWINPUT::default();
                let mut size = std::mem::size_of::<RAWINPUT>() as u32;
                let got = unsafe {
                    GetRawInputData(
                        HRAWINPUT(lparam.0 as *mut _),
                        RID_INPUT,
                        Some(&mut raw as *mut RAWINPUT as *mut _),
                        &mut size,
                        std::mem::size_of::<RAWINPUTHEADER>() as u32,
                    )
                };
                if got != u32::MAX && got > 0 {
                    // Input from SendInput has no device.
                    let injected = raw.header.hDevice.is_invalid();
                    let mut events = [None, None];
                    if raw.header.dwType == RIM_TYPEMOUSE.0 {
                        let m = unsafe { raw.data.mouse };
                        let buttons = unsafe { m.Anonymous.Anonymous.usButtonFlags };
                        let absolute = m.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 != 0;
                        if m.lLastX != 0 || m.lLastY != 0 || absolute {
                            events[0] = Some(RawEvent::Motion { dx: m.lLastX, dy: m.lLastY, absolute });
                        }
                        if buttons & RI_MOUSE_BUTTON_DOWNS != 0 {
                            events[1] = Some(RawEvent::Button);
                        } else if buttons & (RI_MOUSE_WHEEL | RI_MOUSE_HWHEEL) != 0 {
                            events[1] = Some(RawEvent::Wheel);
                        }
                    } else if raw.header.dwType == RIM_TYPEKEYBOARD.0 {
                        let k = unsafe { raw.data.keyboard };
                        if k.Flags & RI_KEY_BREAK == 0 {
                            events[0] = Some(RawEvent::Key);
                        }
                    }
                    CALLBACK.with(|cb| {
                        if let Some(cb) = cb.borrow().as_ref() {
                            for ev in events.into_iter().flatten() {
                                cb(ev, injected);
                            }
                        }
                    });
                }
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    /// Start reading raw input for `devices` on a new thread.
    pub fn spawn(devices: Devices, cb: RawFn) -> Result<std::thread::JoinHandle<()>> {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();
        let t = std::thread::Builder::new().name("om-raw-input".into()).spawn(move || unsafe {
            CALLBACK.with(|c| *c.borrow_mut() = Some(cb));
            let class = w!("OdinsMirrorRawInput");
            let instance = GetModuleHandleW(None).unwrap_or_default();
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wndproc),
                hInstance: instance.into(),
                lpszClassName: class,
                ..Default::default()
            };
            // Fails harmlessly if another thread registered it already.
            RegisterClassExW(&wc);
            // A hidden window that never shows or takes focus (message-only
            // windows don't reliably get background raw input).
            let hwnd = match CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                class,
                w!(""),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance.into()),
                None,
            ) {
                Ok(h) => h,
                Err(e) => {
                    let _ = ready_tx.send(Err(anyhow!("CreateWindowExW: {e}")));
                    return;
                }
            };
            if let Err(e) = register(hwnd, devices) {
                let _ = ready_tx.send(Err(e));
                let _ = DestroyWindow(hwnd);
                return;
            }
            let _ = ready_tx.send(Ok(()));
            // Something else in the process (a toolkit creating its event
            // loop) may register later and take raw input over: take it back.
            SetTimer(Some(hwnd), TIMER_REREGISTER, 1000, None);
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                if msg.message == WM_TIMER && msg.wParam.0 == TIMER_REREGISTER {
                    let _ = register(hwnd, devices);
                    continue;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        })?;
        ready_rx.recv().map_err(|_| anyhow!("raw input thread ended"))??;
        Ok(t)
    }
}

// ---------------------------------------------------------------- injector

struct WinInjector;

pub fn desktop_showing() -> bool {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::StationsAndDesktops::*;
    unsafe {
        let Ok(desk) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) else { return false };
        let mut name = [0u16; 64];
        let size = std::mem::size_of_val(&name) as u32;
        let got = GetUserObjectInformationW(HANDLE(desk.0), UOI_NAME, Some(name.as_mut_ptr() as *mut _), size, None);
        let _ = CloseDesktop(desk);
        let len = name.iter().position(|c| *c == 0).unwrap_or(name.len());
        got.is_ok() && String::from_utf16_lossy(&name[..len]).eq_ignore_ascii_case("Default")
    }
}

/// How privileged a process is (its integrity level); None if it won't say.
fn integrity(process: windows::Win32::Foundation::HANDLE) -> Option<u32> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::*;
    use windows::Win32::System::Threading::OpenProcessToken;
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token).ok()?;
        // u64s, for the alignment TOKEN_MANDATORY_LABEL needs.
        let mut buf = [0u64; 16];
        let mut len = 0;
        let got = GetTokenInformation(token, TokenIntegrityLevel, Some(buf.as_mut_ptr() as *mut _), std::mem::size_of_val(&buf) as u32, &mut len);
        let _ = CloseHandle(token);
        got.ok()?;
        let sid = (*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL)).Label.Sid;
        let last = (*GetSidSubAuthorityCount(sid)).checked_sub(1)?;
        Some(*GetSidSubAuthority(sid, last as u32))
    }
}

/// The window in front takes input from this process.
fn front_in_reach() -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid));
        if pid == 0 {
            return true; // nothing in front
        }
        let Ok(p) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return false };
        let theirs = integrity(p);
        let _ = CloseHandle(p);
        theirs.is_some_and(|t| integrity(GetCurrentProcess()).is_some_and(|ours| t <= ours))
    }
}

pub fn key_down(key: om_proto::HidKey) -> Option<bool> {
    if !desktop_showing() || !front_in_reach() {
        return None;
    }
    let sc = keymap::hid_to_windows_scancode(key.0)?;
    unsafe {
        let vk = MapVirtualKeyW(sc as u32, MAPVK_VSC_TO_VK_EX);
        Some(vk != 0 && GetAsyncKeyState(vk as i32) < 0)
    }
}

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
            InputEvent::Text(c) => {
                let mut units = [0u16; 2];
                let mut v = Vec::with_capacity(4);
                for &unit in c.encode_utf16(&mut units).iter() {
                    for up in [KEYBD_EVENT_FLAGS(0), KEYEVENTF_KEYUP] {
                        v.push(INPUT {
                            r#type: INPUT_KEYBOARD,
                            Anonymous: INPUT_0 {
                                ki: KEYBDINPUT {
                                    wVk: VIRTUAL_KEY(0),
                                    wScan: unit,
                                    dwFlags: KEYEVENTF_UNICODE | up,
                                    time: 0,
                                    dwExtraInfo: INJECTED_MARKER,
                                },
                            },
                        });
                    }
                }
                send(&v)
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
