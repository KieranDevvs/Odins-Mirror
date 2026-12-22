//! Controls for a computer that trusts this one, without opening its screen:
//! sleep, lock, turn off, restart, displays and waking it. They unfold under
//! the computer's row in the Computers tab. (The Android app has the same.)

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use egui::{RichText, Ui};
use om_net::Identity;
use om_proto::{DisplayMode, HostStatus};
use om_remote::fleet::{describe, Action, Ask, Fleet, Live, Target};
use om_remote::{Error, Paired};

use crate::launcher::ClientConfig;
use crate::ui_theme::{self as t, pill, BAD, GOOD, MUTED, WARN};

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
    /// The computer whose controls show, by address.
    open: Option<String>,
    ask: Option<Ask>,
    pairing: Arc<Mutex<Option<Pairing>>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Controls {
    pub fn new(rt: tokio::runtime::Handle, ctx: egui::Context) -> Self {
        Self { rt, ctx, link: None, problem: None, open: None, ask: None, pairing: Default::default(), task: None }
    }

    pub fn is_open(&self, address: &str) -> bool {
        self.open.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(address))
    }

    pub fn toggle(&mut self, address: &str) {
        let open = !self.is_open(address);
        self.close();
        if open {
            self.open = Some(address.into());
            if let Some((_, f)) = self.fleet() {
                f.refresh();
            }
        }
    }

    pub fn close(&mut self) {
        self.stop_pairing();
        self.open = None;
        self.ask = None;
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

    /// Ask the computer at `address` to trust this one. If it's known, only
    /// that very computer is asked.
    pub fn pair(&mut self, address: &str, client: &ClientConfig) {
        self.close();
        self.open = Some(address.into());
        let Some((id, _)) = self.fleet() else { return };
        let id = id.clone();
        let (address, name) = (address.to_string(), client.name.clone());
        let pin = client.find(&address).and_then(|r| r.fingerprint.clone());
        // Its own slot, so an abandoned attempt has nowhere to report to.
        self.pairing = Arc::new(Mutex::new(Some(Pairing::Connecting)));
        let (slot, ctx) = (self.pairing.clone(), self.ctx.clone());
        self.task = Some(self.rt.spawn(async move {
            let set = |p| {
                *slot.lock().unwrap() = Some(p);
                ctx.request_repaint();
            };
            let r = om_remote::pair(&id, &address, pin.as_deref(), &name, |code| set(Pairing::Waiting(code))).await;
            set(r.map_or_else(|e| Pairing::Failed(e.to_string()), Pairing::Done));
        }));
    }

    /// Stop asking. The request disappears at the computer too.
    fn stop_pairing(&mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
        }
        self.pairing = Default::default();
    }

    /// Learn from what came in; true if `client` changed.
    pub fn poll(&mut self, client: &mut ClientConfig) -> bool {
        let Some(address) = self.open.clone() else { return false };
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
        if let Some(d) = done {
            client.remember(&address, &d.host_name, &d.fingerprint);
            if let Some((_, f)) = &self.link {
                f.forget(&d.fingerprint);
            }
        }
        if let Some(r) = client.recent.iter_mut().find(|r| r.address.eq_ignore_ascii_case(&address)) {
            let state = r.fingerprint.as_ref().zip(self.link.as_ref()).and_then(|(fp, (_, f))| f.get(fp).state);
            if let Some(Ok(s)) = state {
                // For waking it when it's asleep.
                if !s.wake.is_empty() {
                    r.wake = s.wake;
                }
            }
        }
        client.recent != before
    }

    /// The controls of the open computer.
    pub fn show(&mut self, ui: &mut Ui, client: &ClientConfig) {
        let Some(address) = self.open.clone() else { return };
        ui.indent("controls", |ui| self.contents(ui, client, &address));
        ui.add_space(4.0);
    }

    fn contents(&mut self, ui: &mut Ui, client: &ClientConfig, address: &str) {
        self.fleet();
        if let Some(p) = &self.problem {
            note(ui, p, BAD);
            return;
        }
        let pairing = self.pairing.clone();
        let now = pairing.lock().unwrap();
        if let Some(p) = &*now {
            match p {
                Pairing::Connecting | Pairing::Done(_) => note(ui, "Connecting...", MUTED),
                Pairing::Waiting(code) => {
                    note(ui, "On that computer, choose Always trust and check that it shows this code:", t::TEXT);
                    ui.label(RichText::new(code).size(t::LARGE).color(t::TEXT));
                    note(ui, "If it shows a different one, someone is intercepting the connection: choose Deny there.", WARN);
                }
                Pairing::Failed(e) => note(ui, e, BAD),
            }
            let failed = matches!(p, Pairing::Failed(_));
            drop(now);
            ui.horizontal(|ui| {
                if failed && t::small_button(ui, "Try again").clicked() {
                    self.pair(address, client);
                } else if t::small_button(ui, if failed { "Close" } else { "Stop asking" }).clicked() {
                    self.close();
                }
            });
            return;
        }
        drop(now);

        let Some(r) = client.find(address) else { return };
        let Some((fingerprint, (_, fleet))) = r.fingerprint.clone().zip(self.link.clone()) else { return };
        let c = Target { address: address.into(), fingerprint };
        fleet.keep_checking(&c);
        ui.ctx().request_repaint_after(Duration::from_secs(1));
        let l = fleet.get(&c.fingerprint);
        let name = if r.host_name.is_empty() { address } else { &r.host_name };

        ui.horizontal(|ui| {
            pill(ui, l.label(), color(&l));
            match (&l.state, &l.said) {
                _ if l.busy => note(ui, "Sending...", MUTED),
                (_, Some(Ok(done))) => note(ui, done, GOOD),
                (_, Some(Err(e))) => note(ui, e, BAD),
                (Some(Ok(s)), _) => note(ui, &describe(s), MUTED),
                (Some(Err(e)), _) => note(ui, &e.to_string(), MUTED),
                (None, _) => {}
            }
        });
        if self.ask.is_some() {
            return self.confirm(ui, name, &c, &fleet);
        }
        match &l.state {
            Some(Ok(s)) => {
                ui.add_enabled_ui(!l.busy, |ui| self.buttons(ui, s));
            }
            Some(Err(Error::NotTrusted)) => {
                note(ui, "It has to trust this PC first. Someone there is asked, once.", MUTED);
                if t::small_button(ui, "Ask to be trusted").clicked() {
                    self.pair(address, client);
                }
            }
            Some(Err(Error::Unreachable)) => {
                if !r.wake.is_empty() && ui.add_enabled_ui(!l.busy, |ui| t::small_button(ui, "Wake up")).inner.clicked() {
                    fleet.wake(&c, r.wake.clone());
                }
                note(ui, "Waking works on the same network, if Wake-on-LAN is on in the computer's settings.", MUTED);
            }
            _ => {}
        }
    }

    fn buttons(&mut self, ui: &mut Ui, s: &HostStatus) {
        let mut row = |ui: &mut Ui, name: &str, actions: &[Action]| {
            ui.horizontal(|ui| {
                t::setting_label(ui, name);
                for a in actions {
                    let on = matches!(a, Action::Display(m) if s.display == Some(*m));
                    if t::small_toggle(ui, on, a.label()).clicked() {
                        self.ask = Some(Ask::new(*a));
                    }
                }
            });
        };
        let power = [Action::Sleep, Action::Lock, Action::TurnOff, Action::Restart];
        row(ui, "Power", if s.can_sleep { &power } else { &power[1..] });
        let displays = [
            Action::ScreensOff,
            Action::Display(DisplayMode::PcOnly),
            Action::Display(DisplayMode::SecondOnly),
            Action::Display(DisplayMode::Extend),
            Action::Display(DisplayMode::Duplicate),
        ];
        row(ui, "Displays", if s.display.is_some() { &displays } else { &displays[..1] });
    }

    /// Nothing happens to a computer without a second click.
    fn confirm(&mut self, ui: &mut Ui, name: &str, c: &Target, fleet: &Fleet) {
        let Some(ask) = &mut self.ask else { return };
        note(ui, &ask.action.question(name), t::TEXT);
        note(ui, ask.action.warning(), MUTED);
        if ask.action.can_force() {
            t::checkbox(ui, &mut ask.force, "Force programs to close");
        }
        let ask = *ask;
        ui.horizontal(|ui| {
            if t::small_button(ui, &format!("Yes, {}", ask.action.label().to_lowercase())).clicked() && ask.ready() {
                fleet.send(c, ask);
                self.ask = None;
            } else if t::small_button(ui, "Cancel").clicked() {
                self.ask = None;
            }
        });
    }
}

fn note(ui: &mut Ui, text: &str, color: egui::Color32) {
    ui.add(egui::Label::new(RichText::new(text).color(color)).wrap());
}

fn color(l: &Live) -> egui::Color32 {
    match &l.state {
        Some(Ok(_)) => GOOD,
        None | Some(Err(Error::Unreachable)) => MUTED,
        Some(Err(Error::NotTrusted | Error::WrongHost)) => BAD,
        Some(Err(Error::Other(_))) => WARN,
    }
}
