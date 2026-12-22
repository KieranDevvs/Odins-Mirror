//! Viewers launched from the app window.
//!
//! winit allows one event loop per process and the viewer needs its own
//! (wgpu window, 120 fps redraw), so each viewer runs as a child process of
//! this same executable: `odins-mirror connect <host> --status-pipe`. Secrets
//! (a friend sign-in token) go through the environment, never the command line;
//! the child reports its status on stdout (see `client::report`). A viewer
//! crashing can't take hosting down with it.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const DEFAULT_PORT: u16 = 47800;

// ---------------------------------------------------------------- saved hosts

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ClientConfig {
    /// Name shown to hosts.
    pub name: String,
    /// Most recent first.
    pub recent: Vec<RecentHost>,
    /// Identity server sign-in, if any (optional: direct connections don't need it).
    pub account: Option<crate::account::SavedAccount>,
    /// Viewers show frames the moment they arrive (lowest latency, may tear).
    pub allow_tearing: bool,
    /// Keep the Windows key, Alt+Tab... on this PC (normally they go to the host).
    pub keep_system_keys: bool,
    /// Viewers space frames evenly (smooth frame pacing).
    pub smooth_video: bool,
    /// Don't remember how each computer's viewer was left (mute, volume...).
    pub no_remember: bool,
    /// Don't look for new versions automatically.
    pub no_update_check: bool,
    /// Closing the window quits, instead of carrying on in the tray.
    pub no_tray: bool,
}

impl ClientConfig {
    /// How viewer windows opened now should behave.
    pub fn prefs(&self) -> ViewerPrefs {
        ViewerPrefs { allow_tearing: self.allow_tearing, keep_system_keys: self.keep_system_keys, smooth_video: self.smooth_video, no_remember: self.no_remember }
    }
}

/// Viewer-window options from the app's settings.
#[derive(Debug, Clone, Copy, Default)]
pub struct ViewerPrefs {
    pub allow_tearing: bool,
    pub keep_system_keys: bool,
    pub smooth_video: bool,
    pub no_remember: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct RecentHost {
    pub address: String,
    pub host_name: String,
    /// Remembered after the first successful connection and required from
    /// then on, so a different machine can't impersonate this host.
    pub fingerprint: Option<String>,
    /// Its network adapters, to wake it with (known once it trusts this PC).
    pub wake: Vec<[u8; 6]>,
    /// It's a phone, which can do less (known once it trusts this PC).
    pub phone: bool,
    /// What you call it (empty: what it calls itself).
    pub label: String,
    /// The friend's shared computer that turned out to be this same one.
    pub via: Option<Via>,
}

/// A friend's computer by name: the identity server's number for it changes
/// every time it reconnects.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Via {
    pub friend: String,
    pub name: String,
}

impl RecentHost {
    pub fn title(&self) -> &str {
        [&self.label, &self.host_name].into_iter().find(|s| !s.trim().is_empty()).unwrap_or(&self.address)
    }
}

/// More than anyone's list needs, few enough to check on.
const MAX_SAVED: usize = 50;

impl ClientConfig {
    /// A friend's computer was reached and proved to have this fingerprint:
    /// if one saved by address has the same, they're one. True if that's new.
    pub fn same_computer(&mut self, fingerprint: &str, via: Via) -> bool {
        let Some(r) = self.recent.iter_mut().find(|r| r.fingerprint.as_deref() == Some(fingerprint)) else { return false };
        let new = r.via.as_ref() != Some(&via);
        r.via = Some(via);
        new
    }

    pub fn load(path: &Path) -> Self {
        let mut c: Self = std::fs::read_to_string(path).ok().and_then(|s| toml::from_str(&s).ok()).unwrap_or_default();
        if c.name.trim().is_empty() {
            c.name = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "viewer".into());
        }
        c
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::write(path, toml::to_string_pretty(self)?)?;
        Ok(())
    }

    pub fn find(&self, address: &str) -> Option<&RecentHost> {
        self.recent.iter().find(|r| r.address.eq_ignore_ascii_case(address))
    }

    /// Record a successful connection (moves it to the top).
    pub fn remember(&mut self, address: &str, host_name: &str, fingerprint: &str) {
        let mut entry = self.recent.iter().position(|r| r.address.eq_ignore_ascii_case(address)).map(|i| self.recent.remove(i)).unwrap_or_default();
        entry.address = address.to_string();
        entry.host_name = host_name.to_string();
        if entry.fingerprint.is_none() && !fingerprint.is_empty() {
            entry.fingerprint = Some(fingerprint.to_string());
        }
        self.recent.insert(0, entry);
        self.recent.truncate(MAX_SAVED);
    }

    pub fn forget(&mut self, address: &str) {
        self.recent.retain(|r| !r.address.eq_ignore_ascii_case(address));
    }

    pub fn forget_fingerprint(&mut self, address: &str) {
        if let Some(r) = self.recent.iter_mut().find(|r| r.address.eq_ignore_ascii_case(address)) {
            r.fingerprint = None;
        }
    }
}

/// "pc.local" -> "pc.local:47800"; leaves an explicit port (or IPv6 [..]:port) alone.
pub fn with_default_port(address: &str) -> String {
    with_port(address, DEFAULT_PORT)
}

/// Add `port` unless `address` already has one.
pub fn with_port(address: &str, port: u16) -> String {
    let a = address.trim();
    let has_port = match a.rfind(':') {
        Some(i) if a.starts_with('[') => a[..i].ends_with(']'),
        Some(i) => a[..i].find(':').is_none() && a[i + 1..].parse::<u16>().is_ok(),
        None => false,
    };
    if has_port || a.is_empty() {
        a.to_string()
    } else if a.contains(':') && !a.starts_with('[') {
        format!("[{a}]:{port}") // bare IPv6
    } else {
        format!("{a}:{port}")
    }
}

// ---------------------------------------------------------------- sessions

#[derive(Debug, Clone, PartialEq)]
pub enum SessionStatus {
    Connecting,
    /// The host is asking its user to allow this connection.
    /// For the host's yes; the code both screens show meanwhile.
    Waiting(String),
    Connected { host_name: String, fingerprint: String },
    Closed(String),
}

impl SessionStatus {
    pub fn is_open(&self) -> bool {
        !matches!(self, SessionStatus::Closed(_))
    }
}

/// Where a viewer connects.
#[derive(Clone)]
pub enum Target {
    /// An address; the person at the host decides whether to let us in.
    Direct { address: String, pin: Option<String> },
    /// A friend's machine, found through the identity server.
    Friend { account: crate::account::SavedAccount, friend: String, machine: u64, machine_name: String },
}

pub struct ViewerSession {
    pub id: u64,
    /// Shown in the list (the address, or "friend · machine").
    pub address: String,
    pub target: Target,
    pub status: Arc<Mutex<SessionStatus>>,
    /// Filled in by the launch thread once the process has started.
    child: Arc<Mutex<Option<Child>>>,
    closed: Arc<AtomicBool>,
}

impl ViewerSession {
    /// Returns at once (status "connecting"); the process is started and
    /// watched on a background thread, so the UI never waits on it.
    pub fn launch(id: u64, target: Target, name: &str, prefs: ViewerPrefs) -> Self {
        let status = Arc::new(Mutex::new(SessionStatus::Connecting));
        let child: Arc<Mutex<Option<Child>>> = Arc::default();
        let closed = Arc::new(AtomicBool::new(false));
        let (st, ch, cl) = (status.clone(), child.clone(), closed.clone());
        let address = match &target {
            Target::Direct { address, .. } => address.clone(),
            Target::Friend { friend, machine_name, .. } => format!("{friend} - {machine_name}"),
        };
        let (t, name) = (target.clone(), name.to_string());
        let spawned = std::thread::Builder::new().name(format!("om-viewer-{id}")).spawn(move || {
            let mut c = match spawn_viewer(&t, &name, prefs) {
                Ok(c) => c,
                Err(e) => {
                    *st.lock().unwrap() = SessionStatus::Closed(format!("{e:#}"));
                    return;
                }
            };
            let stdout = c.stdout.take();
            *ch.lock().unwrap() = Some(c);
            // Closed while it was starting: don't leave it running.
            if cl.load(Ordering::Relaxed) {
                if let Some(c) = ch.lock().unwrap().as_mut() {
                    let _ = c.kill();
                }
                return;
            }
            if let Some(out) = stdout {
                for line in BufReader::new(out).lines() {
                    let Ok(line) = line else { break };
                    if let Some(s) = parse_status(&line) {
                        *st.lock().unwrap() = s;
                    }
                }
            }
            // Pipe closed: the viewer exited. Keep its reason if it gave one.
            let mut s = st.lock().unwrap();
            if s.is_open() {
                *s = SessionStatus::Closed("viewer exited".into());
            }
        });
        if let Err(e) = spawned {
            *status.lock().unwrap() = SessionStatus::Closed(format!("start viewer: {e}"));
        }
        Self { id, address, target, status, child, closed }
    }

    pub fn is_friend(&self) -> bool {
        matches!(self.target, Target::Friend { .. })
    }

    /// Bring its window to the front.
    pub fn show(&self) {
        #[cfg(windows)]
        if let Some(c) = self.child.lock().unwrap().as_ref() {
            if crate::automation::off_screen().is_none() {
                crate::window_shape::bring_to_front(c.id());
            }
        }
    }

    pub fn status(&self) -> SessionStatus {
        self.status.lock().unwrap().clone()
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        if let Some(c) = self.child.lock().unwrap().as_mut() {
            let _ = c.kill();
        }
        let mut st = self.status.lock().unwrap();
        if st.is_open() {
            *st = SessionStatus::Closed("disconnected".into());
        }
    }
}

impl Drop for ViewerSession {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Relaxed);
        if let Some(mut c) = self.child.lock().unwrap().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn spawn_viewer(target: &Target, name: &str, prefs: ViewerPrefs) -> Result<Child> {
    let exe = std::env::current_exe().context("find own executable")?;
    let mut cmd = Command::new(exe);
    cmd.arg("connect");
    // Secrets go in the environment, never on the command line.
    match target {
        Target::Direct { address, pin } => {
            cmd.arg(address);
            if let Some(fp) = pin {
                cmd.args(["--fingerprint", fp]);
            }
        }
        Target::Friend { account, friend, machine, .. } => {
            cmd.args(["--friend", friend, "--machine", &machine.to_string(), "--identity", &account.server])
                .env("ODINS_MIRROR_TOKEN", &account.token);
        }
    }
    if prefs.allow_tearing {
        cmd.arg("--allow-tearing");
    }
    if prefs.keep_system_keys {
        cmd.arg("--keep-system-keys");
    }
    if prefs.smooth_video {
        cmd.arg("--smooth-video");
    }
    if prefs.no_remember {
        cmd.arg("--no-remember");
    }
    cmd.args(["--status-pipe", "--name", name]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    cmd.spawn().context("start viewer")
}
pub fn parse_status(line: &str) -> Option<SessionStatus> {
    let rest = line.strip_prefix("@status ")?;
    if let Some(code) = rest.strip_prefix("waiting ") {
        return Some(SessionStatus::Waiting(code.to_string()));
    }
    if let Some(r) = rest.strip_prefix("connected ") {
        let (fp, host) = r.split_once(' ').unwrap_or((r, ""));
        return Some(SessionStatus::Connected { host_name: host.to_string(), fingerprint: fp.to_string() });
    }
    rest.strip_prefix("closed ").map(|r| SessionStatus::Closed(r.to_string()))
}

/// The viewer refused the host because its identity changed.
pub fn is_fingerprint_mismatch(reason: &str) -> bool {
    reason.contains("does not match pinned fingerprint")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_port() {
        assert_eq!(with_default_port("pc.local"), "pc.local:47800");
        assert_eq!(with_default_port("10.0.0.5:9000"), "10.0.0.5:9000");
        assert_eq!(with_default_port("[::1]:9000"), "[::1]:9000");
        assert_eq!(with_default_port("fe80::1"), "[fe80::1]:47800");
        assert_eq!(with_default_port(" host "), "host:47800");
    }

    #[test]
    fn status_lines() {
        assert_eq!(
            parse_status("@status connected AA:BB My PC"),
            Some(SessionStatus::Connected { host_name: "My PC".into(), fingerprint: "AA:BB".into() })
        );
        assert_eq!(parse_status("@status closed the host declined"), Some(SessionStatus::Closed("the host declined".into())));
        assert_eq!(parse_status("random log line"), None);
        assert_eq!(parse_status("@status waiting ABCD-2345"), Some(SessionStatus::Waiting("ABCD-2345".into())));
    }

    #[test]
    fn names_and_the_same_computer_twice() {
        let mut c = ClientConfig::default();
        c.remember("a:1", "A", "FP1");
        assert_eq!(c.recent[0].title(), "A");
        c.recent[0].label = "Desk".into();
        let via = Via { friend: "alex".into(), name: "ALEX-PC".into() };
        assert!(!c.same_computer("FP2", via.clone()), "a different one");
        assert!(c.same_computer("FP1", via.clone()) && !c.same_computer("FP1", via.clone()));
        // Both survive connecting again, and being saved.
        c.remember("a:1", "A2", "FP1");
        let c: ClientConfig = toml::from_str(&toml::to_string_pretty(&c).unwrap()).unwrap();
        assert_eq!((c.recent[0].title(), c.recent[0].via.as_ref()), ("Desk", Some(&via)));
    }

    #[test]
    fn remember_pins_first_fingerprint_only() {
        let mut c = ClientConfig::default();
        c.remember("a:1", "A", "FP1");
        c.remember("b:1", "B", "FP2");
        c.remember("a:1", "A", "FP-OTHER");
        assert_eq!(c.recent[0].address, "a:1");
        assert_eq!(c.recent[0].fingerprint.as_deref(), Some("FP1"));
        c.forget_fingerprint("a:1");
        assert_eq!(c.recent[0].fingerprint, None);
    }
}
