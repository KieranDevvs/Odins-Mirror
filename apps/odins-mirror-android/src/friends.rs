//! The account: signing in, friends with what they share, and requests. The
//! same things, in the same words, as in the desktop app.

use egui::{RichText, Ui};
use om_friends::account::{Cmd, Phase};
use om_proto::identity::{FriendList, Machine};
use om_ui::menu::{self, Item, Menu};
use om_ui::modal::Question;
use om_ui::{self as t, card, card_head, list_item, pill, ListItem, BAD, GOOD, MUTED, WARN};

use crate::model::{At, Computer, Place};
use crate::ui::{note, wide, Act, App, Page, Sure};

/// What's typed in the sign-in form.
#[derive(Default)]
pub struct SignIn {
    server: String,
    username: String,
    password: String,
}

/// Can't be a username (letters, digits, dots, dashes, underscores).
pub fn only_an_address(s: &str) -> bool {
    s.contains(':') || s.parse::<std::net::IpAddr>().is_ok()
}

/// The friend sharing a saved computer right now, if it's in their group
/// instead of this one's.
pub fn shared_by(c: &Computer, list: &FriendList) -> Option<(String, Machine)> {
    let via = c.via.as_ref()?;
    Some((via.friend.clone(), via.find(list)?))
}

pub fn through(friend: &str, machine: &Machine, title: &str) -> Place {
    Place { title: title.into(), at: At::Friend { friend: friend.into(), machine: machine.clone() } }
}

fn row(ui: &mut Ui, id: impl std::hash::Hash + std::fmt::Debug, title: &str, detail: &str, child: bool, state: Option<&str>, add: impl FnOnce(&mut Menu)) {
    let (row, ()) = list_item(ui, id, ListItem { title, detail, detail_color: MUTED, child }, |ui| {
        if let Some(s) = state {
            pill(ui, s, MUTED);
        }
    });
    if row.clicked() {
        if let Some(p) = row.interact_pointer_pos() {
            menu::open(ui.ctx(), row.id, p);
        }
    }
    menu::context(&row, add);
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

/// Requests both ways. Accept and Decline stay in sight.
pub fn requests(ui: &mut Ui, list: &FriendList, acts: &mut Vec<Act>) {
    if list.incoming.is_empty() && list.outgoing.is_empty() {
        return;
    }
    card(ui, "Friend requests", |ui| {
        for u in &list.incoming {
            list_item(ui, ("incoming", u), ListItem { title: u, detail: "Wants to be friends", detail_color: MUTED, child: false }, |ui| {
                if t::touch_button(ui, "Accept", 74.0, false, Some(GOOD)).clicked() {
                    acts.push(Act::AddFriend(u.clone()));
                }
                if t::touch_button(ui, "Decline", 74.0, false, None).clicked() {
                    acts.push(Act::DropRequest(u.clone()));
                }
            });
        }
        for u in &list.outgoing {
            row(ui, ("outgoing", u), u, "Hasn't accepted yet", false, None, |m| {
                if m.item("Cancel request") {
                    acts.push(Act::DropRequest(u.clone()));
                }
            });
        }
    });
    ui.add_space(4.0);
}

impl App {
    /// Friends as headings over what they share.
    pub(crate) fn friends(&mut self, ui: &mut Ui, list: &FriendList, signed_in: bool, acts: &mut Vec<Act>) {
        if !signed_in {
            card(ui, "Friends", |ui| {
                note(ui, "Sign in to see your friends' computers and phones here.", MUTED);
                if wide(ui, "Sign in", None) {
                    acts.push(Act::Settings(Page::Account));
                }
            });
            ui.add_space(4.0);
            return;
        }
        let computers = self.model.get().computers.clone();
        let mut online: Vec<_> = list.friends.iter().filter(|f| f.online).collect();
        online.sort_by_key(|f| (f.machines.is_empty(), f.username.clone()));
        for f in online {
            let ((), head) = card_head(ui, &f.username, |ui| {
                if f.machines.is_empty() {
                    note(ui, "Online, not sharing anything.", MUTED);
                }
                for m in &f.machines {
                    // One and the same computer: one row, with all of it.
                    match computers.iter().find(|c| shared_by(c, list).is_some_and(|(u, n)| u == f.username && n.id == m.id)) {
                        Some(c) => self.computer(ui, c, Some((&f.username, m)), acts),
                        None => self.friends_device(ui, &f.username, m, acts),
                    }
                }
            });
            menu::context(&head, |m| friend_menu(m, &f.username, acts));
            ui.add_space(4.0);
        }
        let mut offline: Vec<_> = list.friends.iter().filter(|f| !f.online).map(|f| f.username.as_str()).collect();
        offline.sort();
        if !offline.is_empty() {
            let title = if offline.len() == 1 { "1 friend offline".to_string() } else { format!("{} friends offline", offline.len()) };
            let shown = self.show_offline;
            let (r, ()) = list_item(ui, "offline", ListItem { title: &title, detail: if shown { "Tap to hide" } else { "Tap to show" }, detail_color: MUTED, child: false }, |_| {});
            self.show_offline ^= r.clicked();
            if shown {
                for name in offline {
                    row(ui, ("offline", name), name, "", true, Some("Offline"), |m| friend_menu(m, name, acts));
                }
            }
            ui.add_space(4.0);
        }
        if list.friends.is_empty() {
            card(ui, "Friends", |ui| note(ui, "No friends yet. Add someone by their username, above.", MUTED));
            ui.add_space(4.0);
        }
    }

    /// A friend's device that isn't on this phone's own list.
    fn friends_device(&mut self, ui: &mut Ui, friend: &str, machine: &Machine, acts: &mut Vec<Act>) {
        let item = ListItem { title: &machine.name, detail: "", detail_color: MUTED, child: false };
        let (row, ()) = list_item(ui, ("friend", friend, machine.id), item, |ui| pill(ui, "On", GOOD));
        let place = through(friend, machine, &machine.name);
        if row.clicked() {
            acts.push(Act::Open(place.clone()));
        }
        menu::context(&row, |m| {
            if m.item(Item::new("View and control").good()) {
                acts.push(Act::Open(place.clone()));
            }
            m.separator();
            t::computer::not_through_a_friend(m, false);
        });
    }

    /// Who you're signed in as, or signing in.
    pub(crate) fn account(&mut self, ui: &mut Ui) {
        let st = self.model.account.state();
        let account = self.model.get().signed_in.clone().filter(|_| st.phase != Phase::SigningIn);
        let Some(acc) = account else { return self.sign_in_form(ui) };
        self.sign_in.password.clear();
        card(ui, "Account", |ui| {
            let (state, color) = match &st.phase {
                Phase::Online => ("Online", GOOD),
                Phase::Reconnecting(_) => ("Reconnecting", WARN),
                _ => ("Signing in", MUTED),
            };
            let detail = format!("on {}", acc.server);
            list_item(ui, "account", ListItem { title: &acc.username, detail: &detail, detail_color: MUTED, child: false }, |ui| pill(ui, state, color));
            if let Phase::Reconnecting(why) = &st.phase {
                note(ui, why.as_str(), WARN);
            }
            note(ui, "Your friends and what they share are on the Computers tab. Add someone there by their username. While you share this phone, they can ask to connect to it.", MUTED);
            ui.add_space(4.0);
            if wide(ui, "Sign out", None) {
                self.model.account.send(Cmd::SignOut);
            }
        });
    }

    fn sign_in_form(&mut self, ui: &mut Ui) {
        let st = self.model.account.state();
        let busy = st.phase == Phase::SigningIn;
        let mut register = None;
        let f = &mut self.sign_in;
        card(ui, "Sign in", |ui| {
            note(ui, "Optional. Sign in to see your friends and connect to their computers and phones without addresses.", MUTED);
            ui.add_space(4.0);
            let w = ui.available_width() - 16.0;
            note(ui, "Server", MUTED);
            t::text_field(ui, &mut f.server, "e.g. id.example.com", w);
            note(ui, "Username", MUTED);
            t::text_field(ui, &mut f.username, "letters, digits, . - _", w);
            note(ui, "Password", MUTED);
            let p = t::password_field(ui, &mut f.password, "at least 8 characters", w);
            if p.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                register = Some(false);
            }
            ui.add_space(6.0);
            let ready = !busy && ![&f.server, &f.username, &f.password].iter().any(|s| s.trim().is_empty());
            ui.add_enabled_ui(ready, |ui| {
                if wide(ui, "Sign in", Some(GOOD)) {
                    register = Some(false);
                }
                if wide(ui, "Create account", None) {
                    register = Some(true);
                }
            });
            if busy {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(16.0).color(MUTED));
                    ui.label(RichText::new("Contacting the server...").color(MUTED));
                });
            }
            if let Some(n) = &st.notice {
                note(ui, n.as_str(), BAD);
            }
            register = register.filter(|_| ready);
        });
        if let Some(register) = register {
            let (server, username) = (f.server.trim().to_string(), f.username.trim().to_string());
            self.model.account.send(Cmd::SignIn { server, username, password: f.password.clone(), register });
        }
    }
}
