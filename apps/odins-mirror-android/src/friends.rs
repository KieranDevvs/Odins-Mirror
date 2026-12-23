//! The account: signing in, friends with what they share, and requests. The
//! same things, in the same words, as in the desktop app.

use egui::Ui;
use om_friends::account::{Cmd, Phase};
use om_remote::fleet::describe;
use om_proto::identity::{FriendList, Machine};
use om_ui::computer::{power_and_displays, About, Picked};
use om_ui::menu::{self, Item, Menu};
use om_ui::modal::Question;
use om_ui::{self as t, card, card_head, list_item, pill, ListItem, BAD, GOOD, MUTED, WARN};

use crate::clip;
use crate::model::{At, Computer, Place};
use crate::ui::{note, wide, Act, App, Page, Sure};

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
                        None => self.shared_device(ui, &f.username, m, "", acts),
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

    /// A device shared through an account (`friend`'s, or our own) that isn't
    /// on this phone's list.
    pub(crate) fn shared_device(&mut self, ui: &mut Ui, friend: &str, machine: &Machine, detail: &str, acts: &mut Vec<Act>) {
        let to = self.model.shared_target(friend, machine);
        let l = self.model.fleet.get(&to.key());
        let (detail, detail_color) = match l.news() {
            _ if l.busy => ("Sending...", MUTED),
            Some(Ok(done)) => (done.as_str(), GOOD),
            Some(Err(e)) => (e.as_str(), BAD),
            None => (detail, MUTED),
        };
        let item = ListItem { title: &machine.name, detail, detail_color, child: false };
        let (row, ()) = list_item(ui, ("friend", friend, machine.id), item, |ui| pill(ui, "On", GOOD));
        let place = through(friend, machine, &machine.name);
        if row.clicked() {
            acts.push(Act::Open(place.clone()));
        }
        menu::context(&row, |m| {
            if m.item(Item::new("View and control").good()) {
                acts.push(Act::Open(place.clone()));
            }
            self.model.fleet.look(&to);
            let l = self.model.fleet.get(&to.key());
            if let Some(Ok(s)) = &l.state {
                m.note(&describe(s), MUTED);
            }
            m.separator();
            let about = About { name: &machine.name, known: true, can_wake: false, this: "this phone", phone: false, can_ask: true };
            if let Some(Picked::Do(ask)) = power_and_displays(m, &about, Some(&l), &mut self.force) {
                acts.push(Act::Ask(t::computer::question(&machine.name, &ask), Sure::Do(to.clone(), ask)));
            }
            m.separator();
            let trusted = matches!(l.state, Some(Ok(_)));
            if m.item(Item::new(if trusted { "Trusts this phone" } else { "Ask it to trust this phone" }).enabled(!trusted).current(trusted)) {
                acts.push(Act::Pair(to.clone()));
            }
        });
    }

    /// Who you're signed in as, or signing in.
    pub(crate) fn account(&mut self, ui: &mut Ui) {
        let st = self.model.account.state();
        let account = self.model.get().signed_in.clone().filter(|_| st.phase != Phase::SigningIn);
        let Some(acc) = account else {
            if let Some(c) = self.account_form.signed_out(ui, &st) {
                self.model.account.send(c);
            }
            return;
        };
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
            note(ui, "Your other devices, your friends and what they share are on the Computers tab. Add someone there by their username. While you share this phone, all of them can ask to connect to it.", MUTED);
            ui.add_space(4.0);
            if wide(ui, "Sign out", None) {
                self.model.account.send(Cmd::SignOut);
            }
        });
        if self.account_form.server.is_empty() {
            self.account_form.server = acc.server.clone(); // for signing in again
        }
        let saver = clip::can_save().then_some(&clip::DOWNLOADS);
        if let Some(c) = self.account_form.signed_in(ui, &st, &acc.server, &acc.username, saver) {
            self.model.account.send(c);
        }
    }
}
