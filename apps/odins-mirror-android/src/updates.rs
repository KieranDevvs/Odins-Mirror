//! Updating from GitHub Releases, as the desktop app does: says when there's a
//! newer version, and on "Update" downloads it, checks it against the SHA-256
//! published next to it and hands it to Android, which installs it if it's
//! signed with this app's key. (java/.../Updated.java is that part.)

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use om_remote::releases::{self, Release, Version, CHECK_EVERY};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::phone::{self, Do};

/// The phone app's file in a release.
const ASSET: &str = "Odins-Mirror-Android.apk";

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Idle,
    Checking,
    Latest,
    Available(Release),
    /// Android has to be told that this app may install one.
    Permission(Release),
    Downloading(Release),
    /// Android has it, and may be asking. It ends the app to install it.
    Installing(Release),
    /// It didn't work out.
    NotInstalled(Release, String),
    Failed(String),
}

impl State {
    fn busy(&self) -> bool {
        matches!(self, State::Downloading(_) | State::Installing(_))
    }
}

/// What Android says became of an install: its number and words.
static OUTCOME: LazyLock<watch::Sender<Option<(i32, String)>>> = LazyLock::new(|| watch::channel(None).0);
/// Android's number for "someone said no".
const ABORTED: i32 = 3;

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn installed(status: i32, why: String) {
    OUTCOME.send_replace(Some((status, why)));
}

#[derive(Clone)]
struct Shown {
    state: Arc<Mutex<State>>,
    changed: Arc<dyn Fn() + Send + Sync>,
}

impl Shown {
    fn set(&self, s: State) {
        *self.state.lock().unwrap() = s;
        (self.changed)();
    }
}

pub struct Updates {
    rt: tokio::runtime::Handle,
    shown: Shown,
    /// Per mille of the download.
    progress: Arc<AtomicU32>,
    /// Look by itself; and how often someone asked for a look.
    ask: watch::Sender<(bool, u32)>,
    /// "Later": not offered on the list again until the app starts anew.
    later: Mutex<Option<Version>>,
}

impl Updates {
    pub fn start(rt: &tokio::runtime::Handle, auto: bool, changed: impl Fn() + Send + Sync + 'static) -> Self {
        let shown = Shown { state: Arc::new(Mutex::new(State::Idle)), changed: Arc::new(changed) };
        let (ask, mut asked) = watch::channel((auto, 0));
        let st = shown.clone();
        rt.spawn(async move {
            let (mut next, mut done) = (Instant::now() + Duration::from_secs(10), 0);
            loop {
                let (auto, now) = *asked.borrow_and_update();
                if now == done {
                    tokio::select! {
                        _ = tokio::time::sleep_until(next), if auto => {}
                        r = asked.changed() => match r {
                            Ok(()) => continue,
                            Err(_) => return,
                        },
                    }
                }
                done = now;
                next = Instant::now() + CHECK_EVERY;
                if st.state.lock().unwrap().busy() {
                    continue;
                }
                st.set(State::Checking);
                let found = match tokio::task::spawn_blocking(|| releases::newer(ASSET)).await {
                    // Without its checksum it's still being put together.
                    Ok(Ok(Some(r))) if r.sha_url.is_some() => State::Available(r),
                    Ok(Ok(_)) => State::Latest,
                    Ok(Err(e)) => {
                        tracing::info!("update check: {e:#}");
                        State::Failed("Couldn't check for updates. Is the phone online?".into())
                    }
                    Err(_) => return,
                };
                st.set(found);
            }
        });
        Self { rt: rt.clone(), shown, progress: Arc::default(), ask, later: Mutex::new(None) }
    }

    pub fn state(&self) -> State {
        self.shown.state.lock().unwrap().clone()
    }

    /// How much of it is here, 0..1.
    pub fn progress(&self) -> f32 {
        self.progress.load(Ordering::Relaxed) as f32 / 1000.0
    }

    pub fn set_auto(&self, on: bool) {
        self.ask.send_modify(|a| a.0 = on);
    }

    pub fn check_now(&self) {
        *self.later.lock().unwrap() = None;
        self.ask.send_modify(|a| a.1 += 1);
    }

    /// To tell about without being asked.
    pub fn news(&self) -> Option<State> {
        let later = self.later.lock().unwrap();
        match self.state() {
            State::Available(r) if later.as_ref() == Some(&r.version) => None,
            State::Idle | State::Checking | State::Latest | State::Failed(_) => None,
            s => Some(s),
        }
    }

    pub fn later(&self, r: &Release) {
        *self.later.lock().unwrap() = Some(r.version.clone());
        self.shown.set(State::Available(r.clone()));
    }

    /// Go on by itself once Android's setting has been changed. For while the
    /// app is on screen: Android may have a question.
    pub fn go_on(&self) {
        if let State::Permission(r) = self.state() {
            if !phone::call(Do::MayInstall { ask: false }).is_empty() {
                self.install(r);
            }
        }
    }

    /// Get it and have Android install it.
    pub fn install(&self, r: Release) {
        if self.state().busy() {
            return;
        }
        if phone::call(Do::MayInstall { ask: true }).is_empty() {
            return self.shown.set(State::Permission(r));
        }
        // Its notification is how to open it again afterwards.
        phone::call(Do::Notify { ask: true });
        self.progress.store(0, Ordering::Relaxed);
        self.shown.set(State::Downloading(r.clone()));
        let (shown, progress) = (self.shown.clone(), self.progress.clone());
        self.rt.spawn(async move {
            let to = PathBuf::from(phone::call(Do::Cache)).join("update.apk");
            let (rel, file, count) = (r.clone(), to.clone(), progress.clone());
            let got = tokio::task::spawn_blocking(move || releases::download(&rel, &file, &count));
            tokio::pin!(got);
            let got = loop {
                tokio::select! {
                    g = &mut got => break g,
                    _ = tokio::time::sleep(Duration::from_millis(200)) => (shown.changed)(),
                }
            };
            let failed = |why: String| {
                tracing::warn!("update to {}: {why}", r.version);
                let _ = std::fs::remove_file(&to);
                shown.set(State::NotInstalled(r.clone(), why));
            };
            match got {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return failed(format!("{e:#}")),
                Err(e) => return failed(e.to_string()),
            }
            // Installing takes that question away.
            for _ in 0..240 {
                if phone::call(Do::Notify { ask: false }).is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            let mut outcome = OUTCOME.subscribe();
            outcome.borrow_and_update();
            shown.set(State::Installing(r.clone()));
            let path = to.to_string_lossy().into_owned();
            let started = tokio::task::spawn_blocking(move || phone::call(Do::Install(&path))).await;
            if started.is_ok_and(|s| s.is_empty()) {
                return failed("Android didn't take it".into());
            }
            // If it works, this app is gone before there's an answer.
            if outcome.changed().await.is_err() {
                return;
            }
            let said = outcome.borrow_and_update().clone();
            match said {
                Some((0, _)) => {}
                Some((ABORTED, _)) => {
                    let _ = std::fs::remove_file(&to);
                    shown.set(State::Available(r.clone()));
                }
                Some((n, why)) if why.is_empty() => failed(format!("Android says no (error {n})")),
                Some((_, why)) if why.contains("UPDATE_INCOMPATIBLE") => failed("it isn't signed with this app's key".into()),
                Some((_, why)) => failed(why),
                None => {}
            }
        });
    }
}
