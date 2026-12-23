//! Signing in to an identity server (optional: direct connections with an
//! address and password never need it).
//!
//! The server is reached over a WebSocket (`wss://<server>/v1`), so it can sit
//! behind an HTTPS proxy such as Cloudflare. [`Account`] keeps one connection
//! open while signed in: without it, a device behind a home router couldn't hear
//! that a friend is connecting until it next asked. Everything goes over that
//! one: the friend list, and what this device shares (see `presence`). It's
//! silent unless something happens. Connecting to a friend opens another for a
//! moment (see `route`).

use std::future::Future;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{bail, Context, Result};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use om_proto::identity::{Friend, FriendList, HostAd, IdEvent, IdRequest, Machine, MyDevice, DEFAULT_ID_PORT, ID_PATH};
use serde::{Deserialize, Serialize};
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

use crate::presence::Shared;

/// What's remembered between runs (in client.toml).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SavedAccount {
    /// "id.example.com" (wss, port 443), or a full ws:// / wss:// URL.
    pub server: String,
    pub username: String,
    /// Lets the app sign in again without the password. Revoked on sign-out.
    pub token: String,
    /// Unused since the server moved behind HTTPS (its certificate is checked
    /// the normal way); kept so older settings files still load.
    #[serde(skip_serializing)]
    pub server_fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub enum Phase {
    #[default]
    SignedOut,
    SigningIn,
    Online,
    /// Signed in, but the server can't be reached right now; retrying.
    Reconnecting(String),
}

#[derive(Debug, Clone, Default)]
pub struct AccountState {
    pub phase: Phase,
    /// Since when there's been no connection, so the lists may be out of date.
    pub lost: Option<Instant>,
    /// The friends are known, if only from before.
    pub listed: bool,
    pub friends: FriendList,
    /// This account's other devices that are online.
    pub mine: Vec<MyDevice>,
    /// The server can't tell an account's devices about each other yet.
    pub old_server: bool,
    /// The last error or message from the server, shown until the next action.
    pub notice: Option<String>,
    /// Whether the account has a recovery code (`None`: not known, or the
    /// server is too old for them).
    pub has_recovery: Option<bool>,
    /// A new recovery code, to keep.
    pub code: Option<String>,
    /// Changing the password, or making or confirming a code.
    pub busy: bool,
    /// How that went.
    pub done: Option<Result<&'static str, String>>,
}

/// What to say then.
pub const OUT_OF_DATE: &str = "Can't reach the identity server, so this may be out of date. Trying again.";

impl SavedAccount {
    /// The way to one of `friend`'s devices, or (our own name) our own.
    pub fn to(&self, friend: &str, machine: &Machine) -> crate::route::To {
        crate::route::To { server: self.server.clone(), token: self.token.clone(), friend: friend.into(), machine: Some(machine.id), name: machine.name.clone() }
    }

    /// What `device` calls itself there: friends are told whose it is.
    pub fn name_for(&self, friend: &str, device: &str) -> String {
        if self.username == friend { device.into() } else { format!("{} ({device})", self.username) }
    }
}

impl AccountState {
    /// Worth mentioning: getting the connection back normally takes a moment.
    pub fn out_of_date(&self) -> bool {
        self.lost.is_some_and(|t| t.elapsed() > Duration::from_secs(3))
    }

    /// What to say in place of an empty friend list.
    pub fn no_friends(&self) -> &'static str {
        match (self.listed, self.out_of_date()) {
            (true, _) => "No friends yet. Add someone by their username, above.",
            (false, true) => "Your friends will show here once the identity server can be reached.",
            (false, false) => "Looking up your friends...",
        }
    }

    /// Everyone whose devices can be reached: the friends, and `me` for the
    /// account's own.
    pub fn everyone(&self, me: &str) -> FriendList {
        let machines: Vec<Machine> = self
            .mine
            .iter()
            .filter_map(|d| d.shared.as_ref().map(|s| Machine { id: s.machine, name: d.name.clone(), accepts_friends: true }))
            .collect();
        let mut list = self.friends.clone();
        if !machines.is_empty() {
            list.friends.push(Friend { username: me.into(), online: true, machines });
        }
        list
    }

    /// The one of the account's devices with this key, while it's shared.
    pub fn mine_with(&self, fingerprint: &str) -> Option<Machine> {
        let d = self.mine.iter().find(|d| d.shared.as_ref().is_some_and(|s| s.fingerprint == fingerprint))?;
        Some(Machine { id: d.shared.as_ref()?.machine, name: d.name.clone(), accepts_friends: true })
    }

    /// It's on and signed in, but nobody can connect to it.
    pub fn resting(&self, name: &str) -> bool {
        self.mine.iter().any(|d| d.name == name && d.shared.is_none())
    }
}

pub enum Cmd {
    SignIn { server: String, username: String, password: String, register: bool },
    SignOut,
    AddFriend(String),
    RemoveFriend(String),
    /// Set a new password with a recovery code, or one from whoever runs the server.
    Recover { server: String, username: String, code: String, password: String },
    ChangePassword { old: String, new: String },
    NewCode { password: String },
    /// The code on screen was kept: from now on it's the one that counts.
    KeptCode,
    /// Not now.
    DropCode,
    /// Someone's about to rely on the list: make sure of the connection, or get
    /// it back without waiting.
    Look,
    /// The device is about to sleep: say goodbye, so friends know at once.
    /// Whoever sent it waits for the other end to be dropped.
    Sleep(std::sync::mpsc::Sender<()>),
}

/// The account's connection, for what this device shares.
#[derive(Clone)]
pub struct Line {
    pub(crate) login: watch::Receiver<Option<SavedAccount>>,
    pub(crate) phase: watch::Receiver<Phase>,
    pub(crate) shared: Arc<watch::Sender<Option<Shared>>>,
}

pub struct Account {
    pub state: Arc<Mutex<AccountState>>,
    /// Current sign-in; the app saves it.
    pub saved: watch::Receiver<Option<SavedAccount>>,
    line: Line,
    cmd: mpsc::UnboundedSender<Cmd>,
    seen: Arc<Mutex<Instant>>,
    looked: Mutex<Instant>,
}

/// When to be connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stay {
    Always,
    /// While the app is on screen ([`Account::on_screen`]) or the device is shared.
    WhileUsed,
}

impl Account {
    /// `name`: what this device is called, for the account's other devices.
    pub fn start(rt: &tokio::runtime::Handle, saved: Option<SavedAccount>, stay: Stay, name: impl Fn() -> String + Send + Sync + 'static, repaint: impl Fn() + Send + Sync + 'static) -> Self {
        let (saved_tx, saved) = watch::channel(saved.filter(|s| !s.token.is_empty()));
        let state = Arc::new(Mutex::new(AccountState::default()));
        let (cmd, cmds) = mpsc::unbounded_channel();
        let (phase_tx, phase) = watch::channel(Phase::default());
        let line = Line { login: saved.clone(), phase, shared: Arc::new(watch::channel(None).0) };
        let seen = Arc::new(Mutex::new(Instant::now()));
        let runner = Runner {
            line: line.clone(),
            saved: saved_tx,
            phase: phase_tx,
            state: state.clone(),
            cmds,
            name: Arc::new(name),
            repaint: Arc::new(repaint),
            seen: (stay == Stay::WhileUsed).then(|| seen.clone()),
        };
        rt.spawn(runner.run());
        Self { state, saved, line, cmd, seen, looked: Mutex::new(Instant::now()) }
    }

    pub fn send(&self, c: Cmd) {
        let _ = self.cmd.send(c);
    }

    pub fn state(&self) -> AccountState {
        self.state.lock().unwrap().clone()
    }

    pub fn line(&self) -> Line {
        self.line.clone()
    }

    /// Call this for every frame while someone's using the app, and draw one at
    /// least every [`FRAME_EVERY`]. The connection is made sure of when they
    /// come back to it, and now and then while they stay.
    pub fn on_screen(&self) {
        let away = std::mem::replace(&mut *self.seen.lock().unwrap(), Instant::now()).elapsed();
        let mut looked = self.looked.lock().unwrap();
        if away > Duration::from_secs(3) || looked.elapsed() > FRAME_EVERY {
            *looked = Instant::now();
            self.send(Cmd::Look);
        }
    }

    /// See [`going_to_sleep`].
    pub fn commands(&self) -> mpsc::UnboundedSender<Cmd> {
        self.cmd.clone()
    }
}

/// Say goodbye before the device sleeps. Takes a moment at most.
pub fn going_to_sleep(account: &mpsc::UnboundedSender<Cmd>) {
    let (done, wait) = std::sync::mpsc::channel();
    if account.send(Cmd::Sleep(done)).is_ok() {
        let _ = wait.recv_timeout(Duration::from_millis(1500));
    }
}

type Repaint = Arc<dyn Fn() + Send + Sync>;
type Name = Arc<dyn Fn() -> String + Send + Sync>;

/// A connection that lasted this long was a good one: the next one is tried
/// soon, not after the long wait that repeated failures lead to.
const STEADY: Duration = Duration::from_secs(30);
/// How long an answer to "are you still there?" may take.
const ANSWER_WITHIN: Duration = Duration::from_secs(4);
/// How often this device looks at itself: its name, whether it slept.
const LOOK_EVERY: Duration = Duration::from_secs(5);
/// Off screen for this long, a device that only connects while it's used rests.
const REST_AFTER: Duration = Duration::from_secs(60);
/// See [`Account::on_screen`].
pub const FRAME_EVERY: Duration = Duration::from_secs(20);
/// After saying goodbye before sleep: it's awake after all.
const STILL_AWAKE: Duration = Duration::from_secs(20);

/// Longer after each failure. Everyone loses the server at the same moment when
/// it restarts, so they don't come back at the same moment too.
fn wait_before(failures: u32) -> Duration {
    let mut b = [0u8; 4];
    let _ = getrandom::fill(&mut b);
    let random = u32::from_le_bytes(b) as f64 / u32::MAX as f64;
    Duration::from_secs_f64(match failures {
        0 => 2.0 * random,
        n => f64::from(1u32 << (n - 1).min(5)).min(30.0) * (0.5 + random),
    })
}

/// What came of waiting for something while the app may want something else.
enum While<T> {
    Done(T),
    /// Someone's looking: don't make them wait.
    Look,
    SignOut,
    Asleep,
    Quit,
}

struct Runner {
    line: Line,
    saved: watch::Sender<Option<SavedAccount>>,
    phase: watch::Sender<Phase>,
    state: Arc<Mutex<AccountState>>,
    cmds: mpsc::UnboundedReceiver<Cmd>,
    name: Name,
    repaint: Repaint,
    /// When the app was last on screen, if it only connects while it is.
    seen: Option<Arc<Mutex<Instant>>>,
}

impl Runner {
    fn set(&self, f: impl FnOnce(&mut AccountState)) {
        let phase = {
            let mut s = self.state.lock().unwrap();
            f(&mut s);
            s.lost = matches!(s.phase, Phase::Reconnecting(_)).then(|| s.lost.unwrap_or_else(Instant::now));
            s.phase.clone()
        };
        self.phase.send_if_modified(|p| *p != phase && { *p = phase; true });
        (self.repaint)();
    }

    /// Wait for `it` without a connection.
    /// Someone looking interrupts it, unless it only began `fresh` ago.
    async fn wait<T>(&mut self, fresh: Duration, it: impl Future<Output = T>) -> While<T> {
        let since = Instant::now();
        tokio::pin!(it);
        loop {
            let c = tokio::select! {
                r = &mut it => return While::Done(r),
                c = self.cmds.recv() => c,
            };
            match c {
                None => return While::Quit,
                // Can't reach the server to revoke the token; forget it here.
                Some(Cmd::SignOut) => return While::SignOut,
                Some(Cmd::Sleep(_)) => return While::Asleep,
                Some(Cmd::Look) if since.elapsed() < fresh => {}
                Some(Cmd::Look) => return While::Look,
                Some(_) => self.set(|s| s.notice = Some("Not connected to the identity server right now.".into())),
            }
        }
    }

    async fn run(mut self) {
        let mut failures = 0;
        // Just chosen: enough to ask for a recovery code once signed in.
        let mut chosen = None::<String>;
        loop {
            let Some(acc) = self.saved.borrow().clone() else {
                self.set(|s| {
                    s.phase = Phase::SignedOut;
                    (s.friends, s.listed, s.mine) = (FriendList::default(), false, Vec::new());
                    (s.has_recovery, s.code, s.busy, s.done) = (None, None, false, None);
                });
                (failures, chosen) = (0, None);
                let Some(c) = self.cmds.recv().await else { return };
                let r = match c {
                    Cmd::SignIn { .. } | Cmd::Recover { .. } => {
                        self.set(|s| {
                            s.phase = Phase::SigningIn;
                            s.notice = None;
                        });
                        match c {
                            Cmd::SignIn { server, username, password, register } => {
                                chosen = register.then(|| password.clone());
                                sign_in(&server, &username, &password, register).await
                            }
                            Cmd::Recover { server, username, code, password } => {
                                chosen = Some(password.clone());
                                recover(&server, &username, &code, &password).await
                            }
                            _ => continue,
                        }
                    }
                    _ => continue,
                };
                match r {
                    Ok(acc) => {
                        self.saved.send_replace(Some(acc));
                    }
                    Err(e) => self.set(|s| {
                        s.phase = Phase::SignedOut;
                        s.notice = Some(format!("{e:#}"));
                    }),
                }
                continue;
            };

            // A network that swallows everything can take a while to give up on.
            if self.state.lock().unwrap().phase == Phase::SignedOut {
                self.set(|s| s.phase = Phase::Reconnecting("connecting".into()));
            }
            let attempt = async {
                let mut link = IdLink::open(&acc.server).await?;
                match link.sign_in(IdRequest::Resume { token: acc.token.clone() }).await? {
                    Ok(_) => anyhow::Ok(Ok(link)),
                    Err(reason) => anyhow::Ok(Err(reason)),
                }
            };
            let pause = match self.wait(Duration::from_secs(5), attempt).await {
                While::Done(Ok(Ok(link))) => {
                    let since = Instant::now();
                    self.set(|s| s.phase = Phase::Online);
                    let ended = self.online(link, &acc, chosen.take()).await;
                    failures = if since.elapsed() >= STEADY { 0 } else { failures + 1 };
                    match ended {
                        Ended::SignedOut => {
                            self.saved.send_replace(None);
                            self.set(|s| s.notice = None);
                            continue;
                        }
                        // The notice says why.
                        Ended::SignedOutElsewhere => {
                            self.saved.send_replace(None);
                            continue;
                        }
                        Ended::Lost(why) => {
                            tracing::info!("identity server: {why}");
                            self.set(|s| s.phase = Phase::Reconnecting(why.into()));
                            wait_before(failures)
                        }
                        // It was found out because someone's looking.
                        Ended::NoAnswer => {
                            tracing::info!("identity server: no answer, connecting again");
                            self.set(|s| s.phase = Phase::Reconnecting("the connection was lost".into()));
                            continue;
                        }
                        Ended::Asleep => {
                            self.set(|s| s.phase = Phase::Reconnecting("this device is going to sleep".into()));
                            STILL_AWAKE
                        }
                        Ended::Resting => {
                            tracing::debug!("identity server: resting while the app isn't used");
                            self.set(|s| s.phase = Phase::Reconnecting("connecting".into()));
                            let mut shared = self.line.shared.subscribe();
                            let woken = async move {
                                if shared.wait_for(Option::is_some).await.is_err() {
                                    std::future::pending::<()>().await;
                                }
                            };
                            match self.wait(Duration::ZERO, woken).await {
                                While::Quit => return,
                                While::SignOut => {
                                    self.saved.send_replace(None);
                                }
                                _ => {}
                            }
                            failures = 0;
                            self.set(|s| s.lost = None);
                            continue;
                        }
                        Ended::Quit => return,
                    }
                }
                // The server no longer accepts the token (expired or revoked elsewhere).
                While::Done(Ok(Err(reason))) => {
                    tracing::info!("identity server: {reason}");
                    self.saved.send_replace(None);
                    self.set(|s| s.notice = Some(reason));
                    continue;
                }
                While::Done(Err(e)) => {
                    failures += 1;
                    tracing::info!("identity server: {e:#}");
                    self.set(|s| s.phase = Phase::Reconnecting(format!("{e:#}")));
                    wait_before(failures)
                }
                While::Look => continue,
                While::Asleep => STILL_AWAKE,
                While::SignOut => {
                    self.saved.send_replace(None);
                    continue;
                }
                While::Quit => return,
            };
            let mut pause = pause;
            loop {
                match self.wait(Duration::ZERO, tokio::time::sleep(pause)).await {
                    While::Done(()) | While::Look => break,
                    While::Asleep => pause = STILL_AWAKE,
                    While::SignOut => {
                        self.saved.send_replace(None);
                        break;
                    }
                    While::Quit => return,
                }
            }
            if pause == STILL_AWAKE {
                self.set(|s| s.lost = None);
            }
        }
    }

    async fn online(&mut self, mut link: IdLink, acc: &SavedAccount, chosen: Option<String>) -> Ended {
        // Whatever was under way when the connection was lost is lost too.
        self.set(|s| s.busy = false);
        if let Some(password) = chosen.filter(|_| link.can_recover()) {
            let _ = link.send(&IdRequest::NewRecoveryCode { password }).await;
        }
        let mut called = None;
        let mut look = tokio::time::interval(LOOK_EVERY);
        look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_look = SystemTime::now();
        // When it was asked whether the server is still there.
        let mut asked = None::<Instant>;
        let mut shared = self.line.shared.subscribe();
        shared.mark_changed();
        let mut told = None::<HostAd>;
        self.state.lock().unwrap().old_server = !link.knows_devices();
        loop {
            let answer_by = asked.map(|t| t + ANSWER_WITHIN);
            let mut ask = false;
            tokio::select! {
                // First at once.
                _ = look.tick() => {
                    if link.knows_devices() {
                        // It may have been renamed.
                        let now = Some((self.name)());
                        if called != now {
                            let _ = link.send(&IdRequest::Here { name: now.clone().unwrap_or_default() }).await;
                            called = now;
                        }
                    }
                    // Much longer than it should have been: the device slept, and
                    // nobody told either end that the connection is gone.
                    ask = last_look.elapsed().is_ok_and(|t| t > LOOK_EVERY * 4);
                    last_look = SystemTime::now();
                    if told.is_none() && self.seen.as_ref().is_some_and(|s| s.lock().unwrap().elapsed() > REST_AFTER) {
                        link.close().await;
                        return Ended::Resting;
                    }
                }
                _ = tokio::time::sleep_until(answer_by.unwrap_or_else(Instant::now).into()), if answer_by.is_some() => {
                    if asked.take().is_some_and(|t| link.heard() < t) {
                        return Ended::NoAnswer;
                    }
                }
                // (The sender is ours.)
                _ = shared.changed() => {
                    let now = shared.borrow_and_update().as_ref().map(|s| s.ad.clone());
                    if now != told {
                        if link.send(&IdRequest::Hosting(now.clone())).await.is_err() {
                            return Ended::Lost("connection lost");
                        }
                        // On another network now? Then this connection may be dead.
                        ask = told.is_some();
                        told = now;
                    }
                }
                ev = link.recv() => match ev {
                    Some(IdEvent::Incoming { ticket, from, addr }) => {
                        tracing::info!("identity server: {from} is connecting{}", addr.map(|a| format!(" from {a}")).unwrap_or_default());
                        if let Some(s) = shared.borrow().as_ref() {
                            s.tickets.add(ticket, from, &acc.username);
                            addr.into_iter().for_each(|a| s.nat.punch(a));
                        }
                    }
                    Some(IdEvent::AlsoFrom { addrs }) => {
                        if let Some(s) = shared.borrow().as_ref() {
                            addrs.into_iter().take(8).for_each(|a| s.nat.punch(a));
                        }
                    }
                    Some(IdEvent::MyDevices(list)) => self.set(|s| s.mine = list),
                    Some(IdEvent::Friends(list)) => self.set(|s| (s.friends, s.listed) = (list, true)),
                    Some(IdEvent::Notice { message }) => self.set(|s| s.notice = Some(message)),
                    Some(IdEvent::SignedOut) => return Ended::SignedOutElsewhere,
                    Some(IdEvent::AccountInfo { has_recovery }) => self.set(|s| {
                        s.has_recovery = Some(has_recovery);
                        if has_recovery && s.busy && s.code.take().is_some() {
                            (s.busy, s.done) = (false, Some(Ok("Your recovery code is ready. Any older one no longer works.")));
                        }
                    }),
                    Some(IdEvent::RecoveryCode { code }) => self.set(|s| (s.code, s.busy, s.done) = (Some(code), false, None)),
                    Some(IdEvent::PasswordChanged) => self.set(|s| (s.busy, s.done) = (false, Some(Ok("Your password is changed. Your other devices were signed out.")))),
                    Some(IdEvent::AccountRefused { reason }) => self.set(|s| (s.busy, s.done) = (false, Some(Err(reason)))),
                    Some(_) => {}
                    None => return Ended::Lost("connection lost"),
                },
                c = self.cmds.recv() => {
                    let req = match c {
                        None => {
                            link.close().await;
                            return Ended::Quit;
                        }
                        Some(Cmd::Look) => {
                            ask = true;
                            None
                        }
                        // (Dropping `done` says it's done.)
                        Some(Cmd::Sleep(_done)) => {
                            link.close().await;
                            return Ended::Asleep;
                        }
                        Some(Cmd::SignOut) => Some(IdRequest::Logout),
                        Some(Cmd::AddFriend(u)) => Some(IdRequest::AddFriend { username: u }),
                        Some(Cmd::RemoveFriend(u)) => Some(IdRequest::RemoveFriend { username: u }),
                        Some(Cmd::ChangePassword { old, new }) => Some(IdRequest::ChangePassword { old, new }),
                        Some(Cmd::NewCode { password }) => Some(IdRequest::NewRecoveryCode { password }),
                        Some(Cmd::KeptCode) => self.state.lock().unwrap().code.clone().map(|code| IdRequest::ConfirmRecoveryCode { code }),
                        Some(Cmd::DropCode) => {
                            self.set(|s| s.code = None);
                            None
                        }
                        Some(Cmd::SignIn { .. } | Cmd::Recover { .. }) => None,
                    };
                    if let Some(req) = req {
                        let logout = req == IdRequest::Logout;
                        let account = matches!(req, IdRequest::ChangePassword { .. } | IdRequest::NewRecoveryCode { .. } | IdRequest::ConfirmRecoveryCode { .. });
                        self.set(|s| (s.notice, s.busy, s.done) = (None, account, None));
                        if link.send(&req).await.is_err() {
                            return if logout { Ended::SignedOut } else { Ended::Lost("connection lost") };
                        }
                        if logout {
                            // Wait briefly for the server to confirm the token is revoked.
                            let _ = tokio::time::timeout(Duration::from_secs(3), async {
                                while let Some(ev) = link.recv().await {
                                    if ev == IdEvent::SignedOut { break; }
                                }
                            }).await;
                            return Ended::SignedOut;
                        }
                    }
                }
            }
            if ask && asked.is_none() {
                asked = Some(Instant::now());
                if link.ping().await.is_err() {
                    return Ended::NoAnswer;
                }
            }
        }
    }
}

enum Ended {
    SignedOut,
    SignedOutElsewhere,
    Lost(&'static str),
    /// Asked, because it matters right now, and there was none.
    NoAnswer,
    Asleep,
    Resting,
    Quit,
}

/// Create an account or sign in with a password; returns what to remember.
pub async fn sign_in(server: &str, username: &str, password: &str, register: bool) -> Result<SavedAccount> {
    let username = om_proto::identity::normalise_username(username);
    let req = if register {
        IdRequest::Register { username: username.clone(), password: password.to_string() }
    } else {
        IdRequest::Login { username: username.clone(), password: password.to_string() }
    };
    enter(server, IdLink::open(server).await?, req).await
}

/// Set a new password with a code; returns what to remember.
pub async fn recover(server: &str, username: &str, code: &str, password: &str) -> Result<SavedAccount> {
    let link = IdLink::open(server).await?;
    if !link.can_recover() {
        link.close().await;
        bail!("This identity server is too old to recover accounts. Whoever runs it has to update it.");
    }
    enter(server, link, IdRequest::Recover { username: username.into(), code: code.into(), password: password.into() }).await
}

async fn enter(server: &str, mut link: IdLink, req: IdRequest) -> Result<SavedAccount> {
    let verdict = link.sign_in(req).await?;
    link.close().await;
    match verdict {
        Ok((name, Some(token))) => {
            Ok(SavedAccount { server: server.trim().to_string(), username: name, token, server_fingerprint: String::new() })
        }
        Ok((_, None)) => bail!("the server didn't issue a sign-in token"),
        Err(reason) => bail!("{reason}"),
    }
}

// ---------------------------------------------------------------- connection

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}
type Ws = WebSocketStream<Box<dyn Io>>;

/// One WebSocket connection to an identity server (version already checked).
pub struct IdLink {
    sink: SplitSink<Ws, Message>,
    events: mpsc::UnboundedReceiver<IdEvent>,
    reader: tokio::task::JoinHandle<()>,
    /// What the server speaks.
    protocol: u32,
    /// When there was last anything from it.
    heard: Arc<Mutex<Instant>>,
}

/// Where to connect: (use TLS, host, port, URL).
fn parse_server(server: &str) -> Result<(bool, String, u16, String)> {
    let s = server.trim().trim_end_matches('/');
    let (tls, rest) = if let Some(r) = s.strip_prefix("wss://") {
        (true, r)
    } else if let Some(r) = s.strip_prefix("ws://") {
        (false, r)
    } else {
        (true, s)
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ID_PATH),
    };
    if authority.is_empty() {
        bail!("no server address");
    }
    let default_port = if tls { 443 } else { DEFAULT_ID_PORT };
    let with_port = crate::with_port(authority, default_port);
    let (host, port) = with_port.rsplit_once(':').context("bad server address")?;
    let port: u16 = port.parse().context("bad port")?;
    let host = host.trim_start_matches('[').trim_end_matches(']').to_string();
    let url = format!("{}://{authority}{path}", if tls { "wss" } else { "ws" });
    Ok((tls, host, port, url))
}

fn tls_connector() -> tokio_rustls::TlsConnector {
    static CFG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    let cfg = CFG.get_or_init(|| {
        let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        let mut c = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        c.alpn_protocols = vec![b"http/1.1".to_vec()];
        Arc::new(c)
    });
    tokio_rustls::TlsConnector::from(cfg.clone())
}

/// Connect to whichever of a server's addresses answers first. IPv6 and IPv4
/// take turns, each a moment after the one before: on many a network, phones'
/// above all, one of the two leads nowhere, and only waiting would tell.
/// TLS (with `name`) is part of it: some let the connection through but not
/// the bigger packets that follow.
async fn connect_any(addrs: Vec<SocketAddr>, name: Option<ServerName<'static>>) -> Result<Box<dyn Io>> {
    let first_v6 = addrs.first().is_some_and(|a| a.is_ipv6());
    let (one, other): (Vec<_>, Vec<_>) = addrs.into_iter().partition(|a| a.is_ipv6() == first_v6);
    let mut turns: Vec<_> = one.into_iter().map(|a| (0, a)).enumerate().chain(other.into_iter().map(|a| (1, a)).enumerate()).collect();
    turns.sort_by_key(|(n, (family, _))| (*n, *family));
    let mut tries = tokio::task::JoinSet::new();
    for (n, (_, (_, addr))) in turns.into_iter().enumerate() {
        let name = name.clone();
        tries.spawn(async move {
            tokio::time::sleep(Duration::from_millis(250) * n as u32).await;
            let tcp = TcpStream::connect(addr).await.with_context(|| format!("connect to {addr}"))?;
            let _ = tcp.set_nodelay(true);
            Ok::<Box<dyn Io>, anyhow::Error>(match name {
                Some(n) => Box::new(tls_connector().connect(n, tcp).await.context("TLS")?),
                None => Box::new(tcp),
            })
        });
    }
    let mut failed = None;
    while let Some(r) = tries.join_next().await {
        match r? {
            Ok(io) => return Ok(io),
            Err(e) => failed = Some(e),
        }
    }
    Err(failed.unwrap_or_else(|| anyhow::anyhow!("it has no address")))
}

impl IdLink {
    pub async fn open(server: &str) -> Result<Self> {
        let (tls, host, port, url) = parse_server(server)?;
        let unreachable = || format!("Couldn't reach the identity server at {server}");
        let addrs = match tokio::time::timeout(Duration::from_secs(10), tokio::net::lookup_host((host.as_str(), port))).await {
            Ok(Ok(a)) => a.collect(),
            Ok(Err(e)) => {
                tracing::info!("look up {host}: {e}");
                bail!("{}: there's no {host} to be found. Check the address, and that you're online.", unreachable())
            }
            Err(_) => bail!("{}: looking up {host} got no answer.", unreachable()),
        };
        let name = tls.then(|| ServerName::try_from(host.clone()).context("bad server name")).transpose()?;
        let io = match tokio::time::timeout(Duration::from_secs(15), connect_any(addrs, name)).await {
            Ok(io) => io.with_context(unreachable)?,
            Err(_) => bail!("{}: {host} doesn't answer on port {port}.", unreachable()),
        };
        let connect = async {
            let cfg = WebSocketConfig::default().max_message_size(Some(om_proto::MAX_CONTROL_MSG));
            let (ws, _) = tokio_tungstenite::client_async_with_config(url.as_str(), io, Some(cfg)).await.context("WebSocket")?;
            anyhow::Ok(ws)
        };
        let ws = match tokio::time::timeout(Duration::from_secs(15), connect).await {
            Ok(Ok(ws)) => ws,
            Ok(Err(e)) => return Err(e.context(unreachable())),
            Err(_) => bail!("No reply from the identity server at {server}."),
        };
        let (mut sink, mut stream) = ws.split();
        sink.send(Message::Binary(om_proto::encode_hello_version(&om_proto::identity::our_id_client_version()).into())).await?;
        let heard = Arc::new(Mutex::new(Instant::now()));
        let reply = tokio::time::timeout(Duration::from_secs(10), next_binary(&mut stream, &heard))
            .await
            .context("the identity server didn't answer")??;
        let reply = om_proto::decode_handshake_reply(&reply).context("that isn't an Odin's Mirror identity server")?;
        if !reply.accepted {
            bail!("{}", reply.reason);
        }
        // Read on a task of its own (a half-read message is never cancelled);
        // it also answers the server's pings.
        let (tx, events) = mpsc::unbounded_channel();
        let last = heard.clone();
        let reader = tokio::spawn(async move {
            while let Ok(b) = next_binary(&mut stream, &last).await {
                match om_proto::decode::<IdEvent>(&b) {
                    Ok(ev) => {
                        if tx.send(ev).is_err() {
                            break;
                        }
                    }
                    Err(e) => tracing::debug!("identity server sent something unreadable: {e}"),
                }
            }
        });
        Ok(Self { sink, events, reader, protocol: reply.host.protocol, heard })
    }

    /// Whether the server knows recovery codes and changing passwords. An older
    /// one would hang up on them.
    pub fn can_recover(&self) -> bool {
        self.protocol >= 3
    }

    /// Whether it tells an account's devices about each other.
    pub fn knows_devices(&self) -> bool {
        self.protocol >= 4
    }

    /// Whether it finds machines by name, and passes on several addresses.
    pub fn can_reach(&self) -> bool {
        self.protocol >= 5
    }

    fn heard(&self) -> Instant {
        *self.heard.lock().unwrap()
    }

    /// Whatever comes back shows in `heard`.
    async fn ping(&mut self) -> Result<()> {
        self.sink.send(Message::Ping(Vec::new().into())).await?;
        Ok(())
    }

    pub async fn send(&mut self, req: &IdRequest) -> Result<()> {
        self.sink.send(Message::Binary(om_proto::encode(req)?.into())).await?;
        Ok(())
    }

    /// Next event; `None` once the connection has closed.
    pub async fn recv(&mut self) -> Option<IdEvent> {
        self.events.recv().await
    }

    /// Send a Register/Login/Resume and wait for the verdict.
    /// `Ok(Err(reason))`: the server refused (wrong password, expired token...).
    pub async fn sign_in(&mut self, req: IdRequest) -> Result<Result<(String, Option<String>), String>> {
        self.send(&req).await?;
        let ev = tokio::time::timeout(Duration::from_secs(20), self.recv())
            .await
            .context("the identity server didn't answer")?
            .context("the identity server closed the connection")?;
        Ok(match ev {
            IdEvent::SignedIn { username, token } => Ok((username, token)),
            IdEvent::Refused { reason } => Err(reason),
            other => Err(format!("unexpected reply {other:?}")),
        })
    }

    /// Close politely, so the server marks us offline at once.
    pub async fn close(mut self) {
        let _ = tokio::time::timeout(Duration::from_secs(2), self.sink.close()).await;
    }
}

/// However it ends: the reader holds the connection open (and answers for
/// it), so the server would go on thinking this device is there.
impl Drop for IdLink {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

/// The server pings every minute (older ones twice). Silence for longer: the way
/// to it is gone, though nothing says so (a phone that changed networks, a computer
/// that slept).
const SILENCE: Duration = Duration::from_secs(90);

async fn next_binary(stream: &mut SplitStream<Ws>, heard: &Mutex<Instant>) -> Result<Vec<u8>> {
    loop {
        let next = tokio::time::timeout(SILENCE, stream.next()).await.context("the server went quiet")?;
        *heard.lock().unwrap() = Instant::now();
        match next {
            Some(Ok(Message::Binary(b))) => return Ok(b.to_vec()),
            Some(Ok(Message::Close(_))) | None => bail!("connection closed"),
            Some(Ok(_)) => {}
            Some(Err(e)) => return Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_address_that_leads_nowhere_holds_nothing_up() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let good = listener.local_addr().unwrap();
        // Set aside for documentation: nothing is there.
        let nowhere = ["[2001:db8::1]:443", "[2001:db8::2]:443", "192.0.2.1:443"].map(|a| a.parse().unwrap());
        let addrs = nowhere.into_iter().chain([good]).collect();
        assert!(tokio::time::timeout(Duration::from_secs(5), connect_any(addrs, None)).await.expect("in time").is_ok());
        assert!(connect_any(vec![], None).await.is_err());
    }

    #[tokio::test]
    async fn letting_go_of_a_link_closes_it() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut ws = tokio_tungstenite::accept_async(listener.accept().await.unwrap().0).await.unwrap();
            ws.next().await.unwrap().unwrap();
            let yes = om_proto::HandshakeReply { host: om_proto::PeerVersion::ours(), accepted: true, reason: String::new() };
            ws.send(Message::Binary(om_proto::encode_handshake_reply(&yes).into())).await.unwrap();
            // Until the other end is gone.
            while let Some(Ok(_)) = ws.next().await {}
        });
        drop(IdLink::open(&address).await.unwrap());
        tokio::time::timeout(Duration::from_secs(5), server).await.expect("still connected").unwrap();
    }

    type Server = WebSocketStream<TcpStream>;

    /// Let one device in, as the server does.
    async fn let_in(listener: &tokio::net::TcpListener) -> Server {
        let mut ws = tokio_tungstenite::accept_async(listener.accept().await.unwrap().0).await.unwrap();
        ws.next().await.unwrap().unwrap();
        let yes = om_proto::HandshakeReply { host: om_proto::identity::our_id_version(), accepted: true, reason: String::new() };
        ws.send(Message::Binary(om_proto::encode_handshake_reply(&yes).into())).await.unwrap();
        assert!(matches!(asked(&mut ws).await, Some(IdRequest::Resume { .. })));
        tell(&mut ws, IdEvent::SignedIn { username: "odin".into(), token: None }).await;
        tell(&mut ws, IdEvent::Friends(FriendList::default())).await;
        ws
    }

    async fn tell(ws: &mut Server, ev: IdEvent) {
        ws.send(Message::Binary(om_proto::encode(&ev).unwrap().into())).await.unwrap();
    }

    async fn asked(ws: &mut Server) -> Option<IdRequest> {
        while let Some(Ok(m)) = ws.next().await {
            if let Message::Binary(b) = m {
                return Some(om_proto::decode(&b).unwrap());
            }
        }
        None
    }

    async fn soon<T>(f: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(8), f).await.expect("in time")
    }

    async fn start(stay: Stay) -> (tokio::net::TcpListener, Account) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let saved = SavedAccount { server: format!("ws://{}", listener.local_addr().unwrap()), username: "odin".into(), token: "t".into(), ..Default::default() };
        let account = Account::start(&tokio::runtime::Handle::current(), Some(saved), stay, || "PC".into(), || {});
        (listener, account)
    }

    #[tokio::test]
    async fn a_dead_connection_is_replaced_when_someone_looks() {
        let (listener, account) = start(Stay::Always).await;
        let mut ws = soon(let_in(&listener)).await;
        assert!(matches!(soon(asked(&mut ws)).await, Some(IdRequest::Here { .. })));
        // Looking at one that answers changes nothing.
        account.send(Cmd::Look);
        assert!(tokio::time::timeout(ANSWER_WITHIN + Duration::from_secs(1), async {
            tokio::select! { _ = asked(&mut ws) => {}, _ = listener.accept() => {} }
        }).await.is_err());
        // Nothing reads (or answers) on it any more, but it stays open.
        account.send(Cmd::Look);
        let _again = soon(let_in(&listener)).await;
        drop(ws);
        soon(account.line().phase.wait_for(|p| *p == Phase::Online)).await.unwrap();
        assert!(account.state().listed);
    }

    #[tokio::test]
    async fn it_says_so_when_nothing_answers_from_the_start() {
        // It takes the connection and never says a word, as a hotspot might.
        let (_listener, account) = start(Stay::Always).await;
        assert!(!account.state().out_of_date());
        tokio::time::sleep(Duration::from_millis(3500)).await;
        let st = account.state();
        assert!(st.out_of_date() && st.no_friends().contains("can be reached"), "{st:?}");
    }

    #[tokio::test]
    async fn it_says_goodbye_before_sleep_and_is_back_after() {
        let (listener, account) = start(Stay::Always).await;
        let mut ws = soon(let_in(&listener)).await;
        let commands = account.commands();
        let slept = tokio::task::spawn_blocking(move || going_to_sleep(&commands));
        soon(async { while asked(&mut ws).await.is_some() {} }).await;
        slept.await.unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(2), listener.accept()).await.is_err());
        account.send(Cmd::Look);
        soon(let_in(&listener)).await;
    }

    #[tokio::test]
    async fn sharing_uses_the_same_connection() {
        use crate::presence::{self, Device, PresenceStatus, Tickets};
        let (listener, account) = start(Stay::WhileUsed).await;
        let mut ws = soon(let_in(&listener)).await;
        let id = om_net::Identity::generate().unwrap();
        let (_endpoint, nat) = om_net::server_endpoint("127.0.0.1:0".parse().unwrap(), &id).unwrap();
        let (tickets, status) = (Arc::new(Tickets::default()), Arc::new(Mutex::new(PresenceStatus::Off)));
        let share = |name: &'static str| {
            let device = Device { name: Box::new(move || name.into()), fingerprint: "FP".into(), lan: Box::new(|| None), tickets: tickets.clone() };
            presence::spawn(&tokio::runtime::Handle::current(), nat.clone(), 1, device, account.line(), Arc::new(Mutex::new(crate::upnp::UpnpStatus::Off)), status.clone())
        };
        async fn hosting(ws: &mut Server) -> Option<String> {
            loop {
                if let IdRequest::Hosting(ad) = soon(asked(ws)).await.unwrap() {
                    return ad.map(|a| a.name);
                }
            }
        }
        let first = share("PC");
        assert_eq!(hosting(&mut ws).await.as_deref(), Some("PC"));
        tell(&mut ws, IdEvent::Incoming { ticket: "secret".into(), from: "thor".into(), addr: None }).await;
        assert_eq!(tickets.take("secret").await.as_deref(), Some("thor"));
        assert!(matches!(&*status.lock().unwrap(), PresenceStatus::Online { username } if username == "odin"));
        // Restarted: whatever's left of the old one doesn't take the new one down.
        let second = share("Laptop");
        assert_eq!(hosting(&mut ws).await.as_deref(), Some("Laptop"));
        first.abort();
        assert!(tokio::time::timeout(Duration::from_millis(500), hosting(&mut ws)).await.is_err());
        second.abort();
        assert_eq!(hosting(&mut ws).await, None);
    }

    #[test]
    fn retries_get_further_apart() {
        for (failures, least, most) in [(0, 0.0, 2.0), (1, 0.5, 1.5), (3, 2.0, 6.0), (50, 15.0, 45.0)] {
            for _ in 0..50 {
                let w = wait_before(failures).as_secs_f64();
                assert!((least..=most).contains(&w), "{failures}: {w}");
            }
        }
    }

    #[test]
    fn server_addresses() {
        let p = |s| parse_server(s).unwrap();
        assert_eq!(p("odin.example.com"), (true, "odin.example.com".into(), 443, "wss://odin.example.com/v1".into()));
        assert_eq!(p("wss://odin.example.com/"), (true, "odin.example.com".into(), 443, "wss://odin.example.com/v1".into()));
        assert_eq!(p("ws://127.0.0.1:47900"), (false, "127.0.0.1".into(), 47900, "ws://127.0.0.1:47900/v1".into()));
        assert_eq!(p("wss://h.example:8443/custom"), (true, "h.example".into(), 8443, "wss://h.example:8443/custom".into()));
        assert!(parse_server("  ").is_err());
    }
}
