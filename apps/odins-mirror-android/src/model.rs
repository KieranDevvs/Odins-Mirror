//! What the app knows and does: the paired computers, how each is doing, and
//! pairing. Network work runs in the background and wakes the screen when
//! something changes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use om_net::Identity;
use om_proto::{HostCommand, HostStatus};
use om_remote::{Error, Remote};
use serde::{Deserialize, Serialize};

/// How often a computer on screen is checked.
const CHECK_EVERY: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Computer {
    pub name: String,
    pub address: String,
    /// Its own fingerprint, from pairing. Commands go to this computer or nowhere.
    pub fingerprint: String,
    /// Network adapters to wake it with.
    #[serde(default)]
    pub wake: Vec<[u8; 6]>,
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    /// What computers call this phone when it asks to be trusted.
    device_name: Option<String>,
    /// Where the floating button is on a computer's screen (0..1 of the room).
    button: Option<[f32; 2]>,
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

#[derive(Debug, Clone, Default)]
pub struct Live {
    /// The last answer; None until the first.
    pub state: Option<Result<HostStatus, Error>>,
    checked: Option<Instant>,
    checking: bool,
    /// A command on its way.
    pub busy: bool,
    /// How the last command went.
    pub said: Option<Result<String, String>>,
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
    /// By fingerprint.
    pub live: HashMap<String, Live>,
    pub pairing: Option<Pairing>,
    pub device_name: String,
    pub button: Option<[f32; 2]>,
    /// Bumped to make an abandoned pairing attempt's news irrelevant.
    attempt: u64,
}

pub struct Model {
    shared: Arc<Mutex<Shared>>,
    id: Arc<Identity>,
    path: PathBuf,
    rt: tokio::runtime::Runtime,
    pairing_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    ctx: egui::Context,
}

fn save(s: &Shared, path: &Path) {
    let saved = Saved { device_name: Some(s.device_name.clone()), button: s.button, computer: s.computers.clone() };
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
            device_name: saved.device_name.unwrap_or(default_name),
            ..Default::default()
        };
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
        Ok(Self { shared: Arc::new(Mutex::new(shared)), id: Arc::new(id), path, rt, pairing_task: Mutex::new(None), ctx })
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
        s.device_name = name;
        save(&s, &self.path);
    }

    /// Check every computer that hasn't been checked for a while.
    pub fn keep_checking(&self) {
        let due: Vec<Computer> = {
            let mut s = self.get();
            let list = s.computers.clone();
            list.into_iter()
                .filter(|c| {
                    let l = s.live.entry(c.fingerprint.clone()).or_default();
                    let due = !l.checking && !l.busy && l.checked.is_none_or(|t| t.elapsed() > CHECK_EVERY);
                    l.checking |= due;
                    due
                })
                .collect()
        };
        for c in due {
            let (shared, id, path, ctx) = (self.shared.clone(), self.id.clone(), self.path.clone(), self.ctx.clone());
            self.rt.spawn(async move {
                let r = Remote::open(&id, &c.address, &c.fingerprint).await;
                let r = r.map(|remote| {
                    let status = remote.status.clone();
                    remote.close();
                    status
                });
                let mut s = shared.lock().unwrap();
                if let Ok(status) = &r {
                    learn(&mut s, &c.fingerprint, status, &path);
                }
                let l = s.live.entry(c.fingerprint).or_default();
                l.checking = false;
                l.checked = Some(Instant::now());
                l.state = Some(r);
                ctx.request_repaint();
            });
        }
        self.ctx.request_repaint_after(Duration::from_secs(1));
    }

    /// Check again now.
    pub fn refresh(&self) {
        for l in self.get().live.values_mut() {
            l.checked = None;
        }
    }

    pub fn command(&self, c: &Computer, cmd: HostCommand, done: &'static str) {
        let (id, address, fp) = (self.id.clone(), c.address.clone(), c.fingerprint.clone());
        self.act(c, done, async move {
            let mut r = Remote::open(&id, &address, &fp).await?;
            r.command(cmd).await?;
            r.close();
            Ok(())
        });
    }

    pub fn wake(&self, c: &Computer) {
        let addresses = c.wake.clone();
        self.act(c, "Wake signal sent. It can take a minute.", async move { om_remote::wake(&addresses).await });
    }

    fn act(&self, c: &Computer, done: &'static str, job: impl std::future::Future<Output = Result<(), Error>> + Send + 'static) {
        {
            let mut s = self.get();
            let l = s.live.entry(c.fingerprint.clone()).or_default();
            if l.busy {
                return;
            }
            l.busy = true;
            l.said = None;
        }
        let (shared, fp, ctx) = (self.shared.clone(), c.fingerprint.clone(), self.ctx.clone());
        self.rt.spawn(async move {
            let r = job.await;
            let mut s = shared.lock().unwrap();
            let l = s.live.entry(fp).or_default();
            l.busy = false;
            // See how it's doing in a few seconds.
            l.checked = Instant::now().checked_sub(CHECK_EVERY - Duration::from_secs(3));
            if r == Err(Error::NotTrusted) {
                // The state says it all.
                l.state = Some(Err(Error::NotTrusted));
                ctx.request_repaint();
                return;
            }
            l.said = Some(r.map(|()| done.to_string()).map_err(|e| e.to_string()));
            ctx.request_repaint();
        });
    }

    pub fn pair(&self, address: String) {
        self.cancel_pairing();
        let (attempt, name) = {
            let mut s = self.get();
            s.pairing = Some(Pairing::Connecting);
            (s.attempt, s.device_name.clone())
        };
        let (shared, id, path, ctx) = (self.shared.clone(), self.id.clone(), self.path.clone(), self.ctx.clone());
        let task = self.rt.spawn(async move {
            let set = |p: Pairing| {
                let mut s = shared.lock().unwrap();
                if s.attempt == attempt {
                    s.pairing = Some(p);
                    ctx.request_repaint();
                }
            };
            match om_remote::pair(&id, &address, &name, |code| set(Pairing::Waiting(code))).await {
                Ok(p) => {
                    {
                        let mut s = shared.lock().unwrap();
                        s.live.remove(&p.fingerprint);
                        s.computers.retain(|c| c.fingerprint != p.fingerprint);
                        s.computers.push(Computer {
                            name: p.host_name.clone(),
                            address: om_remote::with_default_port(&address),
                            fingerprint: p.fingerprint,
                            wake: Vec::new(),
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
        let name = self.get().device_name.clone();
        crate::viewer::Viewer::open(&self.rt, self.id.clone(), c.clone(), name, self.ctx.clone())
    }

    /// Take a computer off this phone's list. (The computer still trusts the
    /// phone until it's revoked there.)
    pub fn forget(&self, fingerprint: &str) {
        let mut s = self.get();
        s.computers.retain(|c| c.fingerprint != fingerprint);
        s.live.remove(fingerprint);
        save(&s, &self.path);
    }
}

/// Keep the name and wake addresses fresh, for when it's asleep.
fn learn(s: &mut Shared, fingerprint: &str, status: &HostStatus, path: &Path) {
    let Some(c) = s.computers.iter_mut().find(|c| c.fingerprint == fingerprint) else { return };
    let mut new = c.clone();
    new.name = status.host_name.clone();
    if !status.wake.is_empty() {
        new.wake = status.wake.clone();
    }
    if *c != new {
        *c = new;
        save(s, path);
    }
}
