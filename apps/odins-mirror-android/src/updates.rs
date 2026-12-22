//! Says when there's a newer version of the app. Android installs apps, so
//! this only opens the page to get it from.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use om_remote::releases::{self, Release, Version, CHECK_EVERY};
use tokio::sync::watch;
use tokio::time::Instant;

/// The phone app's file in a release.
const ASSET: &str = "Odins-Mirror-Android.apk";

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Idle,
    Checking,
    Latest,
    Available(Release),
    Failed(String),
}

pub struct Updates {
    state: Arc<Mutex<State>>,
    /// Look by itself; and how often someone asked for a look.
    ask: watch::Sender<(bool, u32)>,
    /// "Later": not offered on the list again until the app starts anew.
    later: Mutex<Option<Version>>,
}

impl Updates {
    pub fn start(rt: &tokio::runtime::Handle, auto: bool, changed: impl Fn() + Send + Sync + 'static) -> Self {
        let state = Arc::new(Mutex::new(State::Idle));
        let (ask, mut asked) = watch::channel((auto, 0));
        let st = state.clone();
        rt.spawn(async move {
            let set = |s| {
                *st.lock().unwrap() = s;
                changed();
            };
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
                set(State::Checking);
                set(match tokio::task::spawn_blocking(|| releases::newer(ASSET)).await {
                    Ok(Ok(Some(r))) => State::Available(r),
                    Ok(Ok(None)) => State::Latest,
                    Ok(Err(e)) => {
                        tracing::info!("update check: {e:#}");
                        State::Failed("Couldn't check for updates. Is the phone online?".into())
                    }
                    Err(_) => return,
                });
            }
        });
        Self { state, ask, later: Mutex::new(None) }
    }

    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    pub fn set_auto(&self, on: bool) {
        self.ask.send_modify(|a| a.0 = on);
    }

    pub fn check_now(&self) {
        *self.later.lock().unwrap() = None;
        self.ask.send_modify(|a| a.1 += 1);
    }

    /// To tell about without being asked.
    pub fn news(&self) -> Option<Release> {
        match self.state() {
            State::Available(r) if self.later.lock().unwrap().as_ref() != Some(&r.version) => Some(r),
            _ => None,
        }
    }

    pub fn later(&self, r: &Release) {
        *self.later.lock().unwrap() = Some(r.version.clone());
    }
}
