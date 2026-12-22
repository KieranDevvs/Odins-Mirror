//! What the app knows and does: the paired computers, how each is doing, and
//! pairing. Network work runs in the background and wakes the screen when
//! something changes.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result};
use om_net::Identity;
use om_proto::{HostKind, HostStatus};
use om_remote::fleet::{Fleet, Target};
use om_remote::remember::Memory;
use serde::{Deserialize, Serialize};

use crate::host::Host;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Computer {
    pub name: String,
    pub address: String,
    /// Its own fingerprint, from pairing. Commands go to this computer or nowhere.
    pub fingerprint: String,
    /// Network adapters to wake it with.
    #[serde(default)]
    pub wake: Vec<[u8; 6]>,
    /// What you call it (empty: what it calls itself).
    #[serde(default)]
    pub label: String,
    /// It's a phone itself, which can do less.
    #[serde(default)]
    pub phone: bool,
}

impl Computer {
    pub fn title(&self) -> &str {
        if self.label.trim().is_empty() { &self.name } else { &self.label }
    }

    pub fn target(&self) -> Target {
        Target { address: self.address.clone(), fingerprint: self.fingerprint.clone() }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    /// What computers call this phone when it asks to be trusted.
    device_name: Option<String>,
    /// Where the floating button is on a computer's screen (0..1 of the room).
    button: Option<[f32; 2]>,
    /// Don't remember how each computer's viewer was left.
    #[serde(default)]
    no_remember: bool,
    #[serde(default)]
    computer: Vec<Computer>,
}

impl Saved {
    fn load(path: &Path) -> Self {
        std::fs::read_to_string(path).ok().and_then(|s| toml::from_str(&s).ok()).unwrap_or_default()
    }

    fn save(&self, path: &Path) -> Result<()> {
        let tmp = path.with_extension("new");
        std::fs::write(&tmp, toml::to_string_pretty(self)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Pairing {
    Connecting,
    /// Waiting for the person at the computer; the code to compare.
    Waiting(String),
    Failed(String),
    Done(String),
}

#[derive(Default)]
pub struct Shared {
    pub computers: Vec<Computer>,
    pub pairing: Option<Pairing>,
    pub device_name: String,
    pub button: Option<[f32; 2]>,
    pub no_remember: bool,
    /// Bumped to make an abandoned pairing attempt's news irrelevant.
    attempt: u64,
}

pub struct Model {
    /// How the computers are doing, and commands to them.
    pub fleet: Fleet,
    /// This phone, shared with others.
    pub host: Arc<Host>,
    shared: Arc<Mutex<Shared>>,
    id: Arc<Identity>,
    path: PathBuf,
    rt: tokio::runtime::Runtime,
    pairing_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    ctx: egui::Context,
}

fn save(s: &Shared, path: &Path) {
    let saved = Saved { device_name: Some(s.device_name.clone()), button: s.button, no_remember: s.no_remember, computer: s.computers.clone() };
    if let Err(e) = saved.save(path) {
        eprintln!("save {}: {e:#}", path.display());
    }
}

impl Model {
    pub fn start(dir: PathBuf, default_name: String, ctx: egui::Context) -> Result<Self> {
        let id = Identity::load_or_generate(&dir, Identity::CLIENT).context("this phone's key")?;
        let path = dir.join("computers.toml");
        let saved = Saved::load(&path);
        let shared = Shared {
            computers: saved.computer,
            button: saved.button,
            no_remember: saved.no_remember,
            device_name: saved.device_name.unwrap_or(default_name),
            ..Default::default()
        };
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
        let (id, repaint) = (Arc::new(id), ctx.clone());
        let fleet = Fleet::new(id.clone(), rt.handle().clone(), move || repaint.request_repaint());
        let repaint = ctx.clone();
        let host = Host::new(&dir, shared.device_name.clone(), rt.handle().clone(), move || repaint.request_repaint())?;
        Ok(Self { fleet, host, shared: Arc::new(Mutex::new(shared)), id, path, rt, pairing_task: Mutex::new(None), ctx })
    }

    pub fn get(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap()
    }

    pub fn button(&self) -> Option<[f32; 2]> {
        self.get().button
    }

    /// Remember where the floating button was left.
    pub fn place_button(&self, at: [f32; 2]) {
        let mut s = self.get();
        s.button = Some(at);
        save(&s, &self.path);
    }

    pub fn rename_device(&self, name: String) {
        let mut s = self.get();
        *self.host.door.host_name.lock().unwrap() = name.clone();
        s.device_name = name;
        save(&s, &self.path);
    }

    /// Whether viewers remember how they were left (sound, screen...).
    pub fn set_remember(&self, on: bool) {
        let mut s = self.get();
        s.no_remember = !on;
        save(&s, &self.path);
    }

    fn dir(&self) -> &Path {
        self.path.parent().unwrap_or(Path::new("."))
    }

    /// Call a computer something else here (nothing: its own name).
    pub fn rename(&self, fingerprint: &str, label: String) {
        let mut s = self.get();
        if let Some(c) = s.computers.iter_mut().find(|c| c.fingerprint == fingerprint) {
            c.label = label;
            save(&s, &self.path);
        }
    }

    /// Keep checking every computer, and what's learnt from them.
    pub fn keep_checking(&self) {
        let computers = self.get().computers.clone();
        for c in &computers {
            self.fleet.keep_checking(&c.target());
            if let Some(Ok(status)) = self.fleet.get(&c.fingerprint).state {
                learn(&mut self.get(), &c.fingerprint, &status, &self.path);
            }
        }
        self.ctx.request_repaint_after(Duration::from_secs(1));
    }

    pub fn pair(&self, address: String) {
        self.cancel_pairing();
        let (attempt, name) = {
            let mut s = self.get();
            s.pairing = Some(Pairing::Connecting);
            (s.attempt, s.device_name.clone())
        };
        let (shared, id, path, ctx, fleet) = (self.shared.clone(), self.id.clone(), self.path.clone(), self.ctx.clone(), self.fleet.clone());
        let task = self.rt.spawn(async move {
            let set = |p: Pairing| {
                let mut s = shared.lock().unwrap();
                if s.attempt == attempt {
                    s.pairing = Some(p);
                    ctx.request_repaint();
                }
            };
            match om_remote::pair(&id, &address, None, &name, |code| set(Pairing::Waiting(code))).await {
                Ok(p) => {
                    {
                        let mut s = shared.lock().unwrap();
                        fleet.forget(&p.fingerprint);
                        // Asked again: it keeps the name it was given here.
                        let label = s.computers.iter().find(|c| c.fingerprint == p.fingerprint).map(|c| c.label.clone()).unwrap_or_default();
                        s.computers.retain(|c| c.fingerprint != p.fingerprint);
                        s.computers.push(Computer {
                            label,
                            name: p.host_name.clone(),
                            address: om_remote::with_default_port(&address),
                            fingerprint: p.fingerprint,
                            wake: Vec::new(),
                            phone: false,
                        });
                        save(&s, &path);
                    }
                    set(Pairing::Done(p.host_name));
                }
                Err(e) => set(Pairing::Failed(e.to_string())),
            }
        });
        *self.pairing_task.lock().unwrap() = Some(task);
    }

    /// Stop asking. The request disappears at the computer too.
    pub fn cancel_pairing(&self) {
        if let Some(t) = self.pairing_task.lock().unwrap().take() {
            t.abort();
        }
        let mut s = self.get();
        s.attempt += 1;
        s.pairing = None;
    }

    /// Show its screen and control it.
    pub fn watch(&self, c: &Computer) -> crate::viewer::Viewer {
        let (name, remember) = {
            let s = self.get();
            (s.device_name.clone(), !s.no_remember)
        };
        let memory = Memory::open(self.dir(), &c.fingerprint, remember);
        crate::viewer::Viewer::open(&self.rt, self.id.clone(), c.clone(), name, memory, self.ctx.clone())
    }

    /// Take a computer off this phone's list. (The computer still trusts the
    /// phone until it's revoked there.)
    pub fn forget(&self, fingerprint: &str) {
        let mut s = self.get();
        s.computers.retain(|c| c.fingerprint != fingerprint);
        self.fleet.forget(fingerprint);
        om_remote::remember::forget(self.dir(), fingerprint);
        save(&s, &self.path);
    }
}

/// Keep the name and wake addresses fresh, for when it's asleep.
fn learn(s: &mut Shared, fingerprint: &str, status: &HostStatus, path: &Path) {
    let Some(c) = s.computers.iter_mut().find(|c| c.fingerprint == fingerprint) else { return };
    let mut new = c.clone();
    new.name = status.host_name.clone();
    new.phone = status.kind == HostKind::Phone;
    if !status.wake.is_empty() {
        new.wake = status.wake.clone();
    }
    if *c != new {
        *c = new;
        save(s, path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_from_before_names_still_loads() {
        let s: Saved = toml::from_str("[[computer]]\nname = \"PC\"\naddress = \"a:1\"\nfingerprint = \"F\"\n").unwrap();
        let mut c = s.computer[0].clone();
        assert_eq!(c.title(), "PC");
        c.label = "Desk".into();
        assert_eq!(c.title(), "Desk");
    }
}
