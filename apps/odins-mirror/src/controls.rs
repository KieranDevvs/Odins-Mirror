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
    /// The computer being asked to trust this one, by address.
    asking: Option<String>,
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
    /// another that answers).
    pub fn live(&mut self, r: &RecentHost) -> Option<Live> {
        let c = target(r)?;
        let (_, fleet) = self.fleet()?;
        fleet.keep_checking(&c);
        Some(fleet.get(&c.fingerprint))
    }

    pub fn send(&mut self, c: &Target, ask: Ask) {
        if let Some((_, f)) = self.fleet() {
            f.send(c, ask);
        }
    }

    // ------------------------------------------------------------ trust

    pub fn is_asking(&self, address: &str) -> bool {
        self.asking.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(address))
    }

    pub fn asking(&self) -> Option<&str> {
        self.asking.as_deref()
    }

    /// Ask the computer at `address` to trust this one. If it's known, only
    /// that very computer is asked.
    pub fn pair(&mut self, address: &str, client: &ClientConfig) {
        self.stop_pairing();
        self.asking = Some(address.into());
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
        if let (Some(d), Some(address)) = (done, &self.asking) {
            client.remember(address, &d.host_name, &d.fingerprint);
            if let Some((_, f)) = &self.link {
                f.forget(&d.fingerprint);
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
        let Some(address) = self.asking.clone() else { return };
        ui.indent("asking", |ui| {
            if let Some(p) = &self.problem {
                note(ui, p, BAD);
            }
            let pairing = self.pairing.clone();
            let failed = match &*pairing.lock().unwrap() {
                None | Some(Pairing::Connecting | Pairing::Done(_)) => {
                    note(ui, &format!("Asking {address} to trust this PC..."), MUTED);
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
                    self.pair(&address, client);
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
    pub fn menus(&mut self, m: &mut Menu, r: &RecentHost, l: Option<&Live>) -> Option<(Target, Ask)> {
        let about = About { name: r.title(), known: r.fingerprint.is_some(), can_wake: !r.wake.is_empty(), this: "this PC", phone: r.phone };
        match power_and_displays(m, &about, l, &mut self.force)? {
            Picked::Do(ask) => Some((target(r)?, ask)),
            Picked::Wake => {
                if let (Some(c), Some((_, f))) = (target(r), self.fleet()) {
                    f.wake(&c, r.wake.clone());
                }
                None
            }
        }
    }
}

fn target(r: &RecentHost) -> Option<Target> {
    Some(Target { address: r.address.clone(), fingerprint: r.fingerprint.clone()? })
}

/// While computers are on screen, their state should keep up.
pub fn keep_fresh(ctx: &egui::Context) {
    ctx.request_repaint_after(Duration::from_secs(1));
}

fn note(ui: &mut Ui, text: &str, color: egui::Color32) {
    ui.add(egui::Label::new(RichText::new(text).color(color)).wrap());
}
