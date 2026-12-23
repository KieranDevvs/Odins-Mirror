//! The notification-area (tray) icon: closing the app window can leave the
//! app running there, still sharing. A click on the icon opens the window
//! again, and its right-click menu can quit for good.
//!
//! Windows: a hidden window on its own thread owns the icon. That window also
//! lets a second launch of the app find this one and open its window instead
//! of starting another copy. Other systems: no tray yet, so closing quits.

use std::sync::mpsc;

/// To the account's connection, which hears when this PC sleeps and wakes.
pub type Commands = tokio::sync::mpsc::UnboundedSender<om_friends::account::Cmd>;

/// What the person picked on the icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Open,
    Quit,
}

pub struct Tray {
    pub events: mpsc::Receiver<Event>,
    #[cfg(windows)]
    hwnd: isize,
}

impl Tray {
    /// Start the tray thread (the icon stays hidden until `set_visible`).
    /// `ctx` is woken for each event.
    pub fn start(ctx: &egui::Context, account: Commands) -> Option<Tray> {
        #[cfg(windows)]
        return imp::start(ctx, account);
        #[cfg(not(windows))]
        {
            let _ = (ctx, account);
            None
        }
    }

    /// Show or hide the icon.
    pub fn set_visible(&self, visible: bool) {
        #[cfg(windows)]
        imp::post(self.hwnd, imp::WM_SHOW_ICON, visible as usize);
        #[cfg(not(windows))]
        let _ = visible;
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        #[cfg(windows)]
        imp::post(self.hwnd, windows::Win32::UI::WindowsAndMessaging::WM_CLOSE, 0);
    }
}

/// Another copy of the app using the same settings folder is already
/// running: ask it to open its window. True if there was one.
pub fn open_running_copy() -> bool {
    #[cfg(windows)]
    return imp::open_running_copy();
    #[cfg(not(windows))]
    false
}

#[cfg(windows)]
mod imp {
    use std::cell::RefCell;
    use std::sync::mpsc;

    use windows::core::{w, HSTRING, PCWSTR};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
    };
    use windows::Win32::UI::WindowsAndMessaging::*;

    use super::{Commands, Event, Tray};

    const CLASS: PCWSTR = w!("OdinsMirrorTray");
    /// The icon's mouse messages.
    const WM_TRAY: u32 = WM_APP + 1;
    /// wParam 1 shows the icon, 0 hides it.
    pub const WM_SHOW_ICON: u32 = WM_APP + 2;
    const CMD_OPEN: usize = 1;
    const CMD_QUIT: usize = 2;

    /// The window's title names the settings folder, so test copies with
    /// their own folder don't find each other.
    fn title() -> HSTRING {
        HSTRING::from(format!("Odin's Mirror tray {}", crate::config_dir().display()))
    }

    struct State {
        account: Commands,
        events: mpsc::Sender<Event>,
        ctx: egui::Context,
        shown: bool,
        /// Explorer's "the taskbar was recreated" message: add the icon again.
        taskbar_created: u32,
    }

    thread_local! {
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    }

    pub fn post(hwnd: isize, msg: u32, wparam: usize) {
        unsafe {
            let _ = PostMessageW(Some(HWND(hwnd as *mut _)), msg, WPARAM(wparam), LPARAM(0));
        }
    }

    pub fn open_running_copy() -> bool {
        unsafe {
            let Ok(hwnd) = FindWindowW(CLASS, &title()) else { return false };
            if hwnd.is_invalid() {
                return false;
            }
            // Let it bring its window to the front.
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            let _ = windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(pid);
            let _ = PostMessageW(Some(hwnd), WM_COMMAND, WPARAM(CMD_OPEN), LPARAM(0));
            true
        }
    }

    pub fn start(ctx: &egui::Context, account: Commands) -> Option<Tray> {
        let (events_tx, events) = mpsc::channel();
        let (hwnd_tx, hwnd_rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("om-tray".into())
            .spawn(move || unsafe { run(ctx, account, events_tx, hwnd_tx) })
            .ok()?;
        let hwnd = hwnd_rx.recv().ok()??;
        Some(Tray { events, hwnd })
    }

    unsafe fn icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            ..Default::default()
        }
    }

    unsafe fn add_icon(hwnd: HWND) {
        let mut nid = icon_data(hwnd);
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
        nid.uCallbackMessage = WM_TRAY;
        let instance = GetModuleHandleW(None).unwrap_or_default();
        let size = GetSystemMetrics(SM_CXSMICON);
        // The exe's own icon (resource 1, from build.rs).
        nid.hIcon = LoadImageW(Some(instance.into()), PCWSTR(1 as _), IMAGE_ICON, size, size, LR_DEFAULTCOLOR)
            .map(|h| HICON(h.0))
            .or_else(|_| LoadIconW(None, IDI_APPLICATION))
            .unwrap_or_default();
        let tip: Vec<u16> = "Odin's Mirror - still sharing".encode_utf16().collect();
        nid.szTip[..tip.len()].copy_from_slice(&tip);
        if !Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
            tracing::warn!("tray: can't add the icon");
        }
    }

    unsafe fn remove_icon(hwnd: HWND) {
        let _ = Shell_NotifyIconW(NIM_DELETE, &icon_data(hwnd));
    }

    fn send(e: Event) {
        STATE.with_borrow(|s| {
            if let Some(s) = s {
                let _ = s.events.send(e);
                s.ctx.request_repaint();
            }
        });
    }

    unsafe fn menu(hwnd: HWND) {
        let Ok(m) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(m, MF_STRING, CMD_OPEN, w!("Open Odin's Mirror"));
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(m, MF_STRING, CMD_QUIT, w!("Quit"));
        let _ = SetMenuDefaultItem(m, CMD_OPEN as u32, 0);
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        // Without this the menu doesn't close when you click elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(m, TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, p.x, p.y, Some(0), hwnd, None);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(m);
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_TRAY => {
                match lparam.0 as u32 {
                    WM_LBUTTONUP | WM_LBUTTONDBLCLK => send(Event::Open),
                    WM_RBUTTONUP | WM_CONTEXTMENU => menu(hwnd),
                    _ => {}
                }
                LRESULT(0)
            }
            WM_COMMAND => {
                match wparam.0 & 0xffff {
                    CMD_OPEN => send(Event::Open),
                    CMD_QUIT => send(Event::Quit),
                    _ => {}
                }
                LRESULT(0)
            }
            WM_SHOW_ICON => {
                let show = wparam.0 != 0;
                let changed = STATE.with_borrow_mut(|s| s.as_mut().is_some_and(|s| std::mem::replace(&mut s.shown, show) != show));
                if changed {
                    if show {
                        add_icon(hwnd);
                    } else {
                        remove_icon(hwnd);
                    }
                }
                LRESULT(0)
            }
            // Windows waits for a moment before it sleeps: enough to say goodbye.
            WM_POWERBROADCAST => {
                let account = STATE.with_borrow(|s| s.as_ref().map(|s| s.account.clone()));
                match (wparam.0 as u32, account) {
                    (PBT_APMSUSPEND, Some(a)) => {
                        tracing::info!("going to sleep");
                        om_friends::account::going_to_sleep(&a);
                    }
                    (PBT_APMRESUMEAUTOMATIC, Some(a)) => {
                        tracing::info!("awake again");
                        let _ = a.send(om_friends::account::Cmd::Look);
                    }
                    _ => {}
                }
                LRESULT(1)
            }
            WM_DESTROY => {
                remove_icon(hwnd);
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => {
                let recreated = STATE.with_borrow(|s| s.as_ref().is_some_and(|s| s.taskbar_created == msg && s.shown));
                if recreated {
                    add_icon(hwnd);
                    return LRESULT(0);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
    }

    unsafe fn run(ctx: egui::Context, account: Commands, events: mpsc::Sender<Event>, hwnd_tx: mpsc::Sender<Option<isize>>) {
        let instance = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: instance.into(), lpszClassName: CLASS, ..Default::default() };
        RegisterClassW(&wc);
        STATE.with_borrow_mut(|s| {
            *s = Some(State { account, events, ctx, shown: false, taskbar_created: RegisterWindowMessageW(w!("TaskbarCreated")) })
        });
        // A hidden top-level window (not message-only, so it hears
        // TaskbarCreated and can own the menu).
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            CLASS,
            &title(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        );
        let hwnd = match hwnd {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!("tray: can't create its window: {e}");
                let _ = hwnd_tx.send(None);
                return;
            }
        };
        let _ = hwnd_tx.send(Some(hwnd.0 as isize));
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
