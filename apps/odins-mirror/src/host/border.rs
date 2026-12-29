//! A coloured frame around each screen someone is watching, so the person at
//! this PC is reminded it's being seen (Settings > Sharing > Sharing border).
//!
//! Windows: one small always-on-top window per watched monitor, cut to a
//! frame with a window region. Clicks pass straight through it, it never
//! takes focus, and it's excluded from screen capture (Windows 10 2004+), so
//! viewers don't see it in the stream. Other systems: nothing yet.

use std::sync::mpsc;

/// How the frame looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Style {
    pub rgb: [u8; 3],
    /// Pixels.
    pub thickness: u32,
    /// 0..=255.
    pub alpha: u8,
}

/// A monitor's rectangle in desktop pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

/// Frames to show now (an empty list hides them all).
pub type Frames = Vec<(Area, Style)>;

/// Start the border thread; send it the frames to show.
pub fn spawn() -> mpsc::Sender<Frames> {
    let (tx, rx) = mpsc::channel::<Frames>();
    let _ = std::thread::Builder::new().name("om-border".into()).spawn(move || imp::run(rx));
    tx
}

#[cfg(not(windows))]
mod imp {
    pub fn run(rx: std::sync::mpsc::Receiver<super::Frames>) {
        while rx.recv().is_ok() {}
    }
}

#[cfg(windows)]
mod imp {
    use std::sync::mpsc::{Receiver, RecvTimeoutError};
    use std::time::Duration;

    use windows::core::w;
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        CombineRgn, CreateRectRgn, CreateSolidBrush, DeleteObject, FillRect, InvalidateRect, SetWindowRgn, HDC,
        HGDIOBJ, RGN_DIFF,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::*;

    use super::{Area, Frames, Style};

    /// GWLP_USERDATA holds the frame's colour (COLORREF).
    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_ERASEBKGND => {
                let color = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u32;
                let brush = CreateSolidBrush(COLORREF(color));
                let mut r = RECT::default();
                let _ = GetClientRect(hwnd, &mut r);
                FillRect(HDC(wparam.0 as *mut _), &r, brush);
                let _ = DeleteObject(HGDIOBJ(brush.0));
                LRESULT(1)
            }
            WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    struct Frame {
        hwnd: HWND,
        shown: (Area, Style),
    }

    fn colorref(rgb: [u8; 3]) -> u32 {
        rgb[0] as u32 | (rgb[1] as u32) << 8 | (rgb[2] as u32) << 16
    }

    unsafe fn apply(hwnd: HWND, a: Area, s: Style) {
        let (w, h) = (a.w as i32, a.h as i32);
        let t = (s.thickness as i32).clamp(1, w.min(h) / 2);
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), a.x, a.y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        // The frame: the whole monitor minus its middle.
        let outer = CreateRectRgn(0, 0, w, h);
        let inner = CreateRectRgn(t, t, w - t, h - t);
        CombineRgn(Some(outer), Some(outer), Some(inner), RGN_DIFF);
        let _ = DeleteObject(HGDIOBJ(inner.0));
        SetWindowRgn(hwnd, Some(outer), true); // the window owns `outer` now
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, colorref(s.rgb) as isize);
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), s.alpha, LWA_ALPHA);
        let _ = InvalidateRect(Some(hwnd), None, true);
    }

    unsafe fn create(a: Area, s: Style) -> Option<HWND> {
        let instance = GetModuleHandleW(None).ok()?;
        let class = w!("OdinsMirrorBorder");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: class,
            hCursor: HCURSOR::default(),
            ..Default::default()
        };
        RegisterClassW(&wc); // fails harmlessly once registered
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class,
            w!("Odin's Mirror sharing border"),
            WS_POPUP,
            a.x,
            a.y,
            a.w as i32,
            a.h as i32,
            None,
            None,
            Some(instance.into()),
            None,
        );
        let hwnd = match hwnd {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!("sharing border: can't create its window: {e}");
                return None;
            }
        };
        tracing::info!("sharing border shown at {},{} {}x{}", a.x, a.y, a.w, a.h);
        // Keep it out of the stream (and other screen captures). Testing can
        // turn that off to see it in a capture.
        if std::env::var("ODINS_MIRROR_BORDER_IN_CAPTURE").ok().as_deref() != Some("1") {
            if let Err(e) = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) {
                tracing::warn!("sharing border: can't hide it from capture (needs Windows 10 2004 or later): {e}");
            }
        }
        apply(hwnd, a, s);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        Some(hwnd)
    }

    pub fn run(rx: Receiver<Frames>) {
        let mut frames: Vec<Frame> = Vec::new();
        loop {
            // Without windows there are no messages to look after.
            let next = if frames.is_empty() { rx.recv().map_err(RecvTimeoutError::from) } else { rx.recv_timeout(Duration::from_millis(50)) };
            match next {
                Ok(want) => unsafe {
                    // Reuse windows in order; make more or close the rest.
                    for (i, (a, s)) in want.iter().enumerate() {
                        match frames.get_mut(i) {
                            Some(f) if f.shown == (*a, *s) => {}
                            Some(f) => {
                                apply(f.hwnd, *a, *s);
                                f.shown = (*a, *s);
                            }
                            None => {
                                if let Some(hwnd) = create(*a, *s) {
                                    frames.push(Frame { hwnd, shown: (*a, *s) });
                                }
                            }
                        }
                    }
                    for f in frames.drain(want.len().min(frames.len())..) {
                        let _ = DestroyWindow(f.hwnd);
                    }
                },
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            // Windows created on this thread get their messages here.
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
        for f in frames {
            unsafe {
                let _ = DestroyWindow(f.hwnd);
            }
        }
    }

}
