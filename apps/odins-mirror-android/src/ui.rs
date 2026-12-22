//! The list of computers with a menu for each, adding one, and settings.
//! (Watching a computer is in `watch`.)

use egui::{Color32, RichText, Ui};
use om_remote::fleet::{self, describe, Live, Target};
use om_remote::Error;
use om_ui::computer::{power_and_displays, About, Picked};
use om_ui::menu::{self, Item};
use om_ui::modal::Question;
use om_ui::{self as t, card, list_item, pill, ListItem, BACK, BAD, GOOD, MUTED, WARN};

use crate::model::{Computer, Model, Pairing};
use crate::share::{self, Share};
use crate::watch::Watch;

/// What the app needs from the phone it runs on.
pub struct System {
    /// Left, top, right, bottom: pixels covered by its bars and keyboard.
    pub insets: Box<dyn Fn() -> [i32; 4]>,
    /// Keep the screen from turning itself off, or stop doing so.
    pub stay_on: Box<dyn Fn(bool)>,
    /// Read the clipboard's text, now or in a moment (empty: it has none).
    pub paste: Box<dyn Fn(Give)>,
}

pub type Give = Box<dyn FnOnce(String) + Send>;

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Computers,
    Settings,
}

/// What to do once "Are you sure?" is answered with Yes, by fingerprint.
enum Sure {
    Do(Target, fleet::Ask),
    Forget(String),
    /// Stop trusting a device.
    Revoke(String),
}

/// Picked on a row or in its menu.
enum Act {
    Open(Computer),
    Pair(String),
    Wake(Computer),
    Rename(String, String),
    Ask(Question, Sure),
}

pub struct App {
    model: Model,
    system: System,
    /// Watching a computer; covers everything else.
    watch: Option<Watch>,
    icon: Option<egui::TextureHandle>,
    tab: Tab,
    /// What's typed in the box on top of the list.
    address: String,
    /// Force programs to close (while the menu asking about it is open).
    force: bool,
    /// Waiting for Yes or No.
    asking: Option<(Question, Sure)>,
    share: Share,
}

pub fn style(ctx: &egui::Context) {
    t::use_touch();
    t::apply(ctx);
    ctx.all_styles_mut(|s| s.interaction.selectable_labels = false);
    ctx.add_plugin(KeepKeyboard);
}

/// Whenever the focus moves, egui has the keyboard put away and brought back, to
/// end half-composed text. Android doesn't give us any, and there it blinks out
/// (or stays away).
struct KeepKeyboard;

impl egui::Plugin for KeepKeyboard {
    fn debug_name(&self) -> &'static str {
        "keep the keyboard up"
    }

    fn output_hook(&mut self, _ctx: &egui::Context, out: &mut egui::FullOutput) {
        if let Some(ime) = &mut out.platform_output.ime {
            ime.should_interrupt_composition = false;
        }
    }
}

/// The icon, on the floating button.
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

fn note(ui: &mut Ui, text: impl Into<String>, color: Color32) {
    ui.add(egui::Label::new(RichText::new(text).color(color)).wrap());
}

fn state_of(l: &Live) -> (&'static str, Color32) {
    let color = match &l.state {
        Some(Ok(_)) => GOOD,
        None | Some(Err(Error::Unreachable)) => MUTED,
        Some(Err(Error::NotTrusted | Error::WrongHost)) => BAD,
        Some(Err(Error::Other(_))) => WARN,
    };
    (l.label(), color)
}

impl App {
    pub fn new(model: Model, system: System, icon: Option<egui::TextureHandle>) -> Self {
        Self { model, system, watch: None, icon, tab: Tab::Computers, address: String::new(), force: false, asking: None, share: Share::default() }
    }

    fn list(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            const ADD: f32 = 64.0;
            let w = ui.available_width() - ADD - ui.spacing().item_spacing.x - 16.0;
            t::text_field(ui, &mut self.address, "Address of a computer or phone", w);
            let typed = !self.address.trim().is_empty();
            if ui.add_enabled_ui(typed, |ui| t::touch_button(ui, "Add", ADD, false, None).clicked()).inner {
                self.model.pair(self.address.trim().to_string());
            }
        });
        ui.add_space(6.0);
        self.pairing(ui);

        let computers = self.model.get().computers.clone();
        let mut acts = Vec::new();
        let name = self.model.get().device_name.clone();
        if let Some((q, fingerprint)) = share::this_phone(ui, &self.model.host, &name) {
            acts.push(Act::Ask(q, Sure::Revoke(fingerprint)));
        }
        ui.add_space(4.0);
        card(ui, "My computers", |ui| {
            if computers.is_empty() {
                note(ui, "None yet. Add a computer or phone running Odin's Mirror by its address, which is under This PC or This phone in the app there. It then has to trust this phone.", MUTED);
            }
            for c in &computers {
                self.computer(ui, c, &mut acts);
            }
        });
        if !computers.is_empty() {
            ui.add_space(4.0);
            ui.vertical_centered(|ui| note(ui, "Tap one to open it. Hold it for more.", MUTED));
        }
        for a in acts {
            self.act(a);
        }
    }

    fn computer(&mut self, ui: &mut Ui, c: &Computer, acts: &mut Vec<Act>) {
        let l = self.model.fleet.get(&c.fingerprint);
        let (state, color) = state_of(&l);
        let (detail, detail_color) = match l.news() {
            _ if l.busy => ("Sending...", MUTED),
            Some(Ok(done)) => (done.as_str(), GOOD),
            Some(Err(e)) => (e.as_str(), BAD),
            None => (c.address.as_str(), MUTED),
        };
        let item = ListItem { title: c.title(), detail, detail_color, child: false };
        let (row, ()) = list_item(ui, &c.fingerprint, item, |ui| {
            pill(ui, state, color);
        });
        let on = matches!(l.state, Some(Ok(_)));
        if row.clicked() {
            if on {
                acts.push(Act::Open(c.clone()));
            } else if let Some(p) = row.interact_pointer_pos() {
                // Its menu has what can be done about that.
                menu::open(ui.ctx(), row.id, p);
            }
        }
        menu::context(&row, |m| {
            match &l.state {
                Some(Ok(s)) => m.note(&describe(s), MUTED),
                Some(Err(e)) => m.note(&e.to_string(), WARN),
                None => m.note("Checking...", MUTED),
            }
            if m.item(Item::new("View and control").good().enabled(on)) {
                acts.push(Act::Open(c.clone()));
            }
            if matches!(l.state, Some(Err(Error::NotTrusted))) && m.item("Ask it to trust this phone") {
                acts.push(Act::Pair(c.address.clone()));
            }
            m.separator();
            let about = About { name: c.title(), known: true, can_wake: !c.wake.is_empty(), this: "this phone", phone: c.phone };
            match power_and_displays(m, &about, Some(&l), &mut self.force) {
                Some(Picked::Do(ask)) => acts.push(Act::Ask(t::computer::question(c.title(), &ask), Sure::Do(c.target(), ask))),
                Some(Picked::Wake) => acts.push(Act::Wake(c.clone())),
                None => {}
            }
            m.separator();
            m.submenu("Rename", |m| {
                let mut label = c.label.clone();
                if menu::text_box(m, "Name", &mut label, &c.name) {
                    acts.push(Act::Rename(c.fingerprint.clone(), label));
                }
            });
            if m.item("Copy address") {
                m.ctx().copy_text(c.address.clone());
            }
            m.submenu(Item::new("Forget").bad(), |m| {
                let question = format!("Forget {}?", c.title());
                let detail = "This only takes it off this phone. It still trusts this phone until you revoke that there.";
                if m.ask(&question, detail, "Forget", Some(BAD), |_| {}) {
                    acts.push(Act::Ask(Question::new(question, detail), Sure::Forget(c.fingerprint.clone())));
                }
            });
        });
    }

    fn act(&mut self, a: Act) {
        match a {
            Act::Open(c) => {
                (self.system.stay_on)(true);
                self.watch = Some(Watch::new(self.model.watch(&c), self.icon.as_ref().map(|i| i.id()), self.model.button()));
            }
            Act::Pair(address) => self.model.pair(address),
            Act::Wake(c) => self.model.fleet.wake(&c.target(), c.wake.clone()),
            Act::Rename(fingerprint, label) => self.model.rename(&fingerprint, label),
            Act::Ask(q, sure) => self.asking = Some((q, sure)),
        }
    }

    /// Nothing happens to a computer without a Yes.
    fn ask_if_sure(&mut self, ctx: &egui::Context) {
        let Some((q, _)) = &mut self.asking else { return };
        let Some(yes) = q.show(ctx) else { return };
        match self.asking.take() {
            Some((_, Sure::Do(to, ask))) if yes => self.model.fleet.send(&to, ask),
            Some((_, Sure::Forget(fingerprint))) if yes => self.model.forget(&fingerprint),
            Some((_, Sure::Revoke(fingerprint))) if yes => self.model.host.door.trust.revoke(&fingerprint),
            _ => {}
        }
    }

    /// How asking a computer to trust this phone is going.
    fn pairing(&mut self, ui: &mut Ui) {
        let Some(state) = self.model.get().pairing.clone() else { return };
        let mut close = "Stop asking";
        match state {
            Pairing::Connecting => card(ui, "Asking it to trust this phone", |ui| note(ui, "Connecting...", MUTED)),
            Pairing::Waiting(code) => card(ui, "Compare the codes", |ui| {
                note(ui, "On the other device, choose Always trust and check that it shows this code:", t::TEXT);
                ui.add_space(8.0);
                // Three screen pixels to the font's one, so still sharp.
                ui.vertical_centered(|ui| ui.label(RichText::new(code).size(48.0).color(t::TEXT)));
                ui.add_space(8.0);
                note(ui, "If it shows a different one, someone is intercepting the connection: choose Deny there.", WARN);
            }),
            Pairing::Done(host) => {
                close = "Done";
                self.address.clear();
                card(ui, "Added", |ui| {
                    note(ui, format!("{host} trusts this phone."), GOOD);
                    note(ui, "It can take that back at any time.", MUTED);
                });
            }
            Pairing::Failed(e) => {
                close = "Close";
                card(ui, "Not added", |ui| note(ui, e, BAD));
            }
        }
        if wide(ui, close, None) {
            self.model.cancel_pairing();
        }
        ui.add_space(6.0);
    }

    fn settings(&mut self, ui: &mut Ui) {
        let mut name = self.model.get().device_name.clone();
        card(ui, "This phone", |ui| {
            note(ui, "Name", MUTED);
            if field(ui, &mut name, "shown to others") {
                self.model.rename_device(name);
            }
            note(ui, "What others call it.", MUTED);
        });
        ui.add_space(4.0);
        self.share.settings(ui, &self.model.host);
        ui.add_space(4.0);
        card(ui, "Viewing a computer or phone", |ui| {
            let mut on = !self.model.get().no_remember;
            if t::checkbox(ui, &mut on, "Remember how I leave each one").changed() {
                self.model.set_remember(on);
            }
            note(ui, "Sound, which screen and the speed readings are the same next time you open it.", MUTED);
        });
        ui.add_space(4.0);
        card(ui, "Odin's Mirror", |ui| note(ui, concat!("Version ", env!("CARGO_PKG_VERSION")), MUTED));
    }
}

fn field(ui: &mut Ui, text: &mut String, hint: &str) -> bool {
    let w = ui.available_width() - 16.0;
    t::text_field(ui, text, hint, w).changed()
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
        let whole = ctx.content_rect();
        t::set_safe_area(&ctx, egui::Rect::from_min_max(whole.min + egui::vec2(covered[0], covered[1]), whole.max - egui::vec2(covered[2], covered[3])));
        // Whoever asks to be let in comes before everything else.
        self.model.host.on_screen();
        let asked = self.share.requests(&ctx, &self.model.host);
        if asked && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::BrowserBack)) {
            self.share.back();
        }
        if let Some(w) = &mut self.watch {
            w.covered = asked;
            if w.control_changed() {
                self.model.fleet.refresh(); // Locking it goes along with it.
            }
            let back = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::BrowserBack));
            let done = egui::CentralPanel::default().frame(egui::Frame::new()).show(ui, |ui| w.show(ui, &self.model, &self.system, covered, back)).inner;
            if done {
                self.watch = None;
                (self.system.stay_on)(false);
                self.model.fleet.refresh();
                ctx.request_repaint();
            }
            return;
        }
        self.model.keep_checking();
        // Android's back button or gesture: out of whatever is on top.
        let back = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::BrowserBack));
        if back && self.asking.take().is_none() && !menu::back(&ctx) {
            if self.tab != Tab::Computers {
                self.tab = Tab::Computers;
            } else {
                self.model.cancel_pairing();
            }
        }
        // Clear of the status bar and such, with a little room at the sides.
        let [left, top, right, bottom] = covered.map(|pt| (pt.ceil() + 6.0) as i8);
        let margin = egui::Margin { left, right, top, bottom };
        egui::CentralPanel::default().frame(egui::Frame::new().fill(BACK).inner_margin(margin)).show(ui, |ui| {
            t::tab_bar(ui, &mut self.tab, &[(Tab::Computers, "Computers"), (Tab::Settings, "Settings")], |ui| {
                // Holds the strip's full height, so the page starts below it.
                ui.allocate_space(egui::vec2(1.0, ui.available_height()))
            });
            ui.add_space(4.0);
            t::scroll_area(ui, "main", |ui| match self.tab {
                Tab::Computers => self.list(ui),
                Tab::Settings => self.settings(ui),
            });
        });
        self.ask_if_sure(&ctx);
    }
}
