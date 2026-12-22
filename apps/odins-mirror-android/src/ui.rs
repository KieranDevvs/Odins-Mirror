//! The screens: the list of computers, one computer's controls, and pairing.
//! (Watching a computer is in `watch`.)

use egui::{Color32, RichText, Ui};
use om_proto::{DisplayMode, HostCommand, HostStatus};
use om_remote::Error;
use om_ui::{self as t, card, pill, BACK, BAD, GOOD, MUTED, WARN};

use crate::model::{Computer, Live, Model, Pairing};
use crate::watch::Watch;

/// What the app needs from the phone it runs on.
pub struct System {
    /// Left, top, right, bottom: pixels covered by its bars and keyboard.
    pub insets: Box<dyn Fn() -> [i32; 4]>,
    /// Keep the screen from turning itself off, or stop doing so.
    pub stay_on: Box<dyn Fn(bool)>,
}

enum Screen {
    List,
    /// By fingerprint.
    Computer(String),
    Pair,
}

#[derive(Clone, Copy, PartialEq)]
enum Ask {
    Off,
    Restart,
    Forget,
}

pub struct App {
    model: Model,
    system: System,
    /// Watching a computer; covers everything else.
    watch: Option<Watch>,
    icon: Option<egui::TextureHandle>,
    screen: Screen,
    address: String,
    /// Waiting for "yes, really".
    ask: Option<Ask>,
    force: bool,
}

pub fn style(ctx: &egui::Context) {
    t::use_touch();
    t::apply(ctx);
    ctx.all_styles_mut(|s| s.interaction.selectable_labels = false);
}

/// The icon in the title bar.
pub fn icon(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let png = include_bytes!("../../odins-mirror/assets/odins_mirror_64.png");
    let i = image::load_from_memory(png).ok()?.into_rgba8();
    let size = [i.width() as usize, i.height() as usize];
    Some(ctx.load_texture("icon", egui::ColorImage::from_rgba_unmultiplied(size, &i), egui::TextureOptions::LINEAR))
}

fn wide(ui: &mut Ui, text: &str, color: Option<Color32>) -> bool {
    let w = ui.available_width();
    t::touch_button(ui, text, w, false, color).clicked()
}

/// Two buttons side by side; which one was pressed.
fn pair_of(ui: &mut Ui, a: (&str, bool, Option<Color32>), b: (&str, bool, Option<Color32>)) -> (bool, bool) {
    ui.horizontal(|ui| {
        let w = (ui.available_width() - ui.spacing().item_spacing.x) / 2.0;
        (t::touch_button(ui, a.0, w, a.1, a.2).clicked(), t::touch_button(ui, b.0, w, b.1, b.2).clicked())
    })
    .inner
}

fn note(ui: &mut Ui, text: impl Into<String>, color: Color32) {
    ui.add(egui::Label::new(RichText::new(text).color(color)).wrap());
}

fn state_of(l: &Live) -> (&'static str, Color32) {
    match &l.state {
        None => ("Checking", MUTED),
        Some(Ok(_)) => ("On", GOOD),
        Some(Err(Error::Unreachable)) => ("No reply", MUTED),
        Some(Err(Error::NotTrusted)) => ("Not trusted", BAD),
        Some(Err(Error::WrongHost)) => ("Wrong computer", BAD),
        Some(Err(Error::Other(_))) => ("Problem", WARN),
    }
}

impl App {
    pub fn new(model: Model, system: System, icon: Option<egui::TextureHandle>) -> Self {
        Self { model, system, watch: None, icon, screen: Screen::List, address: String::new(), ask: None, force: false }
    }

    fn go(&mut self, to: Screen) {
        self.screen = to;
        self.ask = None;
        self.force = false;
    }

    fn list(&mut self, ui: &mut Ui) {
        let (computers, live) = {
            let s = self.model.get();
            (s.computers.clone(), s.live.clone())
        };
        let mut open = None;
        card(ui, "Computers", |ui| {
            if computers.is_empty() {
                note(ui, "No computers yet. Pair with one running Odin's Mirror to control it, put it to sleep or turn it off from here.", MUTED);
            }
            for (i, c) in computers.iter().enumerate() {
                if i > 0 {
                    t::separator(ui);
                }
                let (state, color) = state_of(&live.get(&c.fingerprint).cloned().unwrap_or_default());
                ui.horizontal(|ui| {
                    if t::touch_button(ui, "Open", 64.0, false, None).clicked() {
                        open = Some(c.fingerprint.clone());
                    }
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&c.name).strong().color(t::TEXT));
                            pill(ui, state, color);
                        });
                        note(ui, &c.address, MUTED);
                    });
                });
            }
        });
        if computers.is_empty() && wide(ui, "Pair with a computer", None) {
            self.go(Screen::Pair);
        }
        if let Some(fp) = open {
            self.model.refresh();
            self.go(Screen::Computer(fp));
        }
    }

    fn computer(&mut self, ui: &mut Ui, fingerprint: &str) {
        let (found, l) = {
            let s = self.model.get();
            (
                s.computers.iter().find(|c| c.fingerprint == fingerprint).cloned(),
                s.live.get(fingerprint).cloned().unwrap_or_default(),
            )
        };
        let Some(c) = found else { return self.go(Screen::List) };

        let (state, color) = state_of(&l);
        card(ui, &c.name, |ui| {
            ui.horizontal(|ui| {
                pill(ui, state, color);
                note(ui, &c.address, MUTED);
            });
            match &l.state {
                Some(Ok(s)) => note(ui, describe(s), MUTED),
                Some(Err(e)) => note(ui, e.to_string(), MUTED),
                None => {}
            }
            match &l.said {
                _ if l.busy => note(ui, "Sending...", MUTED),
                Some(Ok(done)) => note(ui, done, GOOD),
                Some(Err(e)) => note(ui, e, BAD),
                // Keep the line, so the buttons don't move under a thumb.
                None => note(ui, " ", MUTED),
            }
        });

        if let Some(ask) = self.ask {
            return self.confirm(ui, &c, ask);
        }
        match &l.state {
            Some(Ok(s)) => {
                if wide(ui, "View and control", Some(GOOD)) {
                    (self.system.stay_on)(true);
                    self.watch = Some(Watch::new(self.model.watch(&c), self.icon.as_ref().map(|i| i.id()), self.model.button()));
                }
                ui.add_space(4.0);
                ui.add_enabled_ui(!l.busy, |ui| self.controls(ui, &c, s));
            }
            Some(Err(Error::NotTrusted)) => {
                if wide(ui, "Ask to be trusted again", None) {
                    self.address = c.address.clone();
                    self.go(Screen::Pair);
                    self.model.pair(c.address.clone());
                }
            }
            Some(Err(Error::Unreachable)) => card(ui, "Power", |ui| {
                if !c.wake.is_empty() && wide(ui, "Wake up", None) {
                    self.model.wake(&c);
                }
                note(ui, "Waking works on the same network, if Wake-on-LAN is on in the computer's settings.", MUTED);
            }),
            _ => {}
        }
        ui.add_space(4.0);
        let (back, remove) = pair_of(ui, ("Back", false, None), ("Remove", false, Some(MUTED)));
        if back {
            self.go(Screen::List);
        }
        if remove {
            self.ask = Some(Ask::Forget);
        }
    }

    fn controls(&mut self, ui: &mut Ui, c: &Computer, s: &HostStatus) {
        let send = |cmd, done| self.model.command(c, cmd, done);
        let mut ask = None;
        card(ui, "Power", |ui| {
            if s.can_sleep {
                let (sleep, lock) = pair_of(ui, ("Sleep", false, None), ("Lock", false, None));
                if sleep {
                    send(HostCommand::Sleep, "Going to sleep.");
                }
                if lock {
                    send(HostCommand::Lock, "Locked.");
                }
            } else if wide(ui, "Lock", None) {
                send(HostCommand::Lock, "Locked.");
            }
            let (off, restart) = pair_of(ui, ("Turn off", false, Some(BAD)), ("Restart", false, Some(WARN)));
            if off {
                ask = Some(Ask::Off);
            }
            if restart {
                ask = Some(Ask::Restart);
            }
        });
        card(ui, "Displays", |ui| {
            if let Some(now) = s.display {
                let pick = |ui: &mut Ui, a: (&str, DisplayMode), b: (&str, DisplayMode)| {
                    let (x, y) = pair_of(ui, (a.0, now == a.1, None), (b.0, now == b.1, None));
                    for (pressed, mode) in [(x, a.1), (y, b.1)] {
                        if pressed {
                            send(HostCommand::Display(mode), "Displays switched.");
                        }
                    }
                };
                pick(ui, ("First only", DisplayMode::PcOnly), ("Second only", DisplayMode::SecondOnly));
                pick(ui, ("Extend", DisplayMode::Extend), ("Duplicate", DisplayMode::Duplicate));
            }
            if wide(ui, "Screens off", None) {
                send(HostCommand::ScreensOff, "Screens off.");
            }
        });
        if ask.is_some() {
            self.ask = ask;
        }
    }

    fn confirm(&mut self, ui: &mut Ui, c: &Computer, ask: Ask) {
        let (question, yes) = match ask {
            Ask::Off => (format!("Turn off {}?", c.name), "Turn off"),
            Ask::Restart => (format!("Restart {}?", c.name), "Restart"),
            Ask::Forget => (format!("Remove {}?", c.name), "Remove"),
        };
        let mut answer = (false, false);
        card(ui, &question, |ui| {
            if ask == Ask::Forget {
                note(ui, "This only takes it off this phone. The computer still trusts the phone until you revoke it there, in Settings > Access.", MUTED);
            } else {
                note(ui, "Programs with unsaved work can hold this up. Forcing closes them and loses that work.", MUTED);
                ui.add_space(4.0);
                let w = ui.available_width();
                if t::touch_button(ui, if self.force { "Force: on" } else { "Force: off" }, w, self.force, None).clicked() {
                    self.force = !self.force;
                }
            }
            answer = pair_of(ui, ("Cancel", false, None), (yes, false, Some(BAD)));
        });
        if answer.1 {
            let force = self.force;
            match ask {
                Ask::Off => self.model.command(c, HostCommand::Shutdown { force }, "Turning off."),
                Ask::Restart => self.model.command(c, HostCommand::Restart { force }, "Restarting."),
                Ask::Forget => {
                    self.model.forget(&c.fingerprint);
                    return self.go(Screen::List);
                }
            }
        }
        if answer.0 || answer.1 {
            self.ask = None;
            self.force = false;
        }
    }

    fn pairing(&mut self, ui: &mut Ui) {
        let (state, mut name) = {
            let s = self.model.get();
            (s.pairing.clone(), s.device_name.clone())
        };
        match state {
            Some(Pairing::Connecting) => {
                card(ui, "Pair", |ui| note(ui, "Connecting...", MUTED));
                if wide(ui, "Cancel", None) {
                    self.model.cancel_pairing();
                }
            }
            Some(Pairing::Waiting(code)) => {
                card(ui, "Compare the codes", |ui| {
                    note(ui, "On the computer, choose Always trust and check that it shows this code:", t::TEXT);
                    ui.add_space(8.0);
                    // Three screen pixels to the font's one, so still sharp.
                    ui.vertical_centered(|ui| ui.label(RichText::new(code).size(48.0).color(t::TEXT)));
                    ui.add_space(8.0);
                    note(ui, "If it shows a different one, someone is intercepting the connection: choose Deny there.", WARN);
                });
                if wide(ui, "Cancel", None) {
                    self.model.cancel_pairing();
                }
            }
            Some(Pairing::Done(host)) => {
                card(ui, "Paired", |ui| {
                    note(ui, format!("{host} trusts this phone."), GOOD);
                    note(ui, "It can take that back at any time, in its Settings > Access.", MUTED);
                });
                if wide(ui, "Done", None) {
                    self.model.cancel_pairing();
                    self.go(Screen::List);
                }
            }
            other => {
                card(ui, "Pair with a computer", |ui| {
                    note(ui, "Computer's address", MUTED);
                    field(ui, &mut self.address, "e.g. 192.168.1.20");
                    note(ui, "It's on the computer, in the This PC tab.", MUTED);
                    ui.add_space(6.0);
                    note(ui, "This phone's name", MUTED);
                    if field(ui, &mut name, "shown to the computer") {
                        self.model.rename_device(name);
                    }
                    if let Some(Pairing::Failed(e)) = other {
                        note(ui, e, BAD);
                    }
                    ui.add_space(4.0);
                    let ready = !self.address.trim().is_empty();
                    if ui.add_enabled_ui(ready, |ui| wide(ui, "Pair", None)).inner {
                        self.model.pair(self.address.clone());
                    }
                });
            }
        }
    }
}

fn field(ui: &mut Ui, text: &mut String, hint: &str) -> bool {
    let w = ui.available_width() - 16.0;
    t::text_field(ui, text, hint, w).changed()
}

fn describe(s: &HostStatus) -> String {
    let count = |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    format!("{}, {}", count(s.monitors.len(), "display on", "displays on"), count(s.viewers as usize, "person watching", "people watching"))
}

impl eframe::App for App {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        egui::Rgba::from(BACK).to_array()
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        t::whole_pixels(&ctx);
        let scale = ctx.pixels_per_point();
        let covered = (self.system.insets)().map(|px| px as f32 / scale);
        if let Some(w) = &mut self.watch {
            let back = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::BrowserBack));
            let done = egui::CentralPanel::default().frame(egui::Frame::new()).show(ui, |ui| w.show(ui, &self.model, covered, back)).inner;
            if done {
                self.watch = None;
                (self.system.stay_on)(false);
                self.model.refresh();
                ctx.request_repaint();
            }
            return;
        }
        self.model.keep_checking();
        // Android's back button or gesture.
        let back = ctx.input_mut(|i| {
            i.consume_key(egui::Modifiers::NONE, egui::Key::BrowserBack) || i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
        });
        if back && self.ask.take().is_none() {
            self.model.cancel_pairing();
            self.go(Screen::List);
        }
        let [left, top, right, bottom] = covered.map(|pt| pt.ceil() as i8);
        let margin = egui::Margin { left, right, top, bottom };
        let icon = self.icon.as_ref().map(|i| i.id());
        egui::CentralPanel::default().frame(egui::Frame::new().fill(BACK).inner_margin(margin)).show(ui, |ui| {
            t::form(ui, "Odin's Mirror", icon, t::Controls::None, true, |ui| {
                let on_pair = matches!(self.screen, Screen::Pair);
                let mut tab = on_pair;
                t::tab_bar(ui, &mut tab, &[(false, "Computers"), (true, "Pair")], |ui| {
                    // Holds the strip's full height, so the page starts below it.
                    ui.allocate_space(egui::vec2(1.0, ui.available_height()))
                });
                if tab != on_pair {
                    self.model.cancel_pairing();
                    self.go(if tab { Screen::Pair } else { Screen::List });
                }
                ui.add_space(4.0);
                t::scroll_area(ui, "main", |ui| match &self.screen {
                    Screen::List => self.list(ui),
                    Screen::Pair => self.pairing(ui),
                    Screen::Computer(fp) => {
                        let fp = fp.clone();
                        self.computer(ui, &fp);
                    }
                });
            });
        });
    }
}
