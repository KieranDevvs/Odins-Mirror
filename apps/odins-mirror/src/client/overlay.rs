//! In-viewer overlay (Ctrl+Alt+O): a panel with how the stream is doing, and
//! the menu (right-click the panel) with everything there is to do.

use egui::RichText;
use om_proto::{MonitorDesc, PhoneButton};
use om_remote::fleet::{Ask, Live};

use crate::ui_theme::computer::{power_and_displays, question, About, Picked};
use crate::ui_theme::menu::{self, Item, Menu};
use crate::ui_theme::modal::Question;
use crate::ui_theme::{self as t, pill, BAD, GOOD, MUTED, WARN};

pub struct View<'a> {
    pub host_name: &'a str,
    pub monitors: &'a [MonitorDesc],
    pub current_monitor: Option<u32>,
    pub stream: &'a str,
    pub fps: f32,
    pub mbps: f32,
    pub rtt_ms: Option<f32>,
    /// Capture on the host to display here (5 s average).
    pub latency_ms: Option<f32>,
    /// Over the last 5 s: frames rebuilt from repair data, and frames held up
    /// on the way.
    pub repaired: u32,
    pub hitches: u32,
    /// The host's last report on this viewer's mouse.
    pub mouse: Option<MouseView>,
    pub audio: AudioView,
    pub game_mode: bool,
    /// None: this display can't tear (no Immediate presentation).
    pub tearing: Option<bool>,
    /// Smooth frame pacing is on.
    pub smooth: bool,
    pub host_locked: bool,
    /// What the host has turned off for us ("keyboard", "mouse"...).
    pub input_off: Option<&'static str>,
    /// The host takes Ctrl+Alt+Del from this viewer.
    pub ctrl_alt_del: bool,
    /// The host is a phone, and one that only lets us watch.
    pub phone: bool,
    pub view_only: bool,
    pub logo: Option<egui::TextureId>,
    /// What controlling the computer itself (power, displays) has to say.
    /// None: it was reached through a friend's account.
    pub computer: Option<&'a Live>,
}

/// What the overlay remembers between frames.
pub struct Local {
    /// Open the menu: the overlay was just called up.
    open_menu: bool,
    /// Force programs to close (while the menu asking about it is open).
    force: bool,
    /// Waiting for Yes or No.
    asking: Option<(Question, Ask)>,
}

impl Local {
    pub fn new(open_menu: bool) -> Self {
        Self { open_menu, force: false, asking: None }
    }

    /// The keyboard is the overlay's for now, not the host's.
    pub fn takes_keys(&self, ctx: &egui::Context) -> bool {
        self.asking.is_some() || menu::any_open(ctx)
    }
}

pub struct MouseView {
    /// Viewer to host, one way.
    pub delay_ms: Option<f32>,
    /// Updates held up on the way in the last couple of seconds, and the worst.
    pub stalls: u32,
    pub worst_stall_ms: u32,
}

pub enum AudioView {
    Disabled,
    Playing { volume: f32, muted: bool, buffered_ms: f32 },
}

pub enum Action {
    SelectMonitor(u32),
    SetVolume(f32),
    SetMuted(bool),
    ToggleGameMode,
    ToggleTearing,
    ToggleSmooth,
    CtrlAltDel,
    /// One of a phone's own buttons.
    Phone(PhoneButton),
    /// Asked and answered with Yes.
    Computer(Ask),
    Close,
    Disconnect,
}

pub fn show(ctx: &egui::Context, v: &View, local: &mut Local) -> Vec<Action> {
    let mut actions = Vec::new();
    const WIDTH: f32 = 340.0;
    let id = egui::Id::unique("odins-mirror-overlay");
    let screen = ctx.content_rect();
    // Where the user left it (top-right to start), kept inside the window.
    let saved: Option<egui::Pos2> = ctx.data(|d| d.get_temp(id.with("pos")));
    let size: Option<egui::Vec2> = ctx.data(|d| d.get_temp(id.with("size")));
    let settled = size.is_some();
    let size = size.unwrap_or(egui::vec2(WIDTH, 300.0));
    let pos = keep_inside(saved.unwrap_or(egui::pos2(screen.right() - 16.0 - WIDTH, screen.top() + 16.0)), size, screen);
    let panel = egui::Area::new(id)
        .fixed_pos(pos)
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            ui.set_width(WIDTH);
            let title = format!("Odin's Mirror - {}", v.host_name);
            let (_, a) = t::form(ui, &title, v.logo, t::Controls::CloseOnly, false, |ui| {
                // ---- stats
                ui.label(RichText::new(v.stream).small().color(MUTED));
                ui.horizontal(|ui| {
                    pill(ui, &format!("{:.0} fps", v.fps), if v.fps > 55.0 { GOOD } else { WARN });
                    pill(ui, &format!("{:.1} Mbit/s", v.mbps), MUTED);
                    if let Some(rtt) = v.rtt_ms {
                        let txt = if rtt < 1.0 { "<1 ms RTT".to_string() } else { format!("{rtt:.0} ms RTT") };
                        pill(ui, &txt, if rtt < 30.0 { GOOD } else { WARN });
                    }
                    if let Some(l) = v.latency_ms {
                        // Host capturing its screen -> this window showing it.
                        pill(ui, &format!("{l:.0} ms latency"), if l < 40.0 { GOOD } else { WARN });
                    }
                });
                // Last 5 s: losses repaired from recovery data, and frames
                // that still arrived late (the picture stuttered).
                ui.horizontal(|ui| {
                    let (txt, colour) = match v.hitches {
                        0 => ("Video smooth".to_string(), GOOD),
                        n => (format!("{n} video hitches"), WARN),
                    };
                    pill(ui, &txt, colour);
                    if v.repaired > 0 {
                        pill(ui, &format!("{} frames rebuilt from repair data", v.repaired), MUTED);
                    }
                });
                if let Some(m) = &v.mouse {
                    ui.horizontal(|ui| {
                        if let Some(d) = m.delay_ms {
                            pill(ui, &format!("Mouse {d:.0} ms to host"), if d < 25.0 { GOOD } else { WARN });
                        }
                        let (txt, colour) = match m.stalls {
                            0 => ("Mouse steady".to_string(), GOOD),
                            n => (format!("{n} mouse hold-ups, worst {} ms", m.worst_stall_ms), WARN),
                        };
                        pill(ui, &txt, colour);
                    });
                }
                // Always one line, so nothing below jumps when the host takes the mouse.
                if v.view_only {
                    ui.colored_label(WARN, "This phone only lets you watch for now.");
                } else if let Some(off) = v.input_off {
                    ui.colored_label(WARN, format!("The host has turned off your {off}."));
                } else if v.host_locked {
                    ui.colored_label(WARN, if v.phone { "Someone is using the phone; your mouse is paused." } else { "The host is using their mouse; yours is paused." });
                } else {
                    ui.label(RichText::new("Your mouse is in control.").color(MUTED));
                }
                match &v.audio {
                    AudioView::Disabled => ui.label(RichText::new("Host isn't sharing audio.").small().color(MUTED)),
                    AudioView::Playing { buffered_ms, .. } => ui.label(RichText::new(format!("Audio buffer {buffered_ms:.0} ms")).small().color(MUTED)),
                };
                t::separator(ui);
                ui.label(RichText::new("Right-click here for the menu. Ctrl+Alt+O closes this.").small().color(MUTED));
            });
            if a.close {
                actions.push(Action::Close);
            }
            // Drag by the title bar.
            if a.header_hovered {
                ui.ctx().set_cursor_icon(egui::CursorIcon::Move);
            }
            let moved = keep_inside(pos + a.drag_delta, ui.min_rect().size(), screen);
            ui.ctx().data_mut(|d| {
                d.insert_temp(id.with("pos"), moved);
                d.insert_temp(id.with("size"), ui.min_rect().size());
            });
            if a.drag_delta != egui::Vec2::ZERO {
                ui.ctx().request_repaint();
            }
        });
    // Under the menu's sheet and the question, which are above everything.
    let resp = ctx_response(ctx, id, panel.response.rect);
    // Once the panel has its real size (not on its very first frame).
    if local.open_menu && !settled {
        ctx.request_repaint();
    } else if std::mem::take(&mut local.open_menu) {
        menu::open(ctx, resp.id, panel.response.rect.left_bottom() + egui::vec2(0.0, 4.0));
    }
    menu::context(&resp, |m| items(m, v, local, &mut actions));
    if let Some((q, ask)) = &mut local.asking {
        if let Some(yes) = q.show(ctx) {
            if yes {
                actions.push(Action::Computer(*ask));
            }
            local.asking = None;
        }
    }
    actions
}

/// Right-clicks anywhere on the panel.
fn ctx_response(ctx: &egui::Context, id: egui::Id, rect: egui::Rect) -> egui::Response {
    let ui = egui::Ui::new(ctx.clone(), id.with("menu"), egui::UiBuilder::new().layer_id(egui::LayerId::new(egui::Order::Foreground, id)).max_rect(rect));
    ui.interact(rect, id.with("panel"), egui::Sense::CLICK)
}

fn items(m: &mut Menu, v: &View, local: &mut Local, actions: &mut Vec<Action>) {
    if v.monitors.len() > 1 {
        let picked = m.custom(200.0, |ui| {
            let mut picked = None;
            ui.horizontal_wrapped(|ui| {
                for s in v.monitors {
                    let on = v.current_monitor == Some(s.index);
                    let primary = if s.primary { " (primary)" } else { "" };
                    let tip = format!("{}{primary} - {}x{}\nCtrl+Alt+{}", s.name, s.width, s.height, s.index + 1);
                    if t::toggle(ui, on, &format!("Screen {}", s.index + 1)).on_hover_text(tip).clicked() && !on {
                        picked = Some(s.index);
                    }
                }
            });
            picked
        });
        if let Some(i) = picked.flatten() {
            actions.push(Action::SelectMonitor(i));
        }
        m.separator();
    }
    if let AudioView::Playing { volume, muted, .. } = &v.audio {
        m.custom(200.0, |ui| {
            let mut vol = volume * 100.0;
            if t::slider(ui, &mut vol, 0.0..=150.0, 5.0, 130.0, |v| format!("{v:.0}%")).on_hover_text("Volume").changed() {
                actions.push(Action::SetVolume(vol / 100.0));
            }
        });
        let mut on = *muted;
        if m.check("Mute", &mut on) {
            actions.push(Action::SetMuted(on));
        }
        m.separator();
    }
    if v.phone {
        // In place of game mode, which phones have no use for.
        let can = !v.view_only && v.input_off.is_none_or(|off| off == "keyboard");
        for (name, b) in [("Back (right-click)", PhoneButton::Back), ("Home (middle-click)", PhoneButton::Home), ("Recent apps", PhoneButton::Recents), ("Notifications", PhoneButton::Notifications)] {
            if m.item(Item::new(name).enabled(can)) {
                actions.push(Action::Phone(b));
            }
        }
        m.separator();
    } else {
        let mut game = v.game_mode;
        if m.check("Game mode (Ctrl+Alt+G)", &mut game) {
            actions.push(Action::ToggleGameMode);
        }
    }
    m.submenu("Picture", |m| {
        let mut on = v.smooth;
        if m.check("Smooth video", &mut on) {
            actions.push(Action::ToggleSmooth);
        }
        m.note("Frames evenly spaced, so an uneven connection doesn't judder. Adds about one frame of delay.", MUTED);
        if let Some(mut on) = v.tearing {
            if m.check("Allow tearing", &mut on) {
                actions.push(Action::ToggleTearing);
            }
            m.note("Each frame the moment it arrives. Lowest latency; fast motion can show a seam.", MUTED);
        }
    });
    match v.computer {
        Some(live) => {
            let about = About { name: v.host_name, known: true, can_wake: false, this: "this PC", phone: v.phone };
            if let Some(Picked::Do(ask)) = power_and_displays(m, &about, Some(live), &mut local.force) {
                local.asking = Some((question(v.host_name, &ask), ask));
            }
            match live.news() {
                _ if live.busy => m.note("Sending...", MUTED),
                Some(Ok(done)) => m.note(done, GOOD),
                Some(Err(e)) => m.note(e, BAD),
                None => {}
            }
        }
        None => {
            m.submenu(Item::new("Power").enabled(false), |_| {});
            m.submenu(Item::new("Displays").enabled(false), |_| {});
            m.note("For now these need its address: add it to your computers.", MUTED);
        }
    }
    if v.ctrl_alt_del && m.item("Send Ctrl+Alt+Del (Ctrl+Alt+End)") {
        actions.push(Action::CtrlAltDel);
    }
    m.separator();
    if m.item(Item::new("Disconnect").bad()) {
        actions.push(Action::Disconnect);
    }
}

/// Keep a `size` box at `pos` fully inside `screen` (when it fits).
fn keep_inside(pos: egui::Pos2, size: egui::Vec2, screen: egui::Rect) -> egui::Pos2 {
    let max = (screen.max - size).max(screen.min);
    egui::pos2(pos.x.clamp(screen.min.x, max.x), pos.y.clamp(screen.min.y, max.y))
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{pos2, vec2, Event, Modifiers, PointerButton, Pos2};

    struct Screen {
        ctx: egui::Context,
        local: Local,
        time: f64,
    }

    impl Screen {
        fn new(open_menu: bool) -> Self {
            let ctx = egui::Context::default();
            t::apply(&ctx);
            Self { ctx, local: Local::new(open_menu), time: 0.0 }
        }

        fn frame(&mut self, events: Vec<Event>) -> Vec<Action> {
            self.time += 0.05;
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0))),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let live = Live::default();
            let view = View {
                host_name: "Office laptop",
                monitors: &[],
                current_monitor: None,
                stream: "",
                fps: 60.0,
                mbps: 20.0,
                rtt_ms: None,
                latency_ms: None,
                repaired: 0,
                hitches: 0,
                mouse: None,
                audio: AudioView::Disabled,
                game_mode: false,
                tearing: None,
                smooth: false,
                host_locked: false,
                input_off: None,
                ctrl_alt_del: true,
                phone: false,
                view_only: false,
                logo: None,
                computer: Some(&live),
            };
            let mut actions = Vec::new();
            let local = &mut self.local;
            let mut out = self.ctx.run_ui(raw, |ui| actions.extend(show(ui.ctx(), &view, local)));
            out.textures_delta.clear();
            actions
        }

        fn click(&mut self, p: Pos2, button: PointerButton) {
            let b = |pressed| Event::PointerButton { pos: p, button, pressed, modifiers: Modifiers::NONE };
            self.frame(vec![Event::PointerMoved(p)]);
            self.frame(vec![b(true)]);
            self.frame(vec![b(false)]);
            self.frame(vec![]);
        }
    }

    #[test]
    fn calling_up_the_overlay_opens_its_menu_and_takes_the_keyboard() {
        let mut s = Screen::new(true);
        for _ in 0..4 {
            s.frame(vec![]);
        }
        assert!(s.local.takes_keys(&s.ctx));
        // A click on the picture closes it, and the host has the keys again.
        s.click(pos2(100.0, 600.0), PointerButton::Primary);
        assert!(!s.local.takes_keys(&s.ctx));
    }

    #[test]
    fn right_clicking_the_panel_opens_the_menu() {
        let mut s = Screen::new(false);
        for _ in 0..4 {
            s.frame(vec![]);
        }
        assert!(!s.local.takes_keys(&s.ctx));
        s.click(pos2(1100.0, 90.0), PointerButton::Secondary);
        assert!(s.local.takes_keys(&s.ctx));
    }

    #[test]
    fn a_question_keeps_keys_from_the_host() {
        let mut s = Screen::new(false);
        let ask = Ask::new(om_remote::fleet::Action::Sleep);
        s.local.asking = Some((question("Office laptop", &ask), ask));
        assert!(s.frame(vec![]).is_empty(), "nothing is sent before Yes");
        assert!(s.local.takes_keys(&s.ctx));
    }
}
