//! Controlling computers that trust this one, without opening their screens:
//! how they're doing (for the list), and the Power and Displays menus. Also
//! asking a computer to trust this one. (The Android app has the same.)

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use egui::{RichText, Ui};
use om_net::Identity;
use om_remote::fleet::{Ask, Fleet, Live, Target};
use om_remote::Paired;

use crate::launcher::{ClientConfig, RecentHost};
use crate::ui_theme::computer::{power_and_displays, About, Picked};
use crate::ui_theme::menu::Menu;
use crate::ui_theme::{self as t, BAD, MUTED, WARN};

/// Asking a computer to trust this one.
enum Pairing {
    Connecting,
    /// The code to compare with the one it shows.
    Waiting(String),
    Failed(String),
    Done(Paired),
}

pub struct Controls {
    rt: tokio::runtime::Handle,
    ctx: egui::Context,
    /// This device's key, and the lines to computers. Made when first needed.
    link: Option<(Arc<Identity>, Fleet)>,
    problem: Option<String>,
    /// The computer being asked to trust this one, and what it's called here.
    asking: Option<(Target, String)>,
    pairing: Arc<Mutex<Option<Pairing>>>,
    task: Option<tokio::task::JoinHandle<()>>,
    /// Force programs to close (while the Turn off or Restart menu is open).
    force: bool,
}

impl Controls {
    pub fn new(rt: tokio::runtime::Handle, ctx: egui::Context) -> Self {
        Self { rt, ctx, link: None, problem: None, asking: None, pairing: Default::default(), task: None, force: false }
    }

    fn fleet(&mut self) -> Option<&(Arc<Identity>, Fleet)> {
        if self.link.is_none() {
            let made: Result<_> = crate::client::our_identity();
            match made {
                Ok(id) => {
                    let (id, ctx) = (Arc::new(id), self.ctx.clone());
                    let fleet = Fleet::new(id.clone(), self.rt.clone(), move || ctx.request_repaint());
                    (self.link, self.problem) = (Some((id, fleet)), None);
                }
                Err(e) => self.problem = Some(format!("{e:#}")),
            }
        }
        self.link.as_ref()
    }

    /// How a computer is doing. Call while it's on screen: it's checked now
    /// and then. None if it was never reached (so there's no telling it from
    /// another that answers). `closely`: its menu is open, so the identity
    /// server is asked for the way if it takes that.
    pub fn live(&mut self, c: &Target, closely: bool) -> Option<Live> {
        if c.fingerprint.is_none() && c.through.is_none() {
            return None;
        }
        let (_, fleet) = self.fleet()?;
        if closely {
            fleet.look(c);
        } else {
            fleet.keep_checking(c);
        }
        Some(fleet.get(&c.key()))
    }

    pub fn send(&mut self, c: &Target, ask: Ask) {
        if let Some((_, f)) = self.fleet() {
            f.send(c, ask);
        }
    }

    // ------------------------------------------------------------ trust

    pub fn is_asking(&self, c: &Target) -> bool {
        self.asking.as_ref().is_some_and(|(a, _)| a.key() == c.key())
    }

    pub fn asking(&self) -> Option<&Target> {
        self.asking.as_ref().map(|(a, _)| a)
    }

    /// Ask a computer to trust this one. If it's known, only that very
    /// computer is asked.
    pub fn pair(&mut self, to: Target, title: &str, client: &ClientConfig) {
        self.stop_pairing();
        self.asking = Some((to.clone(), title.into()));
        let Some((id, fleet)) = self.fleet() else { return };
        let (id, to) = (id.clone(), fleet.shortcut(&to));
        let name = match (&to.through, &client.account) {
            (Some(t), Some(me)) => me.name_for(&t.friend, &client.name),
            _ => client.name.clone(),
        };
        // Its own slot, so an abandoned attempt has nowhere to report to.
        self.pairing = Arc::new(Mutex::new(Some(Pairing::Connecting)));
        let (slot, ctx) = (self.pairing.clone(), self.ctx.clone());
        self.task = Some(self.rt.spawn(async move {
            let set = |p| {
                *slot.lock().unwrap() = Some(p);
                ctx.request_repaint();
            };
            let r = om_remote::pair(&id, &to, &name, |code| set(Pairing::Waiting(code))).await;
            set(r.map_or_else(|e| Pairing::Failed(e.to_string()), Pairing::Done));
        }));
    }

    /// Stop asking. The request disappears at the computer too.
    pub fn stop_pairing(&mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
        }
        self.pairing = Default::default();
        self.asking = None;
    }

    /// Learn from what came in; true if `client` changed.
    pub fn poll(&mut self, client: &mut ClientConfig) -> bool {
        let before = client.recent.clone();
        let done = {
            let mut p = self.pairing.lock().unwrap();
            match &*p {
                Some(Pairing::Done(d)) => {
                    let d = d.clone();
                    *p = None;
                    Some(d)
                }
                _ => None,
            }
        };
        if let (Some(d), Some((to, _))) = (done, &self.asking) {
            let mut key = to.key();
            if let Some(address) = &to.address {
                client.remember(address, &d.host_name, &d.fingerprint);
                key = d.fingerprint;
            }
            if let Some((_, f)) = &self.link {
                f.trusted(&key);
            }
            self.stop_pairing();
        }
        if let Some((_, f)) = &self.link {
            for r in &mut client.recent {
                if let Some(Ok(s)) = r.fingerprint.as_ref().and_then(|fp| f.get(fp).state) {
                    r.phone = s.kind == om_proto::HostKind::Phone;
                    // For waking it when it's asleep.
                    if !s.wake.is_empty() && s.wake != r.wake {
                        r.wake = s.wake;
                    }
                }
            }
        }
        client.recent != before
    }

    /// How asking is going. The code is for people to compare: always in view.
    pub fn show(&mut self, ui: &mut Ui, client: &ClientConfig) {
        let Some((to, title)) = self.asking.clone() else { return };
        ui.indent("asking", |ui| {
            if let Some(p) = &self.problem {
                note(ui, p, BAD);
            }
            let pairing = self.pairing.clone();
            let failed = match &*pairing.lock().unwrap() {
                None | Some(Pairing::Connecting | Pairing::Done(_)) => {
                    note(ui, &format!("Asking {title} to trust this PC..."), MUTED);
                    false
                }
                Some(Pairing::Waiting(code)) => {
                    note(ui, "On that computer, choose Always trust and check that it shows this code:", t::TEXT);
                    ui.label(RichText::new(code).size(t::LARGE).color(t::TEXT));
                    note(ui, "If it shows a different one, someone is intercepting the connection: choose Deny there.", WARN);
                    false
                }
                Some(Pairing::Failed(e)) => {
                    note(ui, e, BAD);
                    true
                }
            };
            ui.horizontal(|ui| {
                if failed && t::small_button(ui, "Try again").clicked() {
                    self.pair(to, &title, client);
                } else if t::small_button(ui, if failed { "Close" } else { "Stop asking" }).clicked() {
                    self.stop_pairing();
                }
            });
        });
        ui.add_space(4.0);
    }

    // ------------------------------------------------------------ menus

    /// The Power and Displays menus of a computer. Returns what was picked:
    /// ask whether that's really meant, then `send` it.
    /// `saved`: what's known about it, if it was reached by address.
    pub fn menus(&mut self, m: &mut Menu, title: &str, c: &Target, saved: Option<&RecentHost>, l: Option<&Live>) -> Option<Ask> {
        let wake = saved.map(|r| r.wake.clone()).unwrap_or_default();
        let known = c.fingerprint.is_some() || c.through.is_some();
        let about = About { name: title, known, can_wake: !wake.is_empty(), this: "this PC", phone: saved.is_some_and(|r| r.phone), can_ask: true };
        match power_and_displays(m, &about, l, &mut self.force)? {
            Picked::Do(ask) => Some(ask),
            Picked::Wake => {
                if let Some((_, f)) = self.fleet() {
                    f.wake(c, wake);
                }
                None
            }
        }
    }
}

/// While computers are on screen, their state should keep up.
pub fn keep_fresh(ctx: &egui::Context) {
    ctx.request_repaint_after(Duration::from_secs(1));
}

fn note(ui: &mut Ui, text: &str, color: egui::Color32) {
    ui.add(egui::Label::new(RichText::new(text).color(color)).wrap());
}
