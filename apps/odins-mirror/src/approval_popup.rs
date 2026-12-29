//! Connection requests as a notification in the bottom-right corner of the
//! primary screen, above other windows, so they can be answered without
//! opening the app (it may be minimised or behind a game).
//!
//! It's a separate borderless, always-on-top window in the Deumos frame, with
//! no taskbar button, that never takes keyboard focus by itself. If another
//! always-on-top window covers it, it goes back above that one, and it shows
//! on whichever virtual desktop is in use. (Only what Windows keeps above every
//! app still covers it: the lock screen, UAC prompts, the Start menu, and
//! games that take over the screen instead of drawing in a window.) Each waiting
//! viewer gets Allow and Deny buttons; the close button hides the
//! notification for the requests it shows (they stay waiting in the app until
//! answered or timed out). New requests bring it back. While the app itself is
//! in front, the requests show there instead.
//!
//! eframe skips the main window's UI while it's minimised, so the window is
//! created once, hidden, and from then on runs by itself: it's woken when the
//! requests change, and shows or hides itself.

use std::collections::HashSet;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use egui::{RichText, Ui, ViewportBuilder, ViewportId};

use crate::host::{ApprovalRequest, HostService, HostState, APPROVAL_TIMEOUT};
use crate::ui_theme::{self as t, pill, GOOD, MUTED, WARN};

/// Width of the notification, in points.
const WIDTH: f32 = 360.0;
/// Gap between the notification and the screen edge / taskbar, in points.
const MARGIN: f32 = 12.0;

#[derive(Default)]
pub struct ApprovalPopup {
    /// Requests whose notification was closed.
    dismissed: Arc<Mutex<HashSet<u64>>>,
    window: Arc<Mutex<PopupWindow>>,
}

#[derive(Default)]
struct PopupWindow {
    visible: bool,
    #[cfg(windows)]
    hwnd: Option<isize>,
    #[cfg(windows)]
    shape: crate::window_shape::WindowShape,
    /// Last position given to the window (physical pixels), to move it only on change.
    #[cfg(windows)]
    placed: Option<(i32, i32)>,
}

fn viewport_id() -> ViewportId {
    ViewportId::from_hash_of("odins-mirror-approval-popup")
}

/// The OS window title: never shown (no title bar, no taskbar button), but
/// lets us find the window's handle. The process id keeps it unique.
fn window_title() -> String {
    format!("Odin's Mirror connection request {}", std::process::id())
}

/// The list of requests changed: look at it now.
pub fn wake(ctx: &egui::Context) {
    ctx.request_repaint_of(viewport_id());
}

impl ApprovalPopup {
    /// The app's windows were opened again: this one is new and hidden too.
    pub fn reopened(&mut self) {
        self.window = Default::default();
    }

    /// Call on every frame of the main window (`main` is its native handle,
    /// 0 until known).
    pub fn show(
        &self,
        ctx: &egui::Context,
        service: Option<&Arc<HostService>>,
        logo: Option<egui::TextureId>,
        main: &Arc<AtomicIsize>,
    ) {
        let Some(service) = service.cloned() else { return };
        crate::automation::name_viewport(viewport_id(), "popup");
        let mut builder = ViewportBuilder::default()
            .with_title(window_title())
            .with_visible(false)
            .with_decorations(false)
            .with_resizable(false)
            .with_taskbar(false)
            .with_active(false)
            .with_window_level(egui::WindowLevel::AlwaysOnTop)
            .with_inner_size([WIDTH, 150.0]);
        if let Some(icon) = crate::branding::egui_icon() {
            builder = builder.with_icon(Arc::new(icon));
        }
        let (dismissed, window, main) = (self.dismissed.clone(), self.window.clone(), main.clone());
        ctx.show_viewport_deferred(viewport_id(), builder, move |ui, _class| {
            let ctx = ui.ctx().clone();
            // Nothing can be drawn until the app window has a new device.
            if crate::gpu::lost() {
                return;
            }
            let state = &service.state;
            let pending = state.pending_approvals();
            let shown: Vec<ApprovalRequest> = {
                let mut d = dismissed.lock().unwrap();
                d.retain(|id| pending.iter().any(|r| r.id == *id));
                pending.into_iter().filter(|r| !d.contains(&r.id)).collect()
            };
            let mut w = window.lock().unwrap();
            if shown.is_empty() {
                w.set_visible(&ctx, false);
                // `wake` says when there's something. This is just in case.
                ctx.request_repaint_after(Duration::from_secs(5));
                return;
            }
            // Keep the countdown moving, and see where the app window is.
            ctx.request_repaint_after(Duration::from_millis(250));

            let title = match shown.len() {
                1 => "Connection request".to_string(),
                n => format!("{n} connection requests"),
            };
            let mut used = 0.0;
            egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
                let form = ui.scope(|ui| {
                    t::form(ui, &title, logo, t::Controls::CloseOnly, false, |ui| {
                        for (i, r) in shown.iter().enumerate() {
                            if i > 0 {
                                ui.add_space(6.0);
                                t::separator(ui);
                                ui.add_space(6.0);
                            }
                            request_body(ui, state, r, false);
                        }
                    })
                });
                used = form.response.rect.height();
                let (_, actions) = form.inner;
                if actions.close {
                    dismissed.lock().unwrap().extend(shown.iter().map(|r| r.id));
                }
            });

            // Fit the window to its contents (plus any rows Windows cuts off
            // the bottom, so the frame's bottom edge shows). Show it once it fits.
            let want = (used + w.bottom_clip()).ceil();
            let fits = (ctx.content_rect().height() - want).abs() <= 0.5;
            if !fits {
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(WIDTH, want)));
            }
            w.place(&ctx);
            let in_app = app_in_front(main.load(Ordering::Relaxed));
            let show = (fits || w.visible) && !in_app;
            w.set_visible(&ctx, show);
            // Checked at least every 250 ms, as this runs again by then.
            #[cfg(windows)]
            if let Some(hwnd) = w.hwnd.filter(|_| w.visible) {
                win::keep_on_top(hwnd);
            }
        });
    }
}

/// Who is asking, and the Allow / Deny buttons. Trusting a device for good is
/// only offered in the app itself (`in_app`), not in a corner notification
/// that appears under someone's mouse.
pub fn request_body(ui: &mut Ui, state: &HostState, r: &ApprovalRequest, in_app: bool) {
    let left = APPROVAL_TIMEOUT.saturating_sub(r.since.elapsed()).as_secs();
    ui.horizontal(|ui| match &r.friend {
        Some(_) if r.own => {
            ui.label(RichText::new(&r.name).strong().size(t::BODY));
            pill(ui, "Your account", GOOD);
        }
        Some(f) => {
            ui.label(RichText::new(f).strong().size(t::BODY));
            pill(ui, "Friend", GOOD);
            let machine = r.name.strip_prefix(f.as_str()).unwrap_or("").trim().trim_matches(|c| c == '(' || c == ')');
            if !machine.is_empty() {
                ui.label(RichText::new(format!("on {machine}")).small().color(MUTED));
            }
        }
        None => {
            ui.label(RichText::new(&r.name).strong().size(t::BODY));
            if !r.pairing {
                pill(ui, "Not a friend", WARN);
            }
            ui.label(RichText::new(format!("from {}", r.addr.ip())).small().color(MUTED));
        }
    });
    let wants = if r.pairing { "wants this PC to trust it." } else { "wants to view and control this PC." };
    ui.label(RichText::new(wants).color(MUTED));
    let asking = egui::Id::unique(("trust", r.id));
    if in_app && ui.data(|d| d.get_temp(asking).unwrap_or(false)) {
        trust_question(ui, state, r, asking);
        return;
    }
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        if !r.pairing && t::button(ui, "Allow").clicked() {
            state.answer(r.id, true);
        }
        if in_app && r.fingerprint.is_some() && t::button(ui, "Always trust...").clicked() {
            ui.data_mut(|d| d.insert_temp(asking, true));
        }
        if t::button(ui, "Deny").clicked() {
            state.answer(r.id, false);
        }
        let left = if r.pairing && !in_app {
            format!("Open Odin's Mirror to answer ({left} s)")
        } else {
            format!("Declined automatically in {left} s")
        };
        ui.label(RichText::new(left).small().color(MUTED));
    });
}

/// The second step of trusting a device: what it means, and the code to compare.
fn trust_question(ui: &mut Ui, state: &HostState, r: &ApprovalRequest, asking: egui::Id) {
    let failed = asking.with("failed");
    ui.add_space(4.0);
    ui.label("A trusted device can connect, control this PC, put it to sleep and turn it off at any time, without asking, until you revoke it in Settings > Access.");
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label("Its screen must show this code:");
        ui.label(RichText::new(&r.code).strong().size(t::LARGE));
    });
    ui.label(RichText::new("If it shows a different one, someone is intercepting the connection: choose Deny.").small().color(WARN));
    let blocked = state.trust_blocked();
    if blocked {
        // One of them could be the one clicking.
        ui.label(RichText::new("Turn off viewers' Keyboard and Mouse first (This PC, Watching now), so only someone at this PC can say yes.").color(WARN));
    }
    if let Some(e) = ui.data(|d| d.get_temp::<String>(failed)) {
        ui.label(RichText::new(e).color(t::BAD));
    }
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        if ui.add_enabled_ui(!blocked, |ui| t::button(ui, "Codes match, trust it")).inner.clicked() {
            if let Err(e) = state.trust(r.id) {
                ui.data_mut(|d| d.insert_temp(failed, e));
            }
        }
        if t::button(ui, "Deny").clicked() {
            state.answer(r.id, false);
        }
        if t::button(ui, "Back").clicked() {
            ui.data_mut(|d| d.insert_temp(asking, false));
        }
    });
}

#[cfg(windows)]
mod win {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetForegroundWindow, GetWindow, GetWindowLongPtrW, GetWindowRect, IsIconic, IsWindowVisible, SetWindowLongPtrW,
        SetWindowPos, ShowWindow, SystemParametersInfoW, GWL_EXSTYLE, GW_HWNDPREV, HWND_TOPMOST, SPI_GETWORKAREA, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    };
    use windows::Win32::Graphics::Gdi::IntersectRect;

    fn h(v: isize) -> HWND {
        HWND(v as *mut _)
    }

    /// The primary screen's work area (without the taskbar), in physical pixels.
    pub fn work_area() -> Option<RECT> {
        let mut r = RECT::default();
        unsafe {
            SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut r as *mut RECT as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0))
        }
        .ok()
        .map(|_| r)
    }

    pub fn find(title: &str) -> Option<isize> {
        let wide: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
        let found = unsafe { FindWindowW(PCWSTR::null(), PCWSTR(wide.as_ptr())) }.ok()?;
        (!found.0.is_null()).then_some(found.0 as isize)
    }

    pub fn window_size(hwnd: isize) -> Option<(i32, i32)> {
        let mut r = RECT::default();
        unsafe { GetWindowRect(h(hwnd), &mut r) }.ok()?;
        Some((r.right - r.left, r.bottom - r.top))
    }

    /// Move without activating, and keep it above other windows.
    pub fn move_to(hwnd: isize, x: i32, y: i32) {
        unsafe {
            let _ = SetWindowPos(h(hwnd), Some(HWND_TOPMOST), x, y, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }

    /// Go back above any window that covers it: those can be always-on-top
    /// too, and the last one to say so wins. Does nothing when none does, so
    /// it isn't fighting over the top for no reason.
    pub fn keep_on_top(hwnd: isize) {
        unsafe {
            let topmost = GetWindowLongPtrW(h(hwnd), GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0;
            if !topmost || covered(h(hwnd)) {
                let _ = SetWindowPos(h(hwnd), Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            }
        }
    }

    unsafe fn covered(hwnd: HWND) -> bool {
        let mut ours = RECT::default();
        if GetWindowRect(hwnd, &mut ours).is_err() {
            return false;
        }
        let mut above = hwnd;
        // Windows can be reordered while we look, so don't look forever.
        for _ in 0..1000 {
            let Ok(next) = GetWindow(above, GW_HWNDPREV) else { return false };
            above = next;
            let (mut r, mut both) = (RECT::default(), RECT::default());
            if IsWindowVisible(above).as_bool() && GetWindowRect(above, &mut r).is_ok() && IntersectRect(&mut both, &ours, &r).as_bool() {
                return true;
            }
        }
        false
    }

    /// Be on every virtual desktop, not only the one the app was opened on:
    /// Windows shows tool windows on all of them. Call while it's hidden.
    pub fn on_every_desktop(hwnd: isize) {
        unsafe {
            let style = GetWindowLongPtrW(h(hwnd), GWL_EXSTYLE);
            if style as u32 & WS_EX_TOOLWINDOW.0 == 0 {
                SetWindowLongPtrW(h(hwnd), GWL_EXSTYLE, style | WS_EX_TOOLWINDOW.0 as isize);
            }
        }
    }

    /// Show without taking focus from whatever the person is doing, or hide.
    pub fn set_visible(hwnd: isize, visible: bool) {
        unsafe {
            let _ = ShowWindow(h(hwnd), if visible { SW_SHOWNOACTIVATE } else { SW_HIDE });
        }
    }

    /// Is `main` the window in front (and not minimised)?
    pub fn in_front(main: isize) -> bool {
        main != 0 && unsafe { GetForegroundWindow().0 as isize == main && !IsIconic(h(main)).as_bool() }
    }
}

/// Whether the person is looking at the app itself, where requests already show.
fn app_in_front(main: isize) -> bool {
    #[cfg(windows)]
    return win::in_front(main);
    #[cfg(not(windows))]
    {
        let _ = main;
        false
    }
}

impl PopupWindow {
    fn bottom_clip(&self) -> f32 {
        #[cfg(windows)]
        return self.shape.bottom_clip;
        #[cfg(not(windows))]
        0.0
    }

    fn set_visible(&mut self, ctx: &egui::Context, visible: bool) {
        if self.visible == visible {
            return;
        }
        #[cfg(windows)]
        {
            let Some(hwnd) = self.hwnd else { return };
            if visible {
                win::on_every_desktop(hwnd);
            }
            win::set_visible(hwnd, visible);
            let _ = ctx;
        }
        #[cfg(not(windows))]
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(visible));
        self.visible = visible;
    }

    /// Shape the window and pin it to the bottom-right of the primary screen's
    /// work area (it grows upwards as requests are added).
    fn place(&mut self, ctx: &egui::Context) {
        #[cfg(windows)]
        {
            if self.hwnd.is_none() {
                self.hwnd = win::find(&window_title());
            }
            let Some(hwnd) = self.hwnd else { return };
            self.shape.update_window(hwnd, ctx);
            let (Some(wa), Some((w, h))) = (win::work_area(), win::window_size(hwnd)) else { return };
            let m = (MARGIN * ctx.pixels_per_point()).round() as i32;
            let pos = crate::automation::off_screen().map_or((wa.right - m - w, wa.bottom - m - h), |[x, y]| (x, y));
            if self.placed != Some(pos) {
                win::move_to(hwnd, pos.0, pos.1);
                self.placed = Some(pos);
            }
        }
        #[cfg(not(windows))]
        let _ = ctx;
    }
}
