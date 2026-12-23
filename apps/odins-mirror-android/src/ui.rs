//! The list of computers with a menu for each, adding one, and settings.
//! (Watching a computer is in `watch`.)

use egui::{Color32, RichText, Ui};
use om_friends::account::Cmd;
use om_proto::identity::{FriendList, Machine};
use om_remote::fleet::{self, describe, Live, Target};
use om_remote::releases::REPO;
use om_remote::Error;
use om_ui::computer::{power_and_displays, About, Picked};
use om_ui::menu::{self, Item};
use om_ui::modal::Question;
use om_ui::{self as t, card, list_item, pill, ListItem, BACK, BAD, GOOD, MUTED, TEXT, WARN};

use crate::friends::{self, only_an_address, shared_by};
use crate::model::{At, Computer, Model, Pairing, Place};
use crate::phone::{self, Do};
use crate::share::{self, Share};
use crate::updates::State;
use crate::watch::Watch;

/// What the app needs from the phone it runs on.
pub struct System {
    /// Left, top, right, bottom: pixels covered by its bars and keyboard.
    pub insets: Box<dyn Fn() -> [i32; 4]>,
    /// Keep the screen from turning itself off, or stop doing so.
    pub stay_on: Box<dyn Fn(bool)>,
    /// Read the clipboard's text, now or in a moment (empty: it has none).
    pub paste: std::sync::Arc<dyn Fn(Give) + Send + Sync>,
}

pub type Give = Box<dyn FnOnce(String) + Send>;

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Computers,
    Settings,
}

/// Pages of the settings.
#[derive(Clone, Copy, PartialEq)]
pub enum Page {
    Sharing,
    App,
    Account,
}

/// What to do once "Are you sure?" is answered with Yes, by fingerprint.
pub enum Sure {
    Do(Target, fleet::Ask),
    Forget(String),
    /// Stop trusting a device.
    Revoke(String),
    RemoveFriend(String),
    /// Accept that something else is there now.
    TrustNew(Computer),
}

/// Picked on a row or in its menu.
pub enum Act {
    Open(Place),
    /// Ask it to trust this phone.
    Pair(Target),
    Wake(Computer),
    Rename(String, String),
    Ask(Question, Sure),
    AddFriend(String),
    /// Decline or cancel a request (removing a friend is asked about first).
    DropRequest(String),
    Settings(Page),
}

pub struct App {
    pub(crate) model: Model,
    system: System,
    /// Watching a computer; covers everything else.
    watch: Option<Watch>,
    icon: Option<egui::TextureHandle>,
    tab: Tab,
    /// What's typed in the box on top of the list.
    address: String,
    /// Force programs to close (while the menu asking about it is open).
    pub(crate) force: bool,
    /// Waiting for Yes or No.
    asking: Option<(Question, Sure)>,
    share: Share,
    page: Page,
    pub(crate) account_form: t::account::Form,
    pub(crate) show_offline: bool,
    /// Whether the phone has a network, as of the last frame.
    connected: bool,
}

pub fn style(ctx: &egui::Context) {
    t::use_touch();
    t::apply(ctx);
    ctx.all_styles_mut(|s| s.interaction.selectable_labels = false);
    ctx.add_plugin(KeepKeyboard::default());
    #[cfg(target_os = "android")]
    ctx.add_plugin(CopyHere);
}

/// Whenever the focus moves, egui has the keyboard put away and brought back, to
/// end half-composed text. Android doesn't give us any, and there it blinks out
/// (or stays away). It also goes away with a box that's out of sight, as the one
/// being typed in is for a moment when the keyboard comes up over it.
#[derive(Default)]
struct KeepKeyboard {
    /// The box it's up for.
    typing_in: Option<(egui::Id, egui::output::IMEOutput)>,
}

impl egui::Plugin for KeepKeyboard {
    fn debug_name(&self) -> &'static str {
        "keep the keyboard up"
    }

    fn output_hook(&mut self, ctx: &egui::Context, out: &mut egui::FullOutput) {
        let focused = ctx.memory(|m| m.focused());
        match &mut out.platform_output.ime {
            Some(ime) => {
                ime.should_interrupt_composition = false;
                self.typing_in = focused.map(|id| (id, *ime));
            }
            None => {
                self.typing_in = self.typing_in.take().filter(|(id, _)| Some(*id) == focused);
                out.platform_output.ime = self.typing_in.as_ref().map(|(_, ime)| *ime);
            }
        }
    }
}

/// What's copied in the app goes on the clipboard through Android: egui knows no
/// way there.
#[cfg(target_os = "android")]
struct CopyHere;

#[cfg(target_os = "android")]
impl egui::Plugin for CopyHere {
    fn debug_name(&self) -> &'static str {
        "copy to Android's clipboard"
    }

    fn output_hook(&mut self, _ctx: &egui::Context, out: &mut egui::FullOutput) {
        out.platform_output.commands.retain(|c| match c {
            egui::OutputCommand::CopyText(text) => {
                crate::phone::call(crate::phone::Do::Copy { text, ours: true });
                false
            }
            _ => true,
        });
    }
}

/// The icon, on the floating button.
pub fn icon(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let png = include_bytes!("../../odins-mirror/assets/odins_mirror_64.png");
    let i = image::load_from_memory(png).ok()?.into_rgba8();
    let size = [i.width() as usize, i.height() as usize];
    Some(ctx.load_texture("icon", egui::ColorImage::from_rgba_unmultiplied(size, &i), egui::TextureOptions::LINEAR))
}

pub fn wide(ui: &mut Ui, text: &str, color: Option<Color32>) -> bool {
    let w = ui.available_width();
    t::touch_button(ui, text, w, false, color).clicked()
}

pub fn note(ui: &mut Ui, text: impl Into<String>, color: Color32) {
    ui.add(egui::Label::new(RichText::new(text).color(color)).wrap());
}

fn state_of(l: &Live) -> (&'static str, Color32) {
    let color = match &l.state {
        // It's on; that it doesn't trust this phone is for its menu to say.
        Some(Ok(_) | Err(Error::NotTrusted)) => return ("On", GOOD),
        None | Some(Err(Error::Unreachable)) => MUTED,
        Some(Err(Error::WrongHost)) => return ("Identity changed", BAD),
        Some(Err(Error::Other(_))) => WARN,
    };
    (l.label(), color)
}

impl App {
    pub fn new(model: Model, system: System, icon: Option<egui::TextureHandle>) -> Self {
        Self { model, system, watch: None, icon, tab: Tab::Computers, address: String::new(), force: false, asking: None, share: Share::default(), page: Page::Sharing, account_form: Default::default(), show_offline: false, connected: true }
    }

    fn list(&mut self, ui: &mut Ui) {
        let st = self.model.account.state();
        let signed_in = self.model.get().signed_in.is_some();
        let friends = if signed_in { st.friends.clone() } else { FriendList::default() };
        let mut acts = Vec::new();
        self.add_box(ui, signed_in, &mut acts);
        if let Some(n) = &st.notice {
            note(ui, n, WARN);
        }
        if !self.connected {
            note(ui, "No internet connection. Computers and friends show here again once the phone is back online.", WARN);
        } else if signed_in && st.out_of_date() {
            note(ui, om_friends::account::OUT_OF_DATE, WARN);
        }
        ui.add_space(6.0);
        if signed_in && self.account_form.reminder(ui, &st) {
            acts.push(Act::Settings(Page::Account));
        }
        self.update_card(ui);
        self.pairing(ui);
        friends::requests(ui, &friends, &mut acts);

        let name = self.model.get().device_name.clone();
        if let Some((q, fingerprint)) = share::this_phone(ui, &self.model.host, &name, &mut self.share.guide) {
            acts.push(Act::Ask(q, Sure::Revoke(fingerprint)));
        }
        let transfers = &self.model.host.transfers;
        for i in transfers.list() {
            ui.add_space(4.0);
            card(ui, &format!("Files from {}", i.from), |ui| t::transfers::show(ui, transfers, &i));
        }
        if transfers.busy() {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
        }
        ui.add_space(4.0);
        let computers = self.model.get().computers.clone();
        card(ui, "My computers", |ui| {
            let me = self.model.get().signed_in.as_ref().map(|a| a.username.clone());
            let own = |c: &Computer| me.is_some().then(|| st.mine_with(&c.fingerprint)).flatten();
            let mine: Vec<_> = computers.iter().filter(|c| own(c).is_some() || shared_by(c, &friends).is_none()).collect();
            let devices: Vec<_> = st
                .mine
                .iter()
                .filter(|_| me.is_some())
                .filter(|d| match &d.shared {
                    Some(s) => !mine.iter().any(|c| c.fingerprint == s.fingerprint),
                    None => !mine.iter().any(|c| c.name == d.name),
                })
                .collect();
            if me.is_some() && st.old_server {
                note(ui, "Your identity server needs updating to show your other devices here.", MUTED);
            }
            if mine.is_empty() && devices.is_empty() {
                note(ui, "Add a computer or phone running Odin's Mirror by its address, above (it's under This PC or This phone in the app there), or sign in to the same account on it.", MUTED);
            }
            for c in mine {
                let machine = own(c);
                self.computer(ui, c, me.as_deref().zip(machine.as_ref()), &mut acts);
            }
            for (n, d) in devices.into_iter().enumerate() {
                match (&d.shared, &me) {
                    (Some(s), Some(me)) => {
                        let machine = Machine { id: s.machine, name: d.name.clone(), accepts_friends: true };
                        self.shared_device(ui, me, &machine, "Signed in to your account", &mut acts);
                    }
                    _ => {
                        let item = ListItem { title: &d.name, detail: "Start sharing on it to connect", detail_color: MUTED, child: false };
                        let _ = list_item(ui, ("resting", n), item, |ui| pill(ui, "Not shared", MUTED));
                    }
                }
            }
        });
        ui.add_space(4.0);
        self.friends(ui, &friends, signed_in, &mut acts);
        ui.vertical_centered(|ui| note(ui, "Tap a computer to open it. Hold anything here for more.", MUTED));
        for a in acts {
            self.act(a);
        }
    }

    /// Where new computers and friends come from.
    fn add_box(&mut self, ui: &mut Ui, signed_in: bool, acts: &mut Vec<Act>) {
        ui.horizontal(|ui| {
            const ADD: f32 = 64.0;
            let w = ui.available_width() - ADD - ui.spacing().item_spacing.x - 16.0;
            let hint = if signed_in { "Address, or a friend's username" } else { "Address of a computer or phone" };
            let edit = t::text_field(ui, &mut self.address, hint, w);
            let typed = self.address.trim().to_string();
            let add = ui.add_enabled_ui(!typed.is_empty(), |ui| t::touch_button(ui, "Add", ADD, false, None)).inner;
            let id = add.id.with("menu");
            if add.clicked() || edit.lost_focus() && !typed.is_empty() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                menu::open(ui.ctx(), id, add.rect.left_bottom() + egui::vec2(0.0, 2.0));
            }
            let known = self.model.find(&typed);
            let mut done = false;
            menu::show(ui.ctx(), id, |m| {
                if m.item(Item::new("Connect to it").good()) {
                    let new = || {
                        let address = om_remote::with_default_port(&typed);
                        Place { title: address.clone(), at: At::Address { address, fingerprint: None } }
                    };
                    acts.push(Act::Open(known.as_ref().map_or_else(new, Computer::place)));
                    done = true;
                }
                if m.item("Ask it to trust this phone") {
                    let address = Some(om_remote::with_default_port(&typed));
                    acts.push(Act::Pair(known.as_ref().map_or_else(|| Target { address, ..Default::default() }, |c| self.model.target(c))));
                    done = true;
                }
                match &known {
                    Some(_) => m.note("Known: if a different device answers there, it's refused.", GOOD),
                    None => m.note("Someone there is asked to let you in.", MUTED),
                }
                m.separator();
                if m.item(Item::new("Send a friend request").enabled(signed_in && !only_an_address(&typed))) {
                    acts.push(Act::AddFriend(typed.clone()));
                    done = true;
                }
                if !signed_in {
                    m.note("Sign in (Settings > Account) to add friends.", MUTED);
                }
            });
            if done {
                self.address.clear();
            }
        });
    }

    /// A row for one computer. `shared`: the friend sharing it right now, and
    /// what it is to the identity server.
    pub(crate) fn computer(&mut self, ui: &mut Ui, c: &Computer, shared: Option<(&str, &Machine)>, acts: &mut Vec<Act>) {
        let l = self.model.fleet.get(&c.fingerprint);
        // (Or its address is something else's by now.)
        let unreachable = match l.state {
            // It was reached, but not at its address.
            Some(Ok(_) | Err(Error::NotTrusted)) if l.through => true,
            None | Some(Err(Error::Unreachable)) => true,
            Some(Err(Error::WrongHost)) => shared.is_some(),
            _ => false,
        };
        // Shared through an account right now: it's on, whether or not its address
        // works from here.
        let account = self.model.account.state();
        let own = shared.is_some_and(|(u, _)| self.model.get().signed_in.as_ref().is_some_and(|a| a.username == u));
        let (state, color) = match shared {
            Some(_) if unreachable => ("On", GOOD),
            None if unreachable && account.resting(&c.name) => ("Not shared", MUTED),
            _ => state_of(&l),
        };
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
        let changed = matches!(l.state, Some(Err(Error::WrongHost))) && shared.is_none();
        // If it doesn't trust this phone, someone there is asked.
        let on = !l.through && matches!(l.state, Some(Ok(_) | Err(Error::NotTrusted)));
        // The way in that works.
        let through = shared.map(|(friend, m)| friends::through(friend, m, c.title()));
        let way = if on { Some(c.place()) } else { through.clone().filter(|_| !changed) };
        if row.clicked() {
            if let Some(p) = &way {
                acts.push(Act::Open(p.clone()));
            } else if let Some(p) = row.interact_pointer_pos() {
                // Its menu has what can be done about that.
                menu::open(ui.ctx(), row.id, p);
            }
        }
        menu::context(&row, |m| {
            let to = self.model.target(c);
            self.model.fleet.look(&to);
            let l = self.model.fleet.get(&c.fingerprint);
            match &l.state {
                Some(Err(_)) if l.finding => m.note("Checking...", MUTED),
                Some(Ok(s)) => m.note(&describe(s), MUTED),
                Some(Err(Error::NotTrusted)) => m.note("It doesn't trust this phone, so someone there is asked to let you in.", MUTED),
                Some(Err(Error::Unreachable | Error::WrongHost)) if through.is_some() => m.note(&format!("Its address doesn't work from here, so it's reached through {} account.", if own { "your" } else { "your friend's" }), MUTED),
                Some(Err(e)) => m.note(&e.to_string(), WARN),
                None => m.note("Checking...", MUTED),
            }
            if m.item(Item::new("View and control").good().enabled(way.is_some())) {
                acts.extend(way.clone().map(Act::Open));
            }
            if let (Some((friend, _)), Some(p)) = (shared, &through) {
                if on && m.item(&*format!("Connect through {}", if own { "your account" } else { friend })) {
                    acts.push(Act::Open(p.clone()));
                }
            }
            if changed && m.item(Item::new("Trust new identity").warn()) {
                let q = Question::new(
                    format!("Trust the new identity of {}?", c.title()),
                    "Its identity isn't the one it had before. That's expected if it was reinstalled or its keys were reset. If not, something may be posing as it.",
                );
                acts.push(Act::Ask(q, Sure::TrustNew(c.clone())));
            }
            m.separator();
            let about = About { name: c.title(), known: true, can_wake: !c.wake.is_empty(), this: "this phone", phone: c.phone, can_ask: true };
            match power_and_displays(m, &about, Some(&l), &mut self.force) {
                Some(Picked::Do(ask)) => acts.push(Act::Ask(t::computer::question(c.title(), &ask), Sure::Do(to.clone(), ask))),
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
            let trusted = matches!(l.state, Some(Ok(_)));
            if m.item(Item::new(if trusted { "Trusts this phone" } else { "Ask it to trust this phone" }).enabled(!trusted).current(trusted)) {
                acts.push(Act::Pair(to.clone()));
            }
            m.separator();
            m.submenu(Item::new("Forget").bad(), |m| {
                let question = format!("Forget {}?", c.title());
                let detail = "It leaves this list, with its name and how you left its viewer. If it trusts this phone, it does so until you revoke that there.";
                if m.ask(&question, detail, "Forget", Some(BAD), |_| {}) {
                    acts.push(Act::Ask(Question::new(question, detail), Sure::Forget(c.fingerprint.clone())));
                }
            });
        });
    }

    fn act(&mut self, a: Act) {
        match a {
            Act::Open(place) => {
                crate::clip::begin();
                (self.system.stay_on)(true);
                self.watch = Some(Watch::new(self.model.watch(place), self.icon.as_ref().map(|i| i.id()), self.model.button()));
            }
            Act::Pair(to) => self.model.pair(to),
            Act::Wake(c) => self.model.fleet.wake(&self.model.target(&c), c.wake.clone()),
            Act::Rename(fingerprint, label) => self.model.rename(&fingerprint, label),
            Act::Ask(q, sure) => self.asking = Some((q, sure)),
            Act::AddFriend(name) => self.model.account.send(Cmd::AddFriend(name)),
            Act::DropRequest(name) => self.model.account.send(Cmd::RemoveFriend(name)),
            Act::Settings(page) => (self.tab, self.page) = (Tab::Settings, page),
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
            Some((_, Sure::RemoveFriend(name))) if yes => self.model.account.send(Cmd::RemoveFriend(name)),
            Some((_, Sure::TrustNew(c))) if yes => {
                let at = At::Address { address: c.address.clone(), fingerprint: None };
                self.act(Act::Open(Place { title: c.title().into(), at }));
            }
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
        let pages = [(Page::Sharing, "Sharing"), (Page::App, "This app"), (Page::Account, "Account")];
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let w = (ui.available_width() - 8.0) / 3.0;
            for (page, name) in pages {
                if t::touch_button(ui, name, w, self.page == page, None).clicked() {
                    self.page = page;
                }
            }
        });
        ui.add_space(4.0);
        match self.page {
            Page::Sharing => self.share.settings(ui, &self.model.host),
            Page::App => self.this_app(ui),
            Page::Account => self.account(ui),
        }
    }

    fn this_app(&mut self, ui: &mut Ui) {
        let mut name = self.model.get().device_name.clone();
        card(ui, "This phone", |ui| {
            note(ui, "Name", MUTED);
            if field(ui, &mut name, "shown to others") {
                self.model.rename_device(name);
            }
            note(ui, "What others call it.", MUTED);
        });
        ui.add_space(4.0);
        card(ui, "Viewing a computer or phone", |ui| {
            let mut on = !self.model.get().no_remember;
            if t::checkbox(ui, &mut on, "Remember how I leave each one").changed() {
                self.model.set_remember(on);
            }
            note(ui, "Sound, volume, which screen, smooth video and the speed readings are the same next time you open it.", MUTED);
            let mut on = self.model.get().smooth_video;
            if t::checkbox(ui, &mut on, "Smooth video").changed() {
                self.model.set_smooth_video(on);
            }
            note(ui, "Frames evenly spaced, so an uneven connection doesn't judder. Adds about one frame of delay. Each viewer's menu can differ.", MUTED);
        });
        ui.add_space(4.0);
        card(ui, "Odin's Mirror", |ui| {
            note(ui, concat!("Version ", env!("CARGO_PKG_VERSION")), MUTED);
            let mut on = !self.model.get().no_update_check;
            if t::checkbox(ui, &mut on, "Check for updates automatically").changed() {
                self.model.set_update_check(on);
            }
            let state = self.model.updates.state();
            let (says, color) = match &state {
                State::Checking => ("Checking...", MUTED),
                State::Latest => ("There's no newer version for phones.", GOOD),
                State::Failed(e) => (e.as_str(), BAD),
                _ => ("", MUTED),
            };
            if !says.is_empty() {
                note(ui, says, color);
            }
            self.update(ui, &state, false);
            if !matches!(state, State::Checking | State::Downloading(_) | State::Installing(_)) && wide(ui, "Check now", None) {
                self.model.updates.check_now();
            }
            if wide(ui, "Source on GitHub", None) {
                phone::call(Do::Browse(&format!("https://github.com/{REPO}")));
            }
        });
    }

    fn update_card(&self, ui: &mut Ui) {
        let Some(state) = self.model.updates.news() else { return };
        let title = if matches!(state, State::Downloading(_) | State::Installing(_)) { "Updating" } else { "Update available" };
        card(ui, title, |ui| self.update(ui, &state, true));
        ui.add_space(4.0);
    }

    /// The update there is, if there's one, and how far it has got.
    fn update(&self, ui: &mut Ui, state: &State, later: bool) {
        let updates = &self.model.updates;
        let (r, go) = match state {
            State::Available(r) => {
                note(ui, format!("Odin's Mirror {} is ready to install. You have {}.", r.version, env!("CARGO_PKG_VERSION")), TEXT);
                note(ui, "The app closes to install it, which ends any sharing or viewing. Update your computers too, so they keep working together.", MUTED);
                (r, "Update")
            }
            State::Permission(r) => {
                note(ui, "Android wants to know that this app may install its updates. Turn on Allow from this source and come back. That's needed once.", WARN);
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(500));
                updates.go_on();
                (r, "Update")
            }
            State::NotInstalled(r, why) => {
                note(ui, format!("Odin's Mirror {} didn't install: {why}.", r.version), BAD);
                (r, "Try again")
            }
            State::Downloading(r) => {
                note(ui, format!("Downloading Odin's Mirror {}...", r.version), TEXT);
                let w = ui.available_width();
                t::progress(ui, updates.progress(), w);
                return;
            }
            State::Installing(r) => {
                note(ui, format!("Installing Odin's Mirror {}. If Android asks, choose Update. Open the app again once it has closed.", r.version), TEXT);
                return;
            }
            State::Idle | State::Checking | State::Latest | State::Failed(_) => return,
        };
        if wide(ui, go, Some(GOOD)) {
            updates.install(r.clone());
        }
        if wide(ui, "What's new", None) {
            phone::call(Do::Browse(&r.page));
        }
        if later && wide(ui, "Later", None) {
            updates.later(r);
        }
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
        self.model.account.on_screen();
        ctx.request_repaint_after(om_friends::account::FRAME_EVERY);
        let asked = self.share.requests(&ctx, &self.model.host);
        if asked && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::BrowserBack)) {
            self.share.back();
        }
        if !asked && self.watch.is_none() {
            if self.share.guide.is_some() && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::BrowserBack)) {
                self.share.guide = None;
            }
            self.share.show_guide(&ctx);
        }
        if let Some(w) = &mut self.watch {
            w.covered = asked;
            if w.control_changed() {
                self.model.fleet.refresh(); // Locking it goes along with it.
            }
            let back = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::BrowserBack));
            let done = egui::CentralPanel::default().frame(egui::Frame::new()).show(ui, |ui| w.show(ui, &self.model, &self.system, covered, back)).inner;
            if done {
                // Its menu here goes by what it is, also when it doesn't trust this phone.
                if let (Some(f), phone) = w.what() {
                    self.model.set_phone(&f, phone);
                }
                self.watch = None;
                (self.system.stay_on)(false);
                self.model.fleet.refresh();
                ctx.request_repaint();
            }
            return;
        }
        self.model.keep_checking();
        let connected = om_host::connected();
        if connected && !self.connected {
            // Back online: don't wait for the next try.
            self.model.account.send(om_friends::account::Cmd::Look);
            self.model.fleet.refresh();
        }
        self.connected = connected;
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
        // (Not as the panel's margin: that only goes up to 127, and a keyboard is taller.)
        let [left, top, right, bottom] = covered.map(|pt| pt.ceil() + 6.0);
        let page = egui::Rect::from_min_max(whole.min + egui::vec2(left, top), whole.max - egui::vec2(right, bottom));
        ui.painter().rect_filled(whole, 0.0, BACK);
        ui.scope_builder(egui::UiBuilder::new().max_rect(page), |ui| {
            let asked = self.model.account.state().friends.incoming.len();
            let computers = if asked > 0 { format!("Computers ({asked})") } else { "Computers".into() };
            t::tab_bar(ui, &mut self.tab, &[(Tab::Computers, computers.as_str()), (Tab::Settings, "Settings")], |ui| {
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
