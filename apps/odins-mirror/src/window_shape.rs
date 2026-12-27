//! Windows: cut the host window to the Deumos form's shape with a window
//! region, so the strip above the title bar and the clipped tab corners show
//! the desktop through them.
//!
//! The original theme did this with `Form.TransparencyKey` (a Fuchsia colour
//! key). Colour keys and per-pixel alpha both depend on how the GPU presents
//! the window, and with wgpu's swapchains on Windows the "transparent" pixels
//! come out white. A region is applied by the window manager itself, so it
//! works with any graphics backend.

use egui::Context;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWM_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, CombineRgn, CreatePolygonRgn, CreateRectRgn, DeleteObject, SetWindowRgn, HGDIOBJ, RGN_OR, WINDING,
};
use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;

use crate::ui_theme;

/// The native window handle, as a plain number that can cross threads.
pub fn hwnd(frame: &eframe::Frame) -> Option<isize> {
    let handle = frame.window_handle().ok()?;
    let RawWindowHandle::Win32(win) = handle.as_raw() else { return None };
    Some(win.hwnd.get())
}

/// Flash the taskbar button until the window is brought to the front. Works
/// from any thread, and while the window is minimised (when egui isn't drawing).
pub fn flash(hwnd: isize) {
    use windows::Win32::UI::WindowsAndMessaging::{FlashWindowEx, FLASHWINFO, FLASHW_ALL, FLASHW_TIMERNOFG};
    let info = FLASHWINFO {
        cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
        hwnd: HWND(hwnd as *mut _),
        dwFlags: FLASHW_ALL | FLASHW_TIMERNOFG,
        uCount: 0,
        dwTimeout: 0,
    };
    unsafe {
        let _ = FlashWindowEx(&info);
    }
}

#[derive(Default)]
pub struct WindowShape {
    applied: Option<(i32, i32, bool, i32, i32)>,
    /// The window `fill_window` has been done for.
    filled: Option<isize>,
    /// Client rows hanging off the bottom of the window, in points. None once
    /// `fill_window` has worked; otherwise the frame is drawn that much shorter
    /// so its bottom edge lands on the last visible row.
    pub bottom_clip: f32,
}

impl WindowShape {
    /// Re-apply the region when the window size, DPI or maximised state changes.
    pub fn update(&mut self, frame: &eframe::Frame, ctx: &Context) {
        if let Some(h) = hwnd(frame) {
            self.update_window(h, ctx);
        }
    }

    /// `update` for a window known by its handle (extra viewports, whose
    /// handle egui doesn't expose). `ctx` must be in that window's pass.
    pub fn update_window(&mut self, hwnd: isize, ctx: &Context) {
        if self.filled != Some(hwnd) {
            self.filled = Some(hwnd);
            fill_window(HWND(hwnd as *mut _));
        }
        let ppp = ctx.pixels_per_point();
        let r = ctx.content_rect();
        let (w, h) = ((r.width() * ppp).round() as i32, (r.height() * ppp).round() as i32);
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        let hwnd = HWND(hwnd as *mut _);
        // Regions are in window coordinates, but we draw in client coordinates.
        // They're the same after `fill_window`; if that didn't work, offset the
        // shape by the client origin so the strip at the top falls outside it.
        // Measured every frame: on the first frames the window isn't laid out yet.
        let mut wr = RECT::default();
        let mut origin = POINT::default();
        let (ox, oy) = unsafe {
            if GetWindowRect(hwnd, &mut wr).is_ok() && ClientToScreen(hwnd, &mut origin).as_bool() {
                (origin.x - wr.left, origin.y - wr.top)
            } else {
                (0, 0)
            }
        };
        let clip_px = if maximized { 0 } else { (origin.y + h - wr.bottom).max(0) };
        self.bottom_clip = clip_px as f32 / ppp;
        let key = (w, h, maximized, ox, oy);
        if self.applied == Some(key) || w <= 0 || h <= 0 {
            return;
        }
        unsafe {
            let px = |v: f32| (v * ppp).round() as i32;
            let (pxx, pxy) = (|v: f32| px(v) + ox, |v: f32| px(v) + oy);
            if self.applied.is_none() {
                // Windows 11 draws a light 1 px frame around every window, even
                // borderless ones; it shows as a white line along the top of the
                // title-bar tabs. Make it the theme's black outline, and keep the
                // corners square. (Both attributes are ignored before Windows 11.)
                let black: u32 = 0x0000_0000; // COLORREF 0x00BBGGRR
                let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &black as *const u32 as *const _, 4);
                let square = DWMWCP_DONOTROUND;
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE,
                    &square as *const DWM_WINDOW_CORNER_PREFERENCE as *const _,
                    std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
                );
            }
            if maximized {
                // Fill the screen edge to edge; the shape only matters when floating.
                SetWindowRgn(hwnd, None, true);
            } else {
                let shape = ui_theme::form_shape(r.width(), r.height() - self.bottom_clip);
                let region = CreateRectRgn(0, 0, 0, 0);
                for rect in shape.rects {
                    let part = CreateRectRgn(pxx(rect.left()), pxy(rect.top()), pxx(rect.right()), pxy(rect.bottom()));
                    CombineRgn(Some(region), Some(region), Some(part), RGN_OR);
                    let _ = DeleteObject(HGDIOBJ(part.0));
                }
                for tab in shape.tabs {
                    let pts: Vec<POINT> = tab.iter().map(|p| POINT { x: pxx(p.x), y: pxy(p.y) }).collect();
                    let part = CreatePolygonRgn(&pts, WINDING);
                    CombineRgn(Some(region), Some(region), Some(part), RGN_OR);
                    let _ = DeleteObject(HGDIOBJ(part.0));
                }
                // The window now owns `region`; don't delete it.
                SetWindowRgn(hwnd, Some(region), true);
            }
        }
        self.applied = Some(key);
    }
}

/// Make the client area exactly the window.
///
/// winit moves a borderless window's client area down 1 px without making it
/// shorter (for a drop shadow, which our region removes anyway), so its last
/// row hangs off the bottom. Direct3D 12 then squeezes the whole picture into
/// what's left, which blurs the text. Call on the window's own thread.
fn fill_window(hwnd: HWND) {
    use windows::Win32::UI::Shell::SetWindowSubclass;
    use windows::Win32::UI::WindowsAndMessaging::{SetWindowPos, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER};
    unsafe {
        if !SetWindowSubclass(hwnd, Some(unshifted), 1, 0).as_bool() {
            tracing::warn!("couldn't make the drawing area fill the window; text may be blurry");
            return;
        }
        // Have the client area worked out again now.
        let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

/// Takes back winit's 1 px shift of the client area, and nothing else (a
/// maximised window's client area is the monitor's work area, say).
unsafe extern "system" fn unshifted(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, _id: usize, _data: usize) -> LRESULT {
    use windows::Win32::UI::Shell::DefSubclassProc;
    use windows::Win32::UI::WindowsAndMessaging::{NCCALCSIZE_PARAMS, WM_NCCALCSIZE};
    if msg != WM_NCCALCSIZE || w.0 == 0 {
        return DefSubclassProc(hwnd, msg, w, l);
    }
    let area = &raw mut (*(l.0 as *mut NCCALCSIZE_PARAMS)).rgrc[0];
    let window = *area;
    let result = DefSubclassProc(hwnd, msg, w, l);
    if *area == (RECT { top: window.top + 1, bottom: window.bottom + 1, ..window }) {
        *area = window;
    }
    result
}

/// Bring the main window of process `pid` (a viewer) to the front.
pub fn bring_to_front(pid: u32) {
    use windows::core::BOOL;
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsIconic, IsWindowVisible, SetForegroundWindow, ShowWindow, SW_RESTORE,
    };
    unsafe extern "system" fn each(hwnd: HWND, pid: LPARAM) -> BOOL {
        let mut owner = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut owner));
        if owner as isize != pid.0 || !IsWindowVisible(hwnd).as_bool() {
            return true.into();
        }
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
        false.into()
    }
    unsafe {
        // "Fails" when it's found: that stops the search.
        let _ = EnumWindows(Some(each), LPARAM(pid as isize));
    }
}
