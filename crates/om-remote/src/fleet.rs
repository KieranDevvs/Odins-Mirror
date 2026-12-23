//! How a device's trusted computers are doing, and telling them what to do.
//! The apps draw it; every action here is one they ask "are you sure?" about,
//! in the same words.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use om_friends::route;
use om_net::Identity;
use om_proto::{DisplayMode, HostCommand, HostKind, HostStatus};

use crate::{Error, Remote};

/// How often a computer on screen is checked.
const CHECK_EVERY: Duration = Duration::from_secs(15);
/// And one that takes the identity server to get to, while its menu is open:
/// that's more work for everyone.
const INTRODUCE_EVERY: Duration = Duration::from_secs(20);
/// How long it's worth saying how a command went.
const NEWS: Duration = Duration::from_secs(20);
/// A question can't be answered faster than this, so the second half of a
/// double tap isn't a yes.
const THINK: Duration = Duration::from_millis(500);

/// Something to do to a computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Sleep,
    Lock,
    TurnOff,
    Restart,
    ScreensOff,
    Display(DisplayMode),
}

impl Action {
    /// What its button says.
    pub fn label(self) -> &'static str {
        match self {
            Self::Sleep => "Sleep",
            Self::Lock => "Lock",
            Self::TurnOff => "Turn off",
            Self::Restart => "Restart",
            Self::ScreensOff => "Screens off",
            Self::Display(DisplayMode::PcOnly) => "First only",
            Self::Display(DisplayMode::SecondOnly) => "Second only",
            Self::Display(DisplayMode::Extend) => "Extend",
            Self::Display(DisplayMode::Duplicate) => "Duplicate",
        }
    }

    pub fn question(self, computer: &str) -> String {
        match self {
            Self::Sleep => format!("Put {computer} to sleep?"),
            Self::Lock => format!("Lock {computer}?"),
            Self::TurnOff => format!("Turn off {computer}?"),
            Self::Restart => format!("Restart {computer}?"),
            Self::ScreensOff => format!("Turn off the screens of {computer}?"),
            Self::Display(_) => format!("Switch the displays of {computer} to {}?", self.label()),
        }
    }

    /// What to know before saying yes.
    pub fn warning(self) -> &'static str {
        match self {
            Self::Sleep => "Anyone using it is interrupted, and waking it from here only works on the same network.",
            Self::Lock => "Someone has to sign in there to use it again.",
            Self::TurnOff | Self::Restart => "Programs with unsaved work can hold this up. Forcing closes them and loses that work.",
            Self::ScreensOff => "They come back when someone uses its mouse or keyboard.",
            Self::Display(_) => "A screen in use there may go dark. You can switch back from here.",
        }
    }

    pub fn can_force(self) -> bool {
        matches!(self, Self::TurnOff | Self::Restart)
    }

    fn command(self, force: bool) -> HostCommand {
        match self {
            Self::Sleep => HostCommand::Sleep,
            Self::Lock => HostCommand::Lock,
            Self::TurnOff => HostCommand::Shutdown { force },
            Self::Restart => HostCommand::Restart { force },
            Self::ScreensOff => HostCommand::ScreensOff,
            Self::Display(mode) => HostCommand::Display(mode),
        }
    }

    fn done(self) -> &'static str {
        match self {
            Self::Sleep => "Going to sleep.",
            Self::Lock => "Locked.",
            Self::TurnOff => "Turning off.",
            Self::Restart => "Restarting.",
            Self::ScreensOff => "Screens off.",
            Self::Display(_) => "Displays switched.",
        }
    }
}

/// An action waiting for "yes, really".
#[derive(Debug, Clone, Copy)]
pub struct Ask {
    pub action: Action,
    pub force: bool,
    /// It's to a phone.
    pub phone: bool,
    since: Instant,
}

impl Ask {
    pub fn new(action: Action) -> Self {
        Self { action, force: false, phone: false, since: Instant::now() }
    }

    /// What to know before saying yes.
    pub fn warning(&self) -> &'static str {
        if self.phone {
            // Locking is all that can be done to one.
            return "Android may stop sharing when the phone locks. Someone then has to share it again there.";
        }
        if self.force {
            return "Its programs are closed at once, and unsaved work is lost.";
        }
        self.action.warning()
    }

    /// It's been on screen long enough to be answered.
    pub fn ready(&self) -> bool {
        self.since.elapsed() >= THINK
    }
}

/// A computer to talk to, and the ways there are to get to it.
#[derive(Debug, Clone, Default)]
pub struct Target {
    pub address: Option<String>,
    /// Its own, so nobody else is talked to. A friend's computer may not have
    /// been met yet: then the identity server says who it is.
    pub fingerprint: Option<String>,
    /// Through an account, a friend's or our own, while it's shared there.
    pub through: Option<route::To>,
}

impl Target {
    /// Tells it from others.
    pub fn key(&self) -> String {
        match (&self.fingerprint, &self.through, &self.address) {
            (Some(f), ..) => f.clone(),
            (_, Some(t), _) => format!("{}#{}", t.friend, t.machine.unwrap_or_default()),
            (_, _, address) => address.clone().unwrap_or_default().to_lowercase(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Live {
    /// The last answer; None until the first.
    pub state: Option<Result<HostStatus, Error>>,
    /// That came through the identity server: its address doesn't work from
    /// here, or isn't known.
    pub through: bool,
    checked: Option<Instant>,
    /// The same, through the identity server.
    introduced: Option<Instant>,
    checking: bool,
    /// The identity server is being asked for the way.
    pub finding: bool,
    /// A command on its way.
    pub busy: bool,
    /// How the last command went.
    pub said: Option<Result<String, String>>,
    said_at: Option<Instant>,
}

impl Live {
    /// Whether it's time to check on `c`, and if so whether through the
    /// identity server. `closely`: that's worth doing now.
    fn due(&self, c: &Target, closely: bool) -> Option<bool> {
        if self.checking || self.busy {
            return None;
        }
        let long_ago = |at: Option<Instant>, every| at.is_none_or(|t| t.elapsed() > every);
        let address_fails = c.address.is_none() || self.through || matches!(&self.state, Some(Err(e)) if *e != Error::NotTrusted);
        if closely && c.through.is_some() && address_fails && long_ago(self.introduced, INTRODUCE_EVERY) {
            return Some(true);
        }
        (c.address.is_some() && long_ago(self.checked, CHECK_EVERY)).then_some(false)
    }

    /// How the last command went, while that's news.
    pub fn news(&self) -> Option<&Result<String, String>> {
        self.said.as_ref().filter(|_| self.said_at.is_some_and(|t| t.elapsed() < NEWS))
    }

    /// Its state in a word or two.
    pub fn label(&self) -> &'static str {
        match &self.state {
            None => "Checking",
            Some(Ok(_)) => "On",
            Some(Err(Error::Unreachable)) => "No reply",
            Some(Err(Error::NotTrusted)) => "Not trusted",
            Some(Err(Error::WrongHost)) => "Wrong computer",
            Some(Err(Error::Other(_))) => "Problem",
        }
    }
}

/// "2 displays on, 1 person watching"
pub fn describe(s: &HostStatus) -> String {
    let count = |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    let what = match s.kind {
        HostKind::Computer => count(s.monitors.len(), "display on", "displays on"),
        HostKind::Phone => "Phone".into(),
    };
    format!("{what}, {}", count(s.viewers as usize, "person watching", "people watching"))
}

/// Checks computers and sends them commands in the background.
#[derive(Clone)]
pub struct Fleet {
    id: Arc<Identity>,
    rt: tokio::runtime::Handle,
    /// By fingerprint.
    live: Arc<Mutex<HashMap<String, Live>>>,
    /// Called when something changed.
    changed: Arc<dyn Fn() + Send + Sync>,
}

impl Fleet {
    pub fn new(id: Arc<Identity>, rt: tokio::runtime::Handle, changed: impl Fn() + Send + Sync + 'static) -> Self {
        Self { id, rt, live: Default::default(), changed: Arc::new(changed) }
    }

    /// By its [`Target::key`].
    pub fn get(&self, key: &str) -> Live {
        self.live.lock().unwrap().get(key).cloned().unwrap_or_default()
    }

    /// Check it at its address, unless that was done a moment ago. Call this
    /// while it's on screen, about once a second.
    pub fn keep_checking(&self, c: &Target) {
        self.check(c, false);
    }

    /// The same, but through the identity server where the address won't do.
    /// Call this while what can be done to it is on screen.
    pub fn look(&self, c: &Target) {
        self.check(c, true);
    }

    fn check(&self, c: &Target, closely: bool) {
        let server = {
            let mut live = self.live.lock().unwrap();
            let l = live.entry(c.key()).or_default();
            let Some(server) = l.due(c, closely) else { return };
            l.checking = true;
            l.finding = server;
            server
        };
        let (me, c) = (self.clone(), c.clone());
        self.rt.spawn(async move {
            let r = Remote::open(&me.id, &c, !server, server).await;
            let r = r.map(|remote| {
                let status = remote.status.clone();
                remote.close();
                status
            });
            me.update(&c.key(), |l| {
                (l.checking, l.finding) = (false, false);
                *(if server { &mut l.introduced } else { &mut l.checked }) = Some(Instant::now());
                if !server && l.through && c.through.is_some() && r.is_err() {
                    return; // The address still doesn't work. It was reached another way.
                }
                l.through = server;
                if r == Err(Error::NotTrusted) {
                    // What went well before is beside the point now.
                    l.said = None;
                }
                l.state = Some(r);
            });
        });
    }

    fn update(&self, key: &str, f: impl FnOnce(&mut Live)) {
        f(self.live.lock().unwrap().entry(key.into()).or_default());
        (self.changed)();
    }

    /// Check them all again now, and stop showing how old commands went.
    pub fn refresh(&self) {
        for l in self.live.lock().unwrap().values_mut() {
            (l.checked, l.introduced) = (None, None);
            l.said = None;
        }
    }

    pub fn forget(&self, key: &str) {
        self.live.lock().unwrap().remove(key);
    }

    /// `c`, without an address that's known not to work from here.
    pub fn shortcut(&self, c: &Target) -> Target {
        let mut c = c.clone();
        if c.through.is_some() && self.get(&c.key()).through {
            c.address = None;
        }
        c
    }

    /// It said yes to trusting this device.
    pub fn trusted(&self, key: &str) {
        self.update(key, |l| {
            // (Not how it was reached: its address may still not work.)
            *l = Live { through: l.through, ..Default::default() };
            l.said_at = Some(Instant::now());
            l.said = Some(Ok("It trusts this device now.".into()));
        });
    }

    /// Do what was asked, now that the answer was yes.
    pub fn send(&self, c: &Target, ask: Ask) {
        let (id, to, cmd) = (self.id.clone(), c.clone(), ask.action.command(ask.force));
        let by_address = !self.get(&c.key()).through;
        self.act(c, ask.action.done(), async move {
            let mut r = Remote::open(&id, &to, by_address, true).await?;
            r.command(cmd).await?;
            r.close();
            Ok(())
        });
    }

    pub fn wake(&self, c: &Target, adapters: Vec<[u8; 6]>) {
        self.act(c, "Wake signal sent. It can take a minute.", async move { crate::wake(&adapters).await });
    }

    fn act(&self, c: &Target, done: &'static str, job: impl std::future::Future<Output = Result<(), Error>> + Send + 'static) {
        {
            let mut live = self.live.lock().unwrap();
            let l = live.entry(c.key()).or_default();
            if l.busy {
                return;
            }
            l.busy = true;
            l.said = None;
        }
        let (me, key) = (self.clone(), c.key());
        self.rt.spawn(async move {
            let r = job.await;
            me.update(&key, |l| {
                l.busy = false;
                // See how it's doing in a few seconds.
                l.checked = Instant::now().checked_sub(CHECK_EVERY - Duration::from_secs(3));
                l.introduced = Instant::now().checked_sub(INTRODUCE_EVERY - Duration::from_secs(3));
                if r == Err(Error::NotTrusted) {
                    // The state says it all.
                    l.state = Some(Err(Error::NotTrusted));
                } else {
                    l.said_at = Some(Instant::now());
                    l.said = Some(r.map(|()| done.to_string()).map_err(|e| e.to_string()));
                }
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_double_tap_is_no_answer() {
        let mut a = Ask::new(Action::Sleep);
        assert!(!a.ready() && !a.force);
        a.since = Instant::now() - THINK;
        assert!(a.ready());
    }

    #[test]
    fn the_server_is_only_asked_when_it_takes_that() {
        let through = Some(route::To { server: String::new(), token: String::new(), friend: "alex".into(), machine: Some(7), name: "PC".into() });
        let friends = Target { through: through.clone(), ..Default::default() };
        let both = Target { address: Some("a:1".into()), fingerprint: Some("F".into()), through };
        let direct = Target { through: None, ..both.clone() };
        assert_eq!((friends.key().as_str(), both.key().as_str()), ("alex#7", "F"));
        let mut l = Live::default();
        // Not for being in a list, only for its menu.
        assert_eq!((l.due(&friends, false), l.due(&friends, true)), (None, Some(true)));
        // The address comes first.
        assert_eq!((l.due(&both, true), l.due(&direct, true)), (Some(false), Some(false)));
        l.checked = Some(Instant::now());
        l.state = Some(Err(Error::NotTrusted));
        assert_eq!(l.due(&both, true), None, "it answered");
        l.state = Some(Err(Error::Unreachable));
        assert_eq!((l.due(&both, false), l.due(&both, true), l.due(&direct, true)), (None, Some(true), None));
        l.introduced = Some(Instant::now());
        assert_eq!(l.due(&both, true), None, "not all the time");
    }

    #[test]
    fn only_turning_off_can_be_forced() {
        assert_eq!(Action::TurnOff.command(true), HostCommand::Shutdown { force: true });
        assert_eq!(Action::Restart.command(false), HostCommand::Restart { force: false });
        assert!(Action::TurnOff.can_force() && Action::Restart.can_force());
        assert!(!Action::Sleep.can_force() && !Action::Display(DisplayMode::Extend).can_force());
    }
}
