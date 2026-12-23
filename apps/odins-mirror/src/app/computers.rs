//! The Computers tab: one list of everything there is to connect to, and this
//! PC. A computer is a row, whoever's it is and however it's reached; a friend
//! is the heading over theirs; a connection is the state of a row. What can be
//! done to a row is in its menu (right-click), and a double click opens it.

use egui::{Color32, RichText};
use om_proto::identity::{FriendList, Machine, MyDevice};
use om_remote::fleet::{describe, Ask, Live, Target as Remote};
use om_remote::Error;

use super::{how_long, App, Pending, SettingsPage, SharingKey, Tab};
use om_friends::account::{AccountState, Cmd as AccountCmd};
use om_friends::upnp::UpnpStatus;
use om_proto::ControllerState;

use crate::host::{Allowed, HostConfig, Sharing};
use crate::launcher::{self, RecentHost, SessionStatus, Target, Via, ViewerSession};
use crate::ui_theme::menu::{self, Item, Menu};
use crate::ui_theme::modal::Question;
use crate::ui_theme::{self as t, card, card_head, list_item, pill, ListItem, BAD, GOOD, MUTED, TEXT, WARN};

/// Something to do once the list is drawn.
enum Act {
    /// Open a viewer, or bring the one that's open to the front.
    Open(Whom),
    Close(u64),
    /// Stop showing how a viewer that's gone ended.
    Dismiss(u64),
    /// Ask it (it's called this here) to trust this PC.
    Pair(Remote, String),
    Rename(String, String),
    /// Do this if the answer to the question is yes.
    Ask(Question, Sure),
    AddFriend(String),
    /// Decline or cancel a request (removing a friend is asked about first).
    DropRequest(String),
    Settings(SettingsPage),
}

#[derive(Clone)]
enum Whom {
    Direct(String),
    Friend(String, Machine),
    Session(u64),
}

/// What waits for "yes, I'm sure".
pub(super) enum Sure {
    Control(Remote, Ask),
    Forget(String),
    RemoveFriend(String),
    Revoke(String),
    TrustNew(u64),
}

/// The state of a row, from its viewer window and from the computer itself.
struct State {
    pill: Option<(String, Color32)>,
    detail: Option<(String, Color32)>,
    /// All there is to say, for pointing at.
    hover: String,
    /// It answered as a different computer than before.
    changed: bool,
}

impl App {
    pub(super) fn computers_tab(&mut self, ui: &mut egui::Ui, cfg: &HostConfig) {
        crate::controls::keep_fresh(ui.ctx());
        let st = self.account.state();
        let signed_in = self.client.account.is_some();
        let list = if signed_in { st.friends.clone() } else { FriendList::default() };
        let mut acts = Vec::new();

        self.add_box(ui, signed_in, &mut acts);
        let old = (signed_in && st.out_of_date()).then_some(om_friends::account::OUT_OF_DATE);
        for (text, color) in [(self.connect_error.as_deref(), BAD), (st.notice.as_deref(), WARN), (old, WARN)] {
            if let Some(text) = text {
                ui.add(egui::Label::new(RichText::new(text).color(color)).wrap());
            }
        }
        // Asking a computer that isn't in the list yet.
        if self.controls.asking().is_some_and(|a| a.through.is_none() && a.address.as_ref().is_none_or(|a| self.client.find(a).is_none())) {
            self.controls.show(ui, &self.client);
        }
        ui.add_space(4.0);

        if signed_in && self.account_form.reminder(ui, &st) {
            (self.tab, self.settings_page) = (Tab::Settings, SettingsPage::Account);
        }
        requests(ui, &list, &mut acts);
        self.this_pc(ui, cfg, &mut acts);
        ui.add_space(8.0);
        self.my_computers(ui, &st, &mut acts);
        self.friends(ui, &list, signed_in.then(|| st.no_friends()), &mut acts);

        ui.vertical_centered(|ui| ui.label(RichText::new("Right-click anything here for more. Double-click a computer to open it.").color(MUTED)));
        for a in acts {
            self.act(a);
        }
    }

    /// Where new computers and friends come from.
    fn add_box(&mut self, ui: &mut egui::Ui, signed_in: bool, acts: &mut Vec<Act>) {
        let typed = self.address.trim().to_string();
        ui.horizontal(|ui| {
            let hint = if signed_in { "Address of a computer, or a friend's username" } else { "Address of a computer, e.g. 192.168.1.20" };
            let w = ui.available_width() - 62.0;
            let edit = t::text_field(ui, &mut self.address, hint, w);
            let add = ui.add_enabled_ui(!typed.is_empty(), |ui| t::button(ui, "Add")).inner;
            let id = add.id.with("menu");
            let at = add.rect.left_bottom() + egui::vec2(0.0, 2.0);
            if add.clicked() {
                menu::open(ui.ctx(), id, at);
            } else if edit.lost_focus() && !typed.is_empty() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                if !signed_in || only_an_address(&typed) {
                    acts.push(Act::Open(Whom::Direct(launcher::with_default_port(&typed))));
                    self.address.clear();
                } else {
                    menu::open(ui.ctx(), id, at);
                }
            }
            let address = launcher::with_default_port(&typed);
            let known = self.client.find(&address).is_some_and(|r| r.fingerprint.is_some());
            let mut done = false;
            menu::show(ui.ctx(), id, |m| {
                if m.item(Item::new("Connect to this computer").good()) {
                    acts.push(Act::Open(Whom::Direct(address.clone())));
                    done = true;
                }
                if m.item("Ask it to trust this PC") {
                    acts.push(Act::Pair(self.remote(&Whom::Direct(address.clone()), None), address.clone()));
                    done = true;
                }
                m.note(if known { "Known: if a different computer answers there, it's refused." } else { "Someone there is asked to let you in." }, if known { GOOD } else { MUTED });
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

    // ------------------------------------------------------------ this pc

    fn this_pc(&mut self, ui: &mut egui::Ui, cfg: &HostConfig, acts: &mut Vec<Act>) {
        let sharing = self.sharing();
        let listening = matches!(sharing, Sharing::Listening(_));
        let port = match &sharing {
            Sharing::Listening(a) => a.port(),
            _ => cfg.network.port,
        };
        let lan = self.lan_ip.lock().unwrap().map(|ip| format!("{ip}:{port}"));
        let error = self.service_error.clone().or(match &sharing {
            Sharing::Failed(e) => Some(e.clone()),
            _ => None,
        });
        let settings_waiting = self.applied.as_ref().is_some_and(|a| *a != SharingKey::of(cfg));
        let service = self.service.clone();
        let watchers: Vec<_> = service
            .iter()
            .flat_map(|s| s.state.clients.lock().unwrap().iter().map(|c| (c.id, c.name.clone(), c.addr, c.monitor, c.since, c.allowed(), c.controller())).collect::<Vec<_>>())
            .collect();
        let watching = match watchers.len() {
            0 => String::new(),
            n => format!(", {n} watching"),
        };
        let state = match (&self.busy, &error) {
            (Some(Pending { label, .. }), _) => (label.trim_end_matches('.'), WARN),
            (None, Some(_)) => ("Sharing failed", BAD),
            (None, None) if listening => ("Shared", GOOD),
            _ => ("Starting", MUTED),
        };
        let mut retry = false;
        card(ui, "This PC", |ui| {
            let name = crate::host::hostname();
            let detail = format!("{}{watching}", lan.as_deref().unwrap_or("No network"));
            let (row, ()) = list_item(ui, "this-pc", ListItem { title: &name, detail: &detail, detail_color: MUTED, child: false }, |ui| {
                pill(ui, state.0, state.1);
            });
            menu::context(&row, |m| self.this_pc_menu(m, lan.as_deref(), listening, port, acts));

            if let Some(e) = &error {
                ui.add(egui::Label::new(RichText::new(e).color(BAD)).wrap());
                retry = self.busy.is_none() && t::small_button(ui, "Try again").clicked();
            }
            let Some(s) = &service else { return };
            if settings_waiting {
                ui.label(RichText::new("The new port applies as soon as nobody is watching.").color(WARN));
            }
            if listening && !s.state.host_monitor_ok {
                ui.colored_label(BAD, "Your mouse can't take priority (the input monitor failed to start).");
            }
            let streams = s.state.streams.lock().unwrap().clone();
            for (id, name, addr, monitor, since, allowed, controller) in &watchers {
                let limits = allowed.limits(controller.is_some());
                let plays = if *controller == Some(ControllerState::Ready) { ", controller" } else { "" };
                let detail = format!("Screen {}, {}{plays}{limits}", monitor + 1, how_long(since.elapsed()));
                let (row, ()) = list_item(ui, ("watcher", id), ListItem { title: name, detail: &detail, detail_color: MUTED, child: true }, |ui| {
                    pill(ui, "Watching", GOOD);
                });
                menu::context(&row, |m| {
                    let mut now = *allowed;
                    let changed = m.check("Keyboard", &mut now.keyboard) | m.check("Mouse", &mut now.mouse) | m.check("Controller", &mut now.controller);
                    if changed {
                        s.state.allow(*id, Allowed { ..now });
                    }
                    m.separator();
                    if m.item(Item::new("Disconnect").bad()) {
                        s.state.disconnect(*id);
                    }
                });
                let screen = streams.iter().find(|st| st.monitor == *monitor).map(|st| {
                    format!("\n{} {}x{} - {} - {} - {} watching this screen", st.name, st.width, st.height, st.encoder, st.capture, st.viewers)
                });
                row.on_hover_text(format!("From {}{}", addr.ip(), screen.unwrap_or_default()));
            }
            if watchers.iter().any(|w| w.6 == Some(ControllerState::NoDriver)) {
                ui.label(RichText::new("A viewer's controller needs a driver on this PC. Settings > Sharing has it.").color(WARN));
            } else if watchers.iter().any(|w| w.6 == Some(ControllerState::Failed)) {
                ui.label(RichText::new("A viewer's controller couldn't be connected to this PC. The log says why.").color(WARN));
            }
            if !watchers.is_empty() {
                // Always one line here: it changes as soon as you touch your
                // mouse, and must not move what's below while you click.
                let (text, color) = if *s.state.lock.borrow() {
                    ("You're using your mouse, so viewers' mouse input is paused.", WARN)
                } else {
                    ("Viewers can use the mouse and keyboard. Touch yours to take over.", MUTED)
                };
                ui.label(RichText::new(text).color(color));
            }
        });
        if retry {
            self.start_sharing(&ui.ctx().clone());
        }
    }

    fn this_pc_menu(&self, m: &mut Menu, lan: Option<&str>, listening: bool, port: u16, acts: &mut Vec<Act>) {
        let ctx = m.ctx();
        let fingerprint = self.service.as_ref().map(|s| s.state.fingerprint.clone()).unwrap_or_default();
        let upnp = self.service.as_ref().map(|s| s.upnp_status.lock().unwrap().clone()).unwrap_or(UpnpStatus::Off);
        let public = match &upnp {
            UpnpStatus::Forwarded { public, .. } if listening => Some(*public),
            _ => None,
        };
        if m.item(Item::new("Copy address").enabled(lan.is_some())) {
            ctx.copy_text(lan.unwrap_or_default().to_string());
        }
        if let Some(p) = public {
            if m.item("Copy internet address") {
                ctx.copy_text(p.to_string());
            }
        }
        if m.item(Item::new("Copy invite").enabled(listening)) {
            // The LAN address only works on the same network; say so, and give the internet address when known.
            let lan = lan.map(str::to_string).unwrap_or_else(|| format!("<this-pc-address>:{port}"));
            let internet = match public {
                Some(p) => format!("internet:      {p}"),
                None => format!(
                    "internet:      <your public IP>:{port}  (forward UDP {port} on your router to {}; your public IP is on the router's status page)",
                    lan.rsplit_once(':').map_or(lan.as_str(), |a| a.0)
                ),
            };
            ctx.copy_text(format!("Odin's Mirror\nsame network:  {lan}\n{internet}\nfingerprint:   {fingerprint}"));
        }
        m.submenu("Sharing details", |m| {
            m.note("Same network", MUTED);
            m.note(lan.unwrap_or("Not connected to one"), TEXT);
            if listening {
                m.note("Internet", MUTED);
                match &upnp {
                    UpnpStatus::Forwarded { public, carrier_nat } => {
                        m.note(&public.to_string(), TEXT);
                        if *carrier_nat {
                            m.note(
                                "Your router's own address is private (often carrier-grade NAT from your ISP), so viewers on the internet probably still can't reach this PC. Friends can still connect.",
                                WARN,
                            );
                        }
                    }
                    UpnpStatus::Searching => m.note("Asking the router...", TEXT),
                    UpnpStatus::Unavailable(why) => m.note(&format!("Not forwarded by your router: {why}"), TEXT),
                    UpnpStatus::Off => m.note("Router forwarding is off (Settings > Access)", TEXT),
                }
            }
            if fingerprint.len() > 22 {
                m.note("Fingerprint, which proves to viewers that they reached this PC", MUTED);
                m.note(&format!("{}...{}", &fingerprint[..11], &fingerprint[fingerprint.len() - 11..]), TEXT);
                m.separator();
                if m.item("Copy fingerprint") {
                    ctx.copy_text(fingerprint.clone());
                }
            }
        });
        m.separator();
        m.submenu("Trusted devices", |m| {
            let Some(s) = &self.service else { return };
            if let Some(p) = s.state.trust.problem() {
                m.note(&p, BAD);
            }
            let list = s.state.trust.list();
            if list.is_empty() {
                m.note("None. When a device asks to connect or pair, choose Always trust.", MUTED);
            }
            for d in list {
                m.submenu(Item::new(&d.name), |m| {
                    if m.ask(&format!("Stop trusting {}?", d.name), &super::trusted_since(&d), "Revoke", Some(BAD), |_| {}) {
                        acts.push(revoke(&d));
                    }
                });
            }
        });
        if m.item("Sharing settings") {
            acts.push(Act::Settings(SettingsPage::Sharing));
        }
    }

    // ------------------------------------------------------------ computers

    fn session_of(&self, whom: &Whom) -> Option<&ViewerSession> {
        self.sessions.iter().rev().find(|s| match (whom, &s.target) {
            (Whom::Session(id), _) => s.id == *id,
            (Whom::Direct(a), Target::Direct { address, .. }) => a.eq_ignore_ascii_case(address),
            (Whom::Friend(f, m), Target::Friend { friend, machine, machine_name, .. }) => f == friend && same_machine(m, *machine, machine_name),
            _ => false,
        })
    }

    /// How to reach a saved computer through an account, ours or a friend's.
    fn through(&self, r: &RecentHost, st: &AccountState) -> Option<Whom> {
        let own = self.client.account.as_ref().zip(r.fingerprint.as_deref()).and_then(|(me, f)| Some(Whom::Friend(me.username.clone(), st.mine_with(f)?)));
        own.or_else(|| shared_by(r, &st.friends))
    }

    /// The ways to a computer, to tell it things: `whom`, and the account it's
    /// shared through.
    fn remote(&self, whom: &Whom, through: Option<&Whom>) -> Remote {
        let mut to = Remote::default();
        if let Whom::Direct(address) = whom {
            to.address = Some(address.clone());
            to.fingerprint = self.client.find(address).and_then(|r| r.fingerprint.clone());
        }
        if let (Some(Whom::Friend(friend, m)), Some(me)) = (through.or(Some(whom)), &self.client.account) {
            to.through = Some(me.to(friend, m));
            if to.fingerprint.is_none() && self.is_me(friend) {
                to.fingerprint = self.account.state().mine.iter().filter_map(|d| d.shared.as_ref()).find(|s| s.machine == m.id).map(|s| s.fingerprint.clone());
            }
        }
        to
    }

    fn is_me(&self, user: &str) -> bool {
        self.client.account.as_ref().is_some_and(|a| a.username == user)
    }

    /// Those saved by address, and what else is signed in to this account.
    fn my_computers(&mut self, ui: &mut egui::Ui, st: &AccountState, acts: &mut Vec<Act>) {
        let me = self.client.account.as_ref().map(|a| a.username.clone());
        let list = me.as_ref().map(|me| st.everyone(me)).unwrap_or_default();
        // A friend's own group has it, unless it's ours as well.
        let mine: Vec<RecentHost> = self.client.recent.iter().filter(|r| !matches!(self.through(r, st), Some(Whom::Friend(f, _)) if !self.is_me(&f))).cloned().collect();
        let devices: Vec<MyDevice> = st
            .mine
            .iter()
            .filter(|_| me.is_some())
            .filter(|d| match &d.shared {
                Some(s) => !mine.iter().any(|r| r.fingerprint.as_ref() == Some(&s.fingerprint)),
                None => !mine.iter().any(|r| r.host_name == d.name),
            })
            .cloned()
            .collect();
        // Viewers of something that has no row: a new address, or a friend's
        // computer that has since gone.
        let others: Vec<(u64, String)> = self
            .sessions
            .iter()
            .filter(|s| match &s.target {
                Target::Direct { address, .. } => self.client.find(address).is_none(),
                Target::Friend { friend, machine, machine_name, .. } => {
                    !list.friends.iter().any(|f| f.online && f.username == *friend && f.machines.iter().any(|m| same_machine(m, *machine, machine_name)))
                }
            })
            .map(|s| (s.id, s.address.clone()))
            .collect();
        card(ui, "My computers", |ui| {
            if mine.is_empty() && others.is_empty() && devices.is_empty() {
                let text = if me.is_some() {
                    "Add a computer by its address, above, or sign in to your account on it. Either way it shows up here."
                } else {
                    "Add a computer by its address, above. It stays here once you've connected."
                };
                ui.label(RichText::new(text).color(MUTED));
            }
            if me.is_some() && st.old_server {
                ui.label(RichText::new("Your identity server needs updating to show your other devices here.").color(MUTED));
            }
            for (id, address) in others {
                self.computer(ui, Whom::Session(id), &address, "", None, acts);
            }
            for r in &mine {
                self.computer(ui, Whom::Direct(r.address.clone()), r.title(), &r.address, Some(r), acts);
            }
            for (n, d) in devices.iter().enumerate() {
                match (&d.shared, &me) {
                    (Some(s), Some(me)) => {
                        let machine = Machine { id: s.machine, name: d.name.clone(), accepts_friends: true };
                        self.computer(ui, Whom::Friend(me.clone(), machine), &d.name, "Signed in to your account", None, acts);
                    }
                    _ => {
                        let item = ListItem { title: &d.name, detail: "Start sharing on it to connect", detail_color: MUTED, child: false };
                        let _ = list_item(ui, ("resting", n), item, |ui| pill(ui, "Not shared", MUTED));
                    }
                }
            }
        });
        ui.add_space(8.0);
    }

    /// A row for one computer. `saved`: what's known about it, if it was
    /// reached by address.
    fn computer(&mut self, ui: &mut egui::Ui, whom: Whom, title: &str, detail: &str, saved: Option<&RecentHost>, acts: &mut Vec<Act>) {
        // It may be open through its owner's account instead.
        let st = self.account.state();
        let through = saved.and_then(|r| self.through(r, &st));
        let to = self.remote(&whom, through.as_ref());
        let live = self.controls.live(&to, false);
        let sess = self.session_of(&whom).into_iter().chain(through.as_ref().and_then(|t| self.session_of(t))).max_by_key(|s| s.status().is_open());
        let sess = sess.map(|s| (s.id, s.status()));
        // Shared through an account right now: it's on, whether or not its address
        // (if that's known) works from here.
        let shared = matches!(whom, Whom::Friend(..)) || through.is_some();
        // (Or its address is something else's by now.)
        let unreachable = live.as_ref().is_some_and(|l| l.through || matches!(&l.state, Some(Err(e)) if matches!(e, Error::Unreachable) || shared && matches!(e, Error::WrongHost)));
        let mut state = state_of(sess.as_ref().map(|s| &s.1), live.as_ref());
        let asked = live.as_ref().is_some_and(|l| l.state.is_some());
        let answered = live.as_ref().is_some_and(|l| l.through && matches!(l.state, Some(Err(Error::Other(_)))));
        if shared && !state.changed && !answered && (state.pill.is_none() || (unreachable || !asked) && !sess.as_ref().is_some_and(|s| s.1.is_open())) {
            state.pill = Some(("On".into(), GOOD));
        } else if unreachable && sess.as_ref().is_none_or(|s| !s.1.is_open()) && self.client.account.is_some() && saved.is_some_and(|r| st.resting(&r.host_name)) {
            state.pill = Some(("Not shared".into(), MUTED));
        }
        // The way in that works.
        let whom = match &through {
            Some(t) if unreachable => t.clone(),
            _ => whom,
        };
        let (text, color) = state.detail.clone().unwrap_or((detail.to_string(), MUTED));
        let (row, trust_new) = list_item(ui, ("computer", title, detail), ListItem { title, detail: &text, detail_color: color, child: false }, |ui| {
            if let Some((text, color)) = &state.pill {
                pill(ui, text, *color);
            }
            // Security decisions stay in sight.
            state.changed && t::small_button(ui, "Trust new identity").on_hover_text("Only if you know this computer was reinstalled or its keys were reset.").clicked()
        });
        let row = if state.hover.is_empty() { row } else { row.on_hover_text(&state.hover) };
        let open = sess.as_ref().filter(|s| s.1.is_open()).map(|s| s.0);
        if let Some((id, _)) = sess.as_ref().filter(|_| trust_new) {
            let q = Question::new(
                format!("Trust the new identity of {title}?"),
                "Its identity isn't the one it had before. That's expected if it was reinstalled or its keys were reset. If not, something may be posing as it.",
            );
            acts.push(Act::Ask(q, Sure::TrustNew(*id)));
        }
        let enter = row.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if ((row.double_clicked() || row.triple_clicked()) || enter) && !state.changed {
            acts.push(Act::Open(open.map_or(whom.clone(), Whom::Session)));
        }

        menu::context(&row, |m| {
            match (&sess, open) {
                (Some((_, SessionStatus::Connected { .. })), Some(id)) => {
                    if cfg!(windows) && m.item(Item::new("Show").good()) {
                        acts.push(Act::Open(Whom::Session(id)));
                    }
                    if m.item("Disconnect") {
                        acts.push(Act::Close(id));
                    }
                }
                (_, Some(id)) => {
                    if m.item("Cancel connecting") {
                        acts.push(Act::Close(id));
                    }
                }
                _ => {
                    if m.item(Item::new("View and control").good().enabled(!state.changed)) {
                        acts.push(Act::Open(whom.clone()));
                    }
                    if let Some(Whom::Friend(friend, machine)) = &through {
                        if self.client.account.is_some() && m.item(&*format!("Connect through {}", if self.is_me(friend) { "your account" } else { friend })) {
                            acts.push(Act::Open(Whom::Friend(friend.clone(), machine.clone())));
                        }
                    }
                    if let Some((id, _)) = &sess {
                        if state.detail.is_some() && m.item("Clear message") {
                            acts.push(Act::Dismiss(*id));
                        }
                    }
                }
            }
            if matches!(whom, Whom::Session(_)) {
                return;
            }
            m.separator();
            let live = self.controls.live(&to, true);
            if let Some(ask) = self.controls.menus(m, title, &to, saved, live.as_ref()) {
                acts.push(Act::Ask(t::computer::question(title, &ask), Sure::Control(to.clone(), ask)));
            }
            m.separator();
            let trusted = live.as_ref().is_some_and(|l| matches!(l.state, Some(Ok(_))));
            if m.item(Item::new(if trusted { "Trusts this PC" } else { "Ask to be trusted" }).enabled(!trusted).current(trusted)) {
                acts.push(Act::Pair(to.clone(), title.to_string()));
            }
            let Some(r) = saved else { return };
            let mut label = r.label.clone();
            if menu::text_box(m, "Name", &mut label, if r.host_name.is_empty() { &r.address } else { &r.host_name }) {
                acts.push(Act::Rename(r.address.clone(), label));
            }
            if m.item("Copy address") {
                m.ctx().copy_text(r.address.clone());
            }
            m.separator();
            m.submenu(Item::new("Forget").bad().enabled(open.is_none()), |m| {
                let detail = "It leaves this list, with its name, the identity it's known by and how you left its viewer.";
                if m.ask(&format!("Forget {title}?"), detail, "Forget", Some(BAD), |_| {}) {
                    acts.push(Act::Ask(Question::new(format!("Forget {title}?"), detail), Sure::Forget(r.address.clone())));
                }
            });
        });
        if self.controls.is_asking(&to) {
            self.controls.show(ui, &self.client);
        }
    }

    // ------------------------------------------------------------ friends

    fn friends(&mut self, ui: &mut egui::Ui, list: &FriendList, signed_in: Option<&str>, acts: &mut Vec<Act>) {
        let Some(none) = signed_in else {
            card(ui, "Friends", |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Sign in to see your friends' computers here.").color(MUTED));
                    if t::small_button(ui, "Sign in").clicked() {
                        acts.push(Act::Settings(SettingsPage::Account));
                    }
                });
            });
            ui.add_space(8.0);
            return;
        };
        let mut online: Vec<_> = list.friends.iter().filter(|f| f.online).collect();
        online.sort_by_key(|f| (f.machines.is_empty(), f.username.clone()));
        for f in online {
            let ((), head) = card_head(ui, &f.username, |ui| {
                if f.machines.is_empty() {
                    ui.label(RichText::new("Online, not sharing a computer.").color(MUTED));
                }
                for m in &f.machines {
                    let saved = self.client.recent.iter().find(|r| shared_by(r, &list).is_some_and(|w| matches!(w, Whom::Friend(u, n) if u == f.username && n.id == m.id))).cloned();
                    match &saved {
                        // One and the same computer: one row, with all of it.
                        Some(r) => {
                            self.computer(ui, Whom::Direct(r.address.clone()), r.title(), &r.address, Some(r), acts);
                        }
                        None => self.computer(ui, Whom::Friend(f.username.clone(), m.clone()), &m.name, "", None, acts),
                    }
                }
            });
            menu::context(&head, |m| friend_menu(m, &f.username, acts));
            ui.add_space(8.0);
        }
        let mut offline: Vec<_> = list.friends.iter().filter(|f| !f.online).map(|f| f.username.as_str()).collect();
        offline.sort();
        if !offline.is_empty() {
            let title = if offline.len() == 1 { "1 friend offline".to_string() } else { format!("{} friends offline", offline.len()) };
            let shown = self.show_offline;
            let (row, ()) = list_item(ui, "offline", ListItem { title: &title, detail: if shown { "Click to hide" } else { "Click to show" }, detail_color: MUTED, child: false }, |_| {});
            self.show_offline ^= row.clicked();
            if shown {
                for name in offline {
                    let (row, ()) = list_item(ui, ("offline", name), ListItem { title: name, detail: "", detail_color: MUTED, child: true }, |ui| pill(ui, "Offline", MUTED));
                    menu::context(&row, |m| friend_menu(m, name, acts));
                }
            }
            ui.add_space(8.0);
        }
        if list.friends.is_empty() {
            card(ui, "Friends", |ui| {
                ui.label(RichText::new(none).color(MUTED));
            });
            ui.add_space(8.0);
        }
    }

    // ------------------------------------------------------------ doing it

    fn act(&mut self, a: Act) {
        match a {
            Act::Open(whom) => {
                if let Some(s) = self.session_of(&whom).filter(|s| s.status().is_open()) {
                    s.show();
                    return;
                }
                let target = match whom {
                    Whom::Session(_) => match self.session_of(&whom) {
                        Some(s) => s.target.clone(),
                        None => return,
                    },
                    Whom::Direct(address) => return self.launch(&address),
                    Whom::Friend(friend, m) => return self.launch_friend(&friend, m.id, &m.name),
                };
                match target {
                    Target::Direct { address, .. } => self.launch(&address),
                    // Fresh sign-in token, in case it changed since.
                    Target::Friend { friend, machine, machine_name, .. } => self.launch_friend(&friend, machine, &machine_name),
                }
            }
            Act::Close(id) => {
                if let Some(s) = self.sessions.iter().find(|s| s.id == id) {
                    s.close();
                }
            }
            Act::Dismiss(id) => self.sessions.retain(|s| s.id != id || s.status().is_open()),
            Act::Pair(to, title) => self.controls.pair(to, &title, &self.client),
            Act::Rename(address, label) => {
                if let Some(r) = self.client.recent.iter_mut().find(|r| r.address == address) {
                    r.label = label;
                    self.save_client();
                }
            }
            Act::Ask(q, sure) => self.asking = Some((q, sure)),
            Act::AddFriend(name) => self.account.send(AccountCmd::AddFriend(name)),
            Act::DropRequest(name) => self.account.send(AccountCmd::RemoveFriend(name)),
            Act::Settings(page) => (self.tab, self.settings_page) = (Tab::Settings, page),
        }
    }

    /// The question over the window, if there is one. Only a yes acts.
    pub(super) fn ask_if_sure(&mut self, ctx: &egui::Context) {
        let Some((q, _)) = &mut self.asking else { return };
        let Some(yes) = q.show(ctx) else { return };
        let Some((_, sure)) = self.asking.take().filter(|_| yes) else { return };
        match sure {
            Sure::Control(to, ask) => self.controls.send(&to, ask),
            Sure::Forget(address) => {
                if self.controls.asking().is_some_and(|a| a.address.as_ref() == Some(&address)) {
                    self.controls.stop_pairing();
                }
                if let Some(fp) = self.client.find(&address).and_then(|r| r.fingerprint.as_deref()) {
                    om_remote::remember::forget(&crate::config_dir(), fp);
                }
                self.client.forget(&address);
                self.sessions.retain(|s| s.address != address || s.status().is_open());
                self.save_client();
            }
            Sure::RemoveFriend(name) => self.account.send(AccountCmd::RemoveFriend(name)),
            Sure::Revoke(fingerprint) => {
                if let Some(s) = &self.service {
                    s.state.trust.revoke(&fingerprint);
                }
            }
            Sure::TrustNew(id) => {
                if let Some(address) = self.sessions.iter().find(|s| s.id == id).map(|s| s.address.clone()) {
                    self.client.forget_fingerprint(&address);
                    self.save_client();
                    self.act(Act::Open(Whom::Session(id)));
                }
            }
        }
    }

    pub(super) fn ask_revoke(&mut self, d: &crate::host::trust::TrustedDevice) {
        self.act(revoke(d));
    }

    /// Friends' computers that turn out to be ones saved by address.
    pub(super) fn learn_same_computers(&mut self) -> bool {
        let mut changed = false;
        for s in &self.sessions {
            if let (Target::Friend { friend, machine_name, .. }, SessionStatus::Connected { fingerprint, .. }) = (&s.target, s.status()) {
                changed |= self.client.same_computer(&fingerprint, Via { friend: friend.clone(), name: machine_name.clone() });
            }
        }
        changed
    }
}

fn revoke(d: &crate::host::trust::TrustedDevice) -> Act {
    let q = Question::new(
        format!("Stop trusting {}?", d.name),
        "It has to ask again to connect or to control this PC. This works at once, even while it's connected.",
    );
    Act::Ask(q, Sure::Revoke(d.fingerprint.clone()))
}

/// Whether `m` is the machine with this number or, as that changes when it
/// reconnects, this name.
fn same_machine(m: &Machine, id: u64, name: &str) -> bool {
    m.id == id || m.name == name
}

/// Can't be a username (letters, digits, dots, dashes, underscores).
fn only_an_address(s: &str) -> bool {
    s.contains(':') || s.parse::<std::net::IpAddr>().is_ok()
}

/// Whether a saved computer is in a friend's group instead of this one's.
fn shared_by(r: &RecentHost, list: &FriendList) -> Option<Whom> {
    let via = r.via.as_ref()?;
    Some(Whom::Friend(via.friend.clone(), via.find(list)?))
}

/// Requests both ways. Accept and Decline stay in sight.
fn requests(ui: &mut egui::Ui, list: &FriendList, acts: &mut Vec<Act>) {
    if list.incoming.is_empty() && list.outgoing.is_empty() {
        return;
    }
    card(ui, "Friend requests", |ui| {
        for u in &list.incoming {
            list_item(ui, ("incoming", u), ListItem { title: u, detail: "Wants to be friends", detail_color: MUTED, child: false }, |ui| {
                if t::small_button(ui, "Accept").clicked() {
                    acts.push(Act::AddFriend(u.clone()));
                }
                if t::small_button(ui, "Decline").clicked() {
                    acts.push(Act::DropRequest(u.clone()));
                }
            });
        }
        for u in &list.outgoing {
            let (row, ()) = list_item(ui, ("outgoing", u), ListItem { title: u, detail: "Hasn't accepted yet", detail_color: MUTED, child: false }, |_| {});
            menu::context(&row, |m| {
                if m.item("Cancel request") {
                    acts.push(Act::DropRequest(u.clone()));
                }
            });
        }
    });
    ui.add_space(8.0);
}

fn friend_menu(m: &mut Menu, name: &str, acts: &mut Vec<Act>) {
    if m.item("Copy username") {
        m.ctx().copy_text(name.to_string());
    }
    m.submenu(Item::new("Remove friend").bad(), |m| {
        let (q, detail) = (format!("Remove {name}?"), "Neither of you sees the other's computers any more.");
        if m.ask(&q, detail, "Remove", Some(BAD), |_| {}) {
            acts.push(Act::Ask(Question::new(q, detail), Sure::RemoveFriend(name.to_string())));
        }
    });
}

fn state_of(sess: Option<&SessionStatus>, live: Option<&Live>) -> State {
    let mut s = State { pill: None, detail: None, hover: String::new(), changed: false };
    match sess {
        Some(SessionStatus::Connecting) => s.pill = Some(("Connecting".into(), WARN)),
        Some(SessionStatus::Waiting(code)) => {
            s.pill = Some(("Waiting".into(), WARN));
            s.detail = Some((format!("They're asked to let you in, code {code}"), WARN));
        }
        Some(SessionStatus::Connected { .. }) => s.pill = Some(("Connected".into(), GOOD)),
        Some(SessionStatus::Closed(reason)) if launcher::is_fingerprint_mismatch(reason) => {
            s.pill = Some(("Identity changed".into(), BAD));
            s.hover = reason.clone();
            s.changed = true;
        }
        Some(SessionStatus::Closed(reason)) => {
            let short = reason.trim_start_matches("host closed: ").trim_start_matches("host refused: ");
            // Closing it yourself is no news.
            if !matches!(short, "disconnected" | "viewer exited" | "") {
                let mut c = short.chars();
                let short: String = c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default();
                s.detail = Some((short, MUTED));
                s.hover = reason.clone();
            }
        }
        None => {}
    }
    let Some(l) = live else { return s };
    if s.pill.is_none() {
        s.pill = Some(match &l.state {
            // It's on; that it doesn't trust this PC is for its menu to say.
            Some(Ok(_) | Err(Error::NotTrusted)) => ("On".into(), GOOD),
            Some(Err(Error::WrongHost)) => (l.label().into(), BAD),
            Some(Err(Error::Other(_))) => (l.label().into(), WARN),
            None | Some(Err(Error::Unreachable)) => (l.label().into(), MUTED),
        });
    }
    if l.busy {
        s.detail = Some(("Sending...".into(), MUTED));
    } else if let Some(news) = l.news() {
        s.detail = Some(match news {
            Ok(done) => (done.clone(), GOOD),
            Err(e) => (e.clone(), BAD),
        });
        if let Err(e) = news {
            s.hover = e.clone();
        }
    }
    if s.hover.is_empty() {
        s.hover = match &l.state {
            Some(Ok(status)) => describe(status),
            Some(Err(Error::NotTrusted)) | None => String::new(),
            Some(Err(e)) => e.to_string(),
        };
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use om_proto::identity::Friend;

    #[test]
    fn addresses_and_usernames() {
        assert!(only_an_address("192.168.1.20") && only_an_address("pc:47800") && only_an_address("fe80::1"));
        // Could be either: the menu asks.
        assert!(!only_an_address("alex") && !only_an_address("my-pc.local"));
    }

    #[test]
    fn a_shared_computer_has_one_row() {
        let r = RecentHost { address: "a:1".into(), via: Some(Via { friend: "alex".into(), name: "ALEX-PC".into() }), ..Default::default() };
        let machine = Machine { id: 7, name: "ALEX-PC".into(), accepts_friends: true };
        let mut list = FriendList { friends: vec![Friend { username: "alex".into(), online: true, machines: vec![machine] }], ..Default::default() };
        assert!(shared_by(&r, &list).is_some());
        // It reconnects under another number.
        list.friends[0].machines[0].id = 12;
        assert!(matches!(shared_by(&r, &list), Some(Whom::Friend(_, m)) if m.id == 12));
        let twin = Machine { id: 13, ..list.friends[0].machines[0].clone() };
        list.friends[0].machines.push(twin);
        assert!(shared_by(&r, &list).is_none(), "two of that name");
        list.friends[0].machines.pop();
        // Back among one's own when the friend's group is gone.
        list.friends[0].online = false;
        assert!(shared_by(&r, &list).is_none());
    }

    #[test]
    fn states() {
        let s = state_of(Some(&SessionStatus::Closed("viewer exited".into())), None);
        assert!(s.pill.is_none() && s.detail.is_none());
        let s = state_of(Some(&SessionStatus::Closed("host refused: the host declined".into())), None);
        assert_eq!(s.detail.unwrap().0, "The host declined");
        assert!(state_of(Some(&SessionStatus::Closed("x does not match pinned fingerprint y".into())), None).changed);
        assert_eq!(state_of(Some(&SessionStatus::Connecting), Some(&Live::default())).pill.unwrap().0, "Connecting");
    }
}
