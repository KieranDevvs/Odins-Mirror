//! What the app knows and does: the paired computers, how each is doing, and
//! pairing. Network work runs in the background and wakes the screen when
//! something changes.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result};
use om_friends::account::{Account, SavedAccount};
use om_friends::{route, Via};
use om_net::Identity;
use om_proto::identity::Machine;
use om_proto::{HostKind, HostStatus};
use om_remote::fleet::{Fleet, Target};
use om_remote::remember::Memory;
use om_remote::view::To;
use serde::{Deserialize, Serialize};

use crate::host::Host;
use crate::updates::Updates;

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
    /// The friend's shared device that turned out to be this same one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<Via>,
}

/// Something to open.
#[derive(Debug, Clone, PartialEq)]
pub struct Place {
    /// What it's called here.
    pub title: String,
    pub at: At,
}

#[derive(Debug, Clone, PartialEq)]
pub enum At {
    /// `fingerprint`: its own, once it's known.
    Address { address: String, fingerprint: Option<String> },
    /// Through the friend's account.
    Friend { friend: String, machine: Machine },
}

impl Computer {
    pub fn place(&self) -> Place {
        Place { title: self.title().into(), at: At::Address { address: self.address.clone(), fingerprint: Some(self.fingerprint.clone()) } }
    }

    pub fn title(&self) -> &str {
        if self.label.trim().is_empty() { &self.name } else { &self.label }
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
    /// Evenly spaced frames, unless a computer is set otherwise.
    #[serde(default)]
    smooth_video: bool,
    /// Don't look for a newer version by itself.
    #[serde(default)]
    no_update_check: bool,
    /// Identity server sign-in, if any.
    account: Option<SavedAccount>,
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
    pub smooth_video: bool,
    pub no_update_check: bool,
    pub signed_in: Option<SavedAccount>,
    /// Bumped to make an abandoned pairing attempt's news irrelevant.
    attempt: u64,
}

pub struct Model {
    /// How the computers are doing, and commands to them.
    pub fleet: Fleet,
    /// This phone, shared with others.
    pub host: Arc<Host>,
    /// The sign-in, and friends.
    pub account: Account,
    pub updates: Updates,
    shared: Arc<Mutex<Shared>>,
    id: Arc<Identity>,
    path: PathBuf,
    rt: tokio::runtime::Runtime,
    pairing_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    ctx: egui::Context,
}

fn save(s: &Shared, path: &Path) {
    let saved = Saved { device_name: Some(s.device_name.clone()), button: s.button, no_remember: s.no_remember, smooth_video: s.smooth_video, no_update_check: s.no_update_check, account: s.signed_in.clone(), computer: s.computers.clone() };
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
            smooth_video: saved.smooth_video,
            no_update_check: saved.no_update_check,
            device_name: saved.device_name.unwrap_or(default_name),
            signed_in: saved.account,
            ..Default::default()
        };
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
        let (id, repaint) = (Arc::new(id), ctx.clone());
        let fleet = Fleet::new(id.clone(), rt.handle().clone(), move || repaint.request_repaint());
        let repaint = ctx.clone();
        let check = !shared.no_update_check;
        let (signed_in, device_name) = (shared.signed_in.clone(), shared.device_name.clone());
        let shared = Arc::new(Mutex::new(shared));
        let named = shared.clone();
        let account = Account::start(rt.handle(), signed_in, move || named.lock().unwrap().device_name.clone(), move || repaint.request_repaint());
        let repaint = ctx.clone();
        let host = Host::new(&dir, device_name, rt.handle().clone(), account.saved.clone(), move || repaint.request_repaint())?;
        let repaint = ctx.clone();
        let updates = Updates::start(rt.handle(), check, move || repaint.request_repaint());
        // Keep the sign-in when it changes (signed in, out, or expired).
        let (mut saved, keep, to) = (account.saved.clone(), shared.clone(), path.clone());
        rt.spawn(async move {
            while saved.changed().await.is_ok() {
                let mut s = keep.lock().unwrap();
                s.signed_in = saved.borrow_and_update().clone();
                save(&s, &to);
            }
        });
        Ok(Self { fleet, host, account, updates, shared, id, path, rt, pairing_task: Mutex::new(None), ctx })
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

    pub fn set_update_check(&self, on: bool) {
        let mut s = self.get();
        s.no_update_check = !on;
        save(&s, &self.path);
        self.updates.set_auto(on);
    }

    /// Whether a computer on the list turned out to be a phone.
    pub fn set_phone(&self, fingerprint: &str, phone: bool) {
        let mut s = self.get();
        if let Some(c) = s.computers.iter_mut().find(|c| c.fingerprint == fingerprint && c.phone != phone) {
            c.phone = phone;
            save(&s, &self.path);
        }
    }

    pub fn set_smooth_video(&self, on: bool) {
        let mut s = self.get();
        s.smooth_video = on;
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

    /// The ways to a computer on the list, to tell it things: its address, or
    /// the account it's shared through right now.
    pub fn target(&self, c: &Computer) -> Target {
        let me = self.get().signed_in.clone();
        let through = me.and_then(|me| {
            let st = self.account.state();
            let own = st.mine_with(&c.fingerprint).map(|m| me.to(&me.username, m.id));
            own.or_else(|| c.via.as_ref().and_then(|v| Some(me.to(&v.friend, v.find(&st.friends)?.id))))
        });
        Target { address: Some(c.address.clone()), fingerprint: Some(c.fingerprint.clone()), through }
    }

    /// The same for something shared through an account that isn't on the list.
    pub fn shared_target(&self, friend: &str, machine: &Machine) -> Target {
        let me = self.get().signed_in.clone().unwrap_or_default();
        let own = me.username == friend;
        let fingerprint = self.account.state().mine.iter().filter_map(|d| d.shared.as_ref()).find(|s| own && s.machine == machine.id).map(|s| s.fingerprint.clone());
        Target { address: None, fingerprint, through: Some(me.to(friend, machine.id)) }
    }

    /// Keep checking every computer, and what's learnt from them.
    pub fn keep_checking(&self) {
        let computers = self.get().computers.clone();
        for c in &computers {
            self.fleet.keep_checking(&self.target(c));
            if let Some(Ok(status)) = self.fleet.get(&c.fingerprint).state {
                learn(&mut self.get(), &c.fingerprint, &status, &self.path);
            }
        }
        self.ctx.request_repaint_after(Duration::from_secs(1));
    }

    /// Ask a device to trust this phone. If it's known, only that very one is asked.
    pub fn pair(&self, to: Target) {
        self.cancel_pairing();
        let (attempt, name) = {
            let mut s = self.get();
            s.pairing = Some(Pairing::Connecting);
            let name = match (&to.through, &s.signed_in) {
                (Some(t), Some(me)) => me.name_for(&t.friend, &s.device_name),
                _ => s.device_name.clone(),
            };
            (s.attempt, name)
        };
        let (shared, id, path, ctx, fleet) = (self.shared.clone(), self.id.clone(), self.path.clone(), self.ctx.clone(), self.fleet.clone());
        let way = self.fleet.shortcut(&to);
        let task = self.rt.spawn(async move {
            let set = |p: Pairing| {
                let mut s = shared.lock().unwrap();
                if s.attempt == attempt {
                    s.pairing = Some(p);
                    ctx.request_repaint();
                }
            };
            match om_remote::pair(&id, &way, &name, |code| set(Pairing::Waiting(code))).await {
                Ok(p) => {
                    {
                        let mut s = shared.lock().unwrap();
                        fleet.trusted(&to.key());
                        if let Some(address) = &to.address {
                            reached(&mut s, address, &p.host_name, &p.fingerprint);
                            fleet.trusted(&p.fingerprint);
                            save(&s, &path);
                        }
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

    /// The saved one at an address.
    pub fn find(&self, address: &str) -> Option<Computer> {
        let address = om_remote::with_default_port(address);
        self.get().computers.iter().find(|c| c.address.eq_ignore_ascii_case(&address)).cloned()
    }

    /// Show its screen and control it.
    pub fn watch(&self, place: Place) -> crate::viewer::Viewer {
        let (name, remember, smooth, account) = {
            let s = self.get();
            (s.device_name.clone(), !s.no_remember, s.smooth_video, s.signed_in.clone().unwrap_or_default())
        };
        let to = match &place.at {
            At::Address { address, fingerprint } => To::Address { address: address.clone(), pin: fingerprint.clone() },
            At::Friend { friend, machine } => {
                // Its number may have changed since.
                let now = Via { friend: friend.clone(), name: machine.name.clone() }.find(&self.account.state().everyone(&account.username));
                let machine = Some(now.map_or(machine.id, |m| m.id));
                To::Friend(route::To { server: account.server, token: account.token, friend: friend.clone(), machine })
            }
        };
        // What there is to learn once it lets us in: who it is.
        let (shared, path, fleet, dir, at) = (self.shared.clone(), self.path.clone(), self.fleet.clone(), self.dir().to_path_buf(), place.at.clone());
        let learn = move |host_name: &str, fingerprint: &str| {
            let mut s = shared.lock().unwrap();
            match &at {
                At::Address { address, .. } => {
                    reached(&mut s, address, host_name, fingerprint);
                    fleet.forget(fingerprint);
                }
                At::Friend { friend, machine } => {
                    if let Some(c) = s.computers.iter_mut().find(|c| c.fingerprint == fingerprint) {
                        c.via = Some(Via { friend: friend.clone(), name: machine.name.clone() });
                    }
                }
            }
            save(&s, &path);
            Memory::open(&dir, fingerprint, remember)
        };
        let mut v = crate::viewer::Viewer::open(&self.rt, self.id.clone(), place, to, name, learn, self.ctx.clone());
        v.smooth = smooth;
        v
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

/// The device at `address` proved to be `fingerprint`: put it on the list, or
/// bring what's there up to date. It keeps the name it was given here.
fn reached(s: &mut Shared, address: &str, host_name: &str, fingerprint: &str) {
    let known = s.computers.iter().position(|c| c.fingerprint == fingerprint);
    // Something else was there before (and its new identity was accepted).
    let known = known.or_else(|| s.computers.iter().position(|c| c.address.eq_ignore_ascii_case(address)));
    let mut c = Computer { name: host_name.into(), address: address.into(), fingerprint: fingerprint.into(), wake: vec![], label: String::new(), phone: false, via: None };
    let Some(i) = known else { return s.computers.push(c) };
    let old = &mut s.computers[i];
    c.label = old.label.clone();
    if old.fingerprint == fingerprint {
        (c.wake, c.phone, c.via) = (old.wake.clone(), old.phone, old.via.clone());
    }
    *old = c;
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

    #[test]
    fn a_device_is_on_the_list_once() {
        let mut s = Shared::default();
        reached(&mut s, "a:1", "PC", "F1");
        s.computers[0].label = "Desk".into();
        s.computers[0].wake = vec![[1; 6]];
        // The same one, elsewhere.
        reached(&mut s, "b:1", "PC", "F1");
        assert_eq!((s.computers.len(), s.computers[0].address.as_str(), s.computers[0].title()), (1, "b:1", "Desk"));
        assert_eq!(s.computers[0].wake.len(), 1);
        // Reinstalled: another key at the same address.
        reached(&mut s, "b:1", "PC", "F2");
        assert_eq!((s.computers.len(), s.computers[0].fingerprint.as_str(), s.computers[0].title()), (1, "F2", "Desk"));
        assert!(s.computers[0].wake.is_empty());
        reached(&mut s, "c:1", "Other", "F3");
        assert_eq!(s.computers.len(), 2);
    }

    #[test]
    fn the_sign_in_is_kept() {
        let s = Shared { signed_in: Some(SavedAccount { server: "id.example.com".into(), username: "odin".into(), token: "t".into(), ..Default::default() }), ..Default::default() };
        let dir = std::env::temp_dir().join(format!("om-model-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        save(&s, &dir.join("computers.toml"));
        assert_eq!(Saved::load(&dir.join("computers.toml")).account, s.signed_in);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
