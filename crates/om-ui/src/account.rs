//! The account's forms, the same in both apps: signing in, creating an
//! account, getting back into one, changing the password and the recovery code.

use egui::{RichText, Ui};
use om_clip::transfers::Saver;
use om_friends::account::{AccountState, Cmd, Phase};
use om_proto::identity::{check_password, show_code};

use crate::{self as t, card, BAD, GOOD, MUTED, TEXT, WARN};

#[derive(Default, Clone, Copy, PartialEq)]
enum Page {
    #[default]
    SignIn,
    Register,
    Recover,
    // Signed in:
    Change,
    NewCode,
}

/// What's typed, and which form is open.
#[derive(Default)]
pub struct Form {
    page: Page,
    pub server: String,
    username: String,
    password: String,
    repeat: String,
    /// The recovery code, or the current password.
    proof: String,
    /// Where the code on screen was saved, or why not.
    saved: Option<Result<String, String>>,
    /// Not reminding of the recovery code until the app starts anew.
    later: bool,
    /// The form closed because what it asked for is done.
    closed: bool,
}

struct Field<'a> {
    label: &'a str,
    text: &'a mut String,
    hint: &'a str,
    secret: bool,
}

fn note(ui: &mut Ui, text: &str, color: egui::Color32) {
    ui.add(egui::Label::new(RichText::new(text).color(color)).wrap());
}

/// Labels above their boxes on a phone, beside them elsewhere. True when Enter
/// was pressed in the last one.
fn fields(ui: &mut Ui, id: &str, list: Vec<Field>) -> bool {
    let mut enter = false;
    let mut one = |ui: &mut Ui, f: Field, w: f32| {
        let r = if f.secret { t::password_field(ui, f.text, f.hint, w) } else { t::text_field(ui, f.text, f.hint, w) };
        enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
    };
    if t::touch() {
        for f in list {
            note(ui, f.label, MUTED);
            let w = ui.available_width() - 16.0;
            one(ui, f, w);
        }
    } else {
        t::settings_grid(ui, id, |ui| {
            for f in list {
                t::setting_label(ui, f.label);
                one(ui, f, 260.0);
                ui.end_row();
            }
        });
    }
    ui.add_space(6.0);
    enter
}

/// Under each other on a phone, in a row elsewhere. Which was pressed.
fn buttons(ui: &mut Ui, list: &[(&str, bool, Option<egui::Color32>)]) -> Option<usize> {
    let mut pressed = None;
    let mut one = |ui: &mut Ui, n: usize| {
        let (text, enabled, color) = list[n];
        let r = ui.add_enabled_ui(enabled, |ui| {
            if t::touch() {
                let w = ui.available_width();
                t::touch_button(ui, text, w, false, color)
            } else {
                t::button(ui, text)
            }
        });
        if r.inner.clicked() {
            pressed = Some(n);
        }
    };
    if t::touch() {
        (0..list.len()).for_each(|n| one(ui, n));
    } else {
        ui.horizontal(|ui| (0..list.len()).for_each(|n| one(ui, n)));
    }
    pressed
}

fn working(ui: &mut Ui) {
    ui.horizontal(|ui| {
        ui.add(egui::Spinner::new().size(16.0).color(MUTED));
        ui.label(RichText::new("Contacting the server...").color(MUTED));
    });
}

/// What's wrong with a new password typed twice, if anything (empty: it isn't
/// finished yet).
fn new_password(password: &str, repeat: &str) -> Option<String> {
    if password.is_empty() || repeat.is_empty() {
        return Some(String::new());
    }
    if let Err(e) = check_password(password) {
        return Some(e);
    }
    (password != repeat).then(|| "The passwords don't match.".into())
}

impl Form {
    pub fn new(server: String) -> Self {
        Self { server, ..Default::default() }
    }

    fn open(&mut self, page: Page) {
        self.page = page;
        self.forget();
    }

    fn forget(&mut self) {
        for s in [&mut self.password, &mut self.repeat, &mut self.proof] {
            s.clear();
        }
    }

    /// Before signing in.
    pub fn signed_out(&mut self, ui: &mut Ui, st: &AccountState) -> Option<Cmd> {
        if matches!(self.page, Page::Change | Page::NewCode) {
            self.open(Page::SignIn);
        }
        let page = self.page;
        let title = match page {
            Page::Register => "Create an account",
            Page::Recover => "Forgot password",
            _ => "Sign in",
        };
        let (mut send, mut go) = (false, None);
        card(ui, title, |ui| {
            note(
                ui,
                match page {
                    Page::Register => "You get a recovery code next: the way back in if you ever forget the password.",
                    Page::Recover => "Use the recovery code you kept. If that's gone too, whoever runs the server can give you a reset code. Your other devices will be signed out.",
                    _ => "Optional. Sign in to reach your other devices, and your friends' computers and phones, without addresses.",
                },
                MUTED,
            );
            ui.add_space(4.0);
            let mut list = vec![
                Field { label: "Server", text: &mut self.server, hint: "e.g. id.example.com", secret: false },
                Field { label: "Username", text: &mut self.username, hint: "letters, digits, . - _", secret: false },
            ];
            if page == Page::Recover {
                list.push(Field { label: "Code", text: &mut self.proof, hint: "ABCD-EFGH-JKLM-NPQR-STUV", secret: false });
            }
            list.push(Field { label: if page == Page::Recover { "New password" } else { "Password" }, text: &mut self.password, hint: "at least 8 characters", secret: true });
            if page != Page::SignIn {
                list.push(Field { label: "Repeat password", text: &mut self.repeat, hint: "the same again", secret: true });
            }
            let enter = fields(ui, title, list);

            let busy = st.phase == Phase::SigningIn;
            let wrong = if page == Page::SignIn { self.password.is_empty().then(String::new) } else { new_password(&self.password, &self.repeat) };
            if let Some(w) = wrong.as_ref().filter(|w| !w.is_empty()) {
                note(ui, w, WARN);
            }
            let filled = |s: &String| !s.trim().is_empty();
            let ready = !busy && wrong.is_none() && filled(&self.server) && filled(&self.username) && (page != Page::Recover || filled(&self.proof));
            let pressed = match page {
                Page::Register => buttons(ui, &[("Create account", ready, Some(GOOD)), ("Back", !busy, None)]),
                Page::Recover => buttons(ui, &[("Set new password", ready, Some(GOOD)), ("Back", !busy, None)]),
                _ => buttons(ui, &[("Sign in", ready, Some(GOOD)), ("Create account", !busy, None), ("Forgot password?", !busy, None)]),
            };
            send = ready && (enter || pressed == Some(0));
            go = match (page, pressed) {
                (Page::SignIn, Some(1)) => Some(Page::Register),
                (Page::SignIn, Some(2)) => Some(Page::Recover),
                (_, Some(1)) => Some(Page::SignIn),
                _ => None,
            };
            if busy {
                working(ui);
            }
            if let Some(n) = &st.notice {
                note(ui, n, BAD);
            }
        });
        if let Some(page) = go {
            self.open(page);
        }
        if !send {
            return None;
        }
        let (server, username, password) = (self.server.trim().to_string(), self.username.trim().to_string(), self.password.clone());
        Some(match page {
            Page::Recover => Cmd::Recover { server, username, code: self.proof.clone(), password },
            _ => Cmd::SignIn { server, username, password, register: page == Page::Register },
        })
    }

    /// Once signed in, under the account itself. `saver`: how to save the code
    /// as a file, where that can be done.
    pub fn signed_in(&mut self, ui: &mut Ui, st: &AccountState, server: &str, username: &str, saver: Option<&Saver>) -> Option<Cmd> {
        if matches!(self.page, Page::SignIn | Page::Register | Page::Recover) && !(self.password.is_empty() && self.page == Page::SignIn) {
            self.open(Page::SignIn);
        }
        if let Some(code) = &st.code {
            // It took the password; there's no asking for it again.
            self.open(Page::SignIn);
            return self.code(ui, st, code, server, username, saver);
        }
        self.saved = None;
        // An older server knows none of this.
        let has = st.has_recovery?;
        let online = st.phase == Phase::Online && !st.busy;
        let done = matches!(st.done, Some(Ok(_)));
        if done && !self.closed {
            self.open(Page::SignIn);
        }
        self.closed = done;
        let mut cmd = None;
        ui.add_space(4.0);
        card(ui, "Password and recovery", |ui| {
            match self.page {
                Page::Change => {
                    note(ui, "Your other devices will be signed out.", MUTED);
                    let enter = fields(
                        ui,
                        "change",
                        vec![
                            Field { label: "Current password", text: &mut self.proof, hint: "", secret: true },
                            Field { label: "New password", text: &mut self.password, hint: "at least 8 characters", secret: true },
                            Field { label: "Repeat password", text: &mut self.repeat, hint: "the same again", secret: true },
                        ],
                    );
                    let wrong = new_password(&self.password, &self.repeat);
                    if let Some(w) = wrong.as_ref().filter(|w| !w.is_empty()) {
                        note(ui, w, WARN);
                    }
                    let ready = online && wrong.is_none() && !self.proof.is_empty();
                    let pressed = buttons(ui, &[("Change password", ready, Some(GOOD)), ("Cancel", true, None)]);
                    if ready && (enter || pressed == Some(0)) {
                        cmd = Some(Cmd::ChangePassword { old: self.proof.clone(), new: self.password.clone() });
                    } else if pressed == Some(1) {
                        self.open(Page::SignIn);
                    }
                }
                Page::NewCode => {
                    note(ui, if has { "The code you have now works until you've kept the new one." } else { "The way back in if you forget your password." }, MUTED);
                    let enter = fields(ui, "code", vec![Field { label: "Your password", text: &mut self.proof, hint: "", secret: true }]);
                    let ready = online && !self.proof.is_empty();
                    let pressed = buttons(ui, &[("Make a code", ready, Some(GOOD)), ("Cancel", true, None)]);
                    if ready && (enter || pressed == Some(0)) {
                        cmd = Some(Cmd::NewCode { password: self.proof.clone() });
                    } else if pressed == Some(1) {
                        self.open(Page::SignIn);
                    }
                }
                _ => {
                    if has {
                        note(ui, "You have a recovery code. It gets you back in if you forget your password.", MUTED);
                    } else {
                        note(ui, "You have no recovery code. Without one, only whoever runs the server can help if you forget your password.", WARN);
                    }
                    ui.add_space(4.0);
                    let (code, color) = if has { ("New recovery code", None) } else { ("Make a recovery code", Some(GOOD)) };
                    match buttons(ui, &[(code, online, color), ("Change password", online, None)]) {
                        Some(0) => self.open(Page::NewCode),
                        Some(_) => self.open(Page::Change),
                        None => {}
                    }
                }
            }
            if st.busy {
                working(ui);
            }
            match &st.done {
                Some(Ok(m)) if self.page == Page::SignIn => note(ui, m, GOOD),
                Some(Err(m)) if self.page != Page::SignIn => note(ui, m, BAD),
                _ => {}
            }
        });
        cmd
    }

    /// The new code, until it's kept.
    fn code(&mut self, ui: &mut Ui, st: &AccountState, code: &str, server: &str, username: &str, saver: Option<&Saver>) -> Option<Cmd> {
        let mut cmd = None;
        let shown = show_code(code);
        ui.add_space(4.0);
        card(ui, "Your recovery code", |ui| {
            ui.add_space(4.0);
            ui.vertical_centered(|ui| ui.label(RichText::new(&shown).size(t::LARGE).strong().color(TEXT)));
            ui.add_space(4.0);
            note(ui, "Keep it somewhere safe, such as a password manager or on paper, and don't share it. If you forget your password, it gets you back in, once. It isn't shown again.", TEXT);
            match &self.saved {
                Some(Ok(at)) => note(ui, &format!("Saved as {at}. Anyone who can open that file can use it."), GOOD),
                Some(Err(e)) => note(ui, e, BAD),
                None => {}
            }
            if let Some(Err(e)) = &st.done {
                note(ui, e, BAD);
            }
            ui.add_space(4.0);
            let mut list = vec![("I've kept it", st.phase == Phase::Online && !st.busy, Some(GOOD)), ("Copy", true, None)];
            if saver.is_some() {
                list.push(("Save to Downloads", true, None));
            }
            list.push(("Not now", !st.busy, None));
            match buttons(ui, &list) {
                Some(0) => cmd = Some(Cmd::KeptCode),
                Some(1) => ui.ctx().copy_text(shown.clone()),
                Some(n) if n + 1 == list.len() => cmd = Some(Cmd::DropCode),
                Some(_) => self.saved = saver.map(|s| save(s, &shown, server, username).map_err(|e| format!("It wasn't saved: {e:#}"))),
                None => {}
            }
            if st.busy {
                working(ui);
            }
        });
        cmd
    }

    /// On the list of computers, while there's no recovery code. True: on to
    /// the account's settings.
    pub fn reminder(&mut self, ui: &mut Ui, st: &AccountState) -> bool {
        if self.later || st.has_recovery != Some(false) {
            return false;
        }
        let mut go = false;
        card(ui, "No recovery code", |ui| {
            note(ui, "If you forget your password, a recovery code gets you back into your account.", MUTED);
            ui.add_space(4.0);
            match buttons(ui, &[("Make one", true, Some(GOOD)), ("Later", true, None)]) {
                Some(0) => {
                    self.open(Page::NewCode);
                    go = true;
                }
                Some(_) => self.later = true,
                None => {}
            }
        });
        ui.add_space(4.0);
        go
    }
}

fn save(saver: &Saver, code: &str, server: &str, username: &str) -> anyhow::Result<String> {
    use std::io::Write;
    let place = (saver.place)()?;
    let name = place.free("Odins-Mirror-recovery-code.txt");
    let mut f = place.create(&[&name])?;
    write!(
        f,
        "Odin's Mirror recovery code\r\n\r\nServer: {server}\r\nUsername: {username}\r\nCode: {code}\r\n\r\nIf you forget your password: Settings > Account > Forgot password? The code works once.\r\n"
    )?;
    f.keep()?;
    Ok(place.at(&[&name]).display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_password_is_typed_twice() {
        assert_eq!(new_password("", ""), Some(String::new()));
        assert_eq!(new_password("long enough", ""), Some(String::new()));
        assert!(new_password("short", "short").unwrap().contains("8"));
        assert!(new_password("long enough", "long enuogh").unwrap().contains("match"));
        assert_eq!(new_password("long enough", "long enough"), None);
    }
}
