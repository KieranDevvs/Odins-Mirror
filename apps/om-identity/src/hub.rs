//! Connections, sign-in, presence and introductions.
//!
//! Everything runs on one thread (the server is meant for a 1 vCPU VM); the
//! only work that leaves it is password hashing, which runs one at a time on
//! a blocking thread so memory stays bounded (~19 MB per hash).

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use om_proto::identity::*;
use tokio::sync::{mpsc, Notify, Semaphore};

use crate::db::{self, Db, FriendOutcome, TokenHash};

const LOGIN_FAILS_PER_WINDOW: u32 = 10;
const REGISTRATIONS_PER_WINDOW: u32 = 5;
const LIMIT_WINDOW: Duration = Duration::from_secs(15 * 60);
const MAX_MACHINE_NAME: usize = 64;
/// All that an idle connection costs: proxies drop silent ones (Cloudflare
/// after 100 s), and the answers tell who's still there.
const PING_EVERY: Duration = Duration::from_secs(60);
/// Not a word for this long: gone. A ping goes unanswered for half a minute.
const GONE_AFTER: Duration = Duration::from_secs(90);
/// The same for one that was asked just now, because someone wants to connect.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);
/// Addresses taken from one viewer.
const MAX_FROM: usize = 6;

pub struct Hub {
    inner: Mutex<Inner>,
    /// Wakes the saver after a change.
    dirty: Notify,
    hash_gate: Semaphore,
    next_session: AtomicU64,
    pub open_registration: bool,
    pub max_connections: usize,
    pub max_per_ip: usize,
    pub db_path: PathBuf,
}

struct Inner {
    db: Db,
    sessions: HashMap<u64, Session>,
    by_user: HashMap<String, Vec<u64>>,
    per_ip: HashMap<IpAddr, usize>,
    connections: usize,
    limits: HashMap<IpAddr, Limit>,
    /// Recovery codes shown to someone who hasn't said they kept it yet.
    unconfirmed: HashMap<String, TokenHash>,
}

struct Session {
    user: String,
    token: TokenHash,
    tx: mpsc::UnboundedSender<IdEvent>,
    hosting: Option<HostAd>,
    /// What the device is called, from apps that show the account's others.
    name: Option<String>,
    probe: Arc<Probe>,
    /// Who to tell if it turns out to be gone (weak: they may leave first).
    asked_by: Vec<mpsc::WeakUnboundedSender<IdEvent>>,
}

/// Asks a connection whether it's still there.
#[derive(Default)]
struct Probe {
    /// For its writer, to send a ping.
    ping: Notify,
    /// For its reader, to expect the answer soon.
    expect: Notify,
}

impl Session {
    fn new(user: String, token: TokenHash, tx: mpsc::UnboundedSender<IdEvent>) -> Self {
        Self { user, token, tx, hosting: None, name: None, probe: Arc::default(), asked_by: Vec::new() }
    }

    fn check(&self) {
        self.probe.ping.notify_one();
        self.probe.expect.notify_one();
    }
}

struct Limit {
    since: Instant,
    login_fails: u32,
    registrations: u32,
}

fn new_salt() -> SaltString {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("OS random numbers");
    SaltString::encode_b64(&b).expect("salt")
}

fn argon() -> Argon2<'static> {
    // OWASP's recommended Argon2id settings: 19 MiB, 2 passes, 1 lane.
    Argon2::new(Algorithm::Argon2id, Version::V0x13, Params::new(19 * 1024, 2, 1, None).expect("argon2 params"))
}

impl Hub {
    pub fn new(db: Db, db_path: PathBuf, open_registration: bool, max_connections: usize, max_per_ip: usize) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(Inner {
                db,
                sessions: HashMap::new(),
                by_user: HashMap::new(),
                per_ip: HashMap::new(),
                connections: 0,
                limits: HashMap::new(),
                unconfirmed: HashMap::new(),
            }),
            dirty: Notify::new(),
            hash_gate: Semaphore::new(1),
            next_session: AtomicU64::new(1),
            open_registration,
            max_connections,
            max_per_ip,
            db_path,
        })
    }

    pub fn stats(&self) -> (usize, usize, usize) {
        let i = self.inner.lock().unwrap();
        (i.db.users.len(), i.connections, i.sessions.len())
    }

    fn mark_dirty(&self) {
        self.dirty.notify_one();
    }

    /// Save shortly after changes, coalescing bursts into one write.
    pub async fn saver(self: Arc<Self>) {
        loop {
            self.dirty.notified().await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            if let Err(e) = self.save_now().await {
                tracing::error!("save database: {e:#}");
            }
        }
    }

    pub async fn save_now(&self) -> Result<()> {
        let bytes = self.inner.lock().unwrap().db.encode()?;
        let path = self.db_path.clone();
        tokio::task::spawn_blocking(move || db::write_atomic(&path, &bytes)).await?
    }

    // ------------------------------------------------------------ connections

    /// Admission control before the TLS handshake.
    pub fn admit(&self, ip: IpAddr) -> bool {
        let mut i = self.inner.lock().unwrap();
        let n = i.per_ip.get(&ip).copied().unwrap_or(0);
        if i.connections >= self.max_connections || n >= self.max_per_ip {
            return false;
        }
        i.connections += 1;
        *i.per_ip.entry(ip).or_default() += 1;
        true
    }

    pub fn release(&self, ip: IpAddr) {
        let mut i = self.inner.lock().unwrap();
        i.connections -= 1;
        if let Some(n) = i.per_ip.get_mut(&ip) {
            *n -= 1;
            if *n == 0 {
                i.per_ip.remove(&ip);
            }
        }
    }

    pub async fn serve(self: Arc<Self>, ws: WebSocketStream<TcpStream>, ip: IpAddr) -> Result<()> {
        let (mut sink, mut stream) = ws.split();

        // Version frame first, in the layout every version understands.
        let first = tokio::time::timeout(Duration::from_secs(10), next_binary(&mut stream)).await.context("version timeout")??;
        let Some((peer, _)) = om_proto::decode_hello_version(&first) else {
            let _ = sink.close().await;
            bail!("{ip}: no version frame");
        };
        let verdict = check_id_client_version(&peer);
        let reply = om_proto::HandshakeReply {
            host: our_id_version(),
            accepted: verdict.is_ok(),
            reason: verdict.clone().err().unwrap_or_default(),
        };
        sink.send(Message::Binary(om_proto::encode_handshake_reply(&reply).into())).await?;
        if verdict.is_err() {
            let _ = sink.close().await;
            bail!("{ip}: refused version {}", peer.app_version);
        }

        let first = tokio::time::timeout(Duration::from_secs(30), next_binary(&mut stream)).await.context("sign-in timeout")??;
        let first: IdRequest = om_proto::decode(&first)?;
        let (user, token, new_token) = match self.authenticate(ip, first).await {
            Ok(v) => v,
            Err(reason) => {
                let msg = om_proto::encode(&IdEvent::Refused { reason: reason.clone() })?;
                sink.send(Message::Binary(msg.into())).await?;
                let _ = sink.close().await;
                bail!("{ip}: {reason}");
            }
        };

        let sid = self.next_session.fetch_add(1, Ordering::Relaxed);
        let (tx, mut rx) = mpsc::unbounded_channel::<IdEvent>();
        let _ = tx.send(IdEvent::SignedIn { username: user.clone(), token: new_token });
        let probe = Arc::new(Probe::default());
        {
            let mut i = self.inner.lock().unwrap();
            let first_session = i.by_user.get(&user).is_none_or(|v| v.is_empty());
            // Back so soon? What the device had before may be a dead connection.
            i.check_others(&user, &token);
            i.sessions.insert(sid, Session { probe: probe.clone(), ..Session::new(user.clone(), token, tx.clone()) });
            i.by_user.entry(user.clone()).or_default().push(sid);
            let _ = tx.send(IdEvent::Friends(i.friend_list(&user)));
            let _ = tx.send(i.account_info(&user));
            if first_session {
                i.notify_friends_of(&user);
            }
        }
        tracing::debug!("{user} signed in from {ip} (session {sid})");

        // Writer: events, and pings.
        let ask = probe.clone();
        let writer = tokio::spawn(async move {
            let mut ping = tokio::time::interval(PING_EVERY);
            ping.tick().await;
            loop {
                let msg = tokio::select! {
                    ev = rx.recv() => match ev {
                        Some(ev) => {
                            let last = matches!(ev, IdEvent::SignedOut);
                            let Ok(b) = om_proto::encode(&ev) else { continue };
                            if sink.send(Message::Binary(b.into())).await.is_err() || last {
                                break;
                            }
                            continue;
                        }
                        None => break,
                    },
                    _ = ping.tick() => Message::Ping(Vec::new().into()),
                    _ = ask.ping.notified() => Message::Ping(Vec::new().into()),
                };
                if sink.send(msg).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        });

        let result = async {
            let mut until = tokio::time::Instant::now() + GONE_AFTER;
            let mut asked = false;
            loop {
                let next = tokio::select! {
                    biased;
                    // Signed out from elsewhere.
                    _ = tx.closed() => break,
                    m = tokio::time::timeout_at(until, stream.next()) => m,
                    _ = probe.expect.notified() => {
                        until = until.min(tokio::time::Instant::now() + ANSWER_WITHIN);
                        asked = true;
                        continue;
                    }
                };
                // Anything at all is an answer.
                if let Ok(Some(Ok(_))) = &next {
                    until = tokio::time::Instant::now() + GONE_AFTER;
                    if std::mem::take(&mut asked) {
                        if let Some(s) = self.inner.lock().unwrap().sessions.get_mut(&sid) {
                            s.asked_by.clear();
                        }
                    }
                }
                let msg = match next {
                    Err(_) => bail!("{user}: no response"),
                    Ok(None) | Ok(Some(Ok(Message::Close(_)))) => break,
                    Ok(Some(Err(e))) => return Err(e.into()),
                    Ok(Some(Ok(m))) => m,
                };
                let Message::Binary(b) = msg else { continue };
                let req: IdRequest = om_proto::decode(&b)?;
                if !self.inner.lock().unwrap().db.is_signed_in(&user, &token) {
                    break;
                }
                if let IdRequest::ChangePassword { .. } | IdRequest::NewRecoveryCode { .. } | IdRequest::ConfirmRecoveryCode { .. } = req {
                    if let Err(reason) = self.account(ip, &user, &token, req, &tx).await {
                        let _ = tx.send(IdEvent::AccountRefused { reason });
                    }
                    continue;
                }
                if !self.handle(sid, &user, req, &tx) {
                    break;
                }
            }
            anyhow::Ok(())
        }
        .await;

        {
            let mut i = self.inner.lock().unwrap();
            let gone = i.sessions.remove(&sid);
            for viewer in gone.iter().flat_map(|s| &s.asked_by).filter_map(|v| v.upgrade()) {
                let _ = viewer.send(IdEvent::Notice { message: offline(&user, gone.as_ref().and_then(|s| s.hosting.as_ref())) });
            }
            let was_hosting = gone.as_ref().is_some_and(|s| s.hosting.is_some());
            let last = match i.by_user.get_mut(&user) {
                Some(v) => {
                    v.retain(|&s| s != sid);
                    v.is_empty()
                }
                None => true,
            };
            if last {
                i.by_user.remove(&user);
            }
            if last || was_hosting {
                i.notify_friends_of(&user);
            }
            if was_hosting || gone.is_some_and(|s| s.name.is_some()) {
                i.push_devices(&user);
            }
        }
        drop(tx);
        // Let a final SignedOut reach the client.
        let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
        result
    }

    async fn authenticate(&self, ip: IpAddr, req: IdRequest) -> Result<(String, TokenHash, Option<String>), String> {
        match req {
            IdRequest::Resume { token } => {
                let mut i = self.inner.lock().unwrap();
                let (user, save) = i.db.resume(&token).ok_or("Your sign-in has expired. Sign in again.")?;
                drop(i);
                if save {
                    self.mark_dirty();
                }
                Ok((user, db::hash_token(&token), None))
            }
            IdRequest::Register { username, password } => {
                if !self.open_registration {
                    return Err("This server isn't accepting new accounts.".into());
                }
                let name = normalise_username(&username);
                check_username(&name)?;
                check_password(&password)?;
                {
                    let mut i = self.inner.lock().unwrap();
                    if i.db.users.contains_key(&name) {
                        return Err("That username is taken.".into());
                    }
                    let l = i.limit(ip);
                    if l.registrations >= REGISTRATIONS_PER_WINDOW {
                        return Err("Too many new accounts from your network. Try again later.".into());
                    }
                    l.registrations += 1;
                }
                let hash = self.hash(password).await?;
                let mut i = self.inner.lock().unwrap();
                if !i.db.create_user(&name, hash) {
                    return Err("That username is taken.".into());
                }
                let token = i.db.issue_token(&name);
                drop(i);
                self.mark_dirty();
                tracing::info!("new account '{name}'");
                Ok((name.clone(), db::hash_token(&token), Some(token)))
            }
            IdRequest::Login { username, password } => {
                let name = normalise_username(&username);
                let stored = {
                    let mut i = self.inner.lock().unwrap();
                    if i.limit(ip).login_fails >= LOGIN_FAILS_PER_WINDOW {
                        return Err("Too many failed sign-ins. Try again in a few minutes.".into());
                    }
                    i.db.users.get(&name).map(|u| u.hash.clone())
                };
                let ok = self.verify(password, stored.clone()).await;
                if !ok {
                    self.inner.lock().unwrap().limit(ip).login_fails += 1;
                    tokio::time::sleep(Duration::from_millis(800)).await;
                    return Err("Wrong username or password.".into());
                }
                let mut i = self.inner.lock().unwrap();
                if i.db.users.get(&name).map(|u| &u.hash) != stored.as_ref() {
                    return Err("Wrong username or password.".into()); // changed meanwhile
                }
                let token = i.db.issue_token(&name);
                drop(i);
                self.mark_dirty();
                Ok((name, db::hash_token(&token), Some(token)))
            }
            IdRequest::Recover { username, code, password } => self.recover(ip, &username, &code, password).await,
            _ => Err("Sign in first.".into()),
        }
    }

    /// A new password for someone with a code, their own or one from whoever
    /// runs the server.
    async fn recover(&self, ip: IpAddr, username: &str, code: &str, password: String) -> Result<(String, TokenHash, Option<String>), String> {
        let name = normalise_username(username);
        check_password(&password)?;
        if self.inner.lock().unwrap().limit(ip).login_fails >= LOGIN_FAILS_PER_WINDOW {
            return Err("Too many wrong codes. Try again in a few minutes.".into());
        }
        let code = db::hash_token(&normalise_code(code));
        let dir = self.db_path.parent().unwrap_or(std::path::Path::new(".")).to_path_buf();
        // `name` becomes part of a file's name: only ever a real account's.
        let (known, own) = {
            let i = self.inner.lock().unwrap();
            let u = i.db.users.get(&name);
            (u.is_some(), u.is_some_and(|u| u.recovery == Some(code)))
        };
        let reset = known && db::reset_matches(&dir, &name, &code);
        if !own && !reset {
            self.inner.lock().unwrap().limit(ip).login_fails += 1;
            tokio::time::sleep(Duration::from_millis(800)).await;
            // Doesn't say whether there's such an account.
            return Err("Wrong username or code. A code works once, and one from whoever runs the server for an hour.".into());
        }
        let hash = self.hash(password).await?;
        let token = {
            let mut i = self.inner.lock().unwrap();
            // Again: someone may have used it while we were busy.
            let used = if own { i.db.users.get(&name).is_some_and(|u| u.recovery == Some(code)) } else { db::reset_matches(&dir, &name, &code) && db::use_up_reset(&dir, &name) };
            let Some(u) = i.db.users.get_mut(&name).filter(|_| used) else { return Err("That code was used already.".into()) };
            (u.hash, u.recovery) = (hash, None);
            i.unconfirmed.remove(&name);
            let token = i.db.issue_token(&name);
            i.sign_out_others(&name, &db::hash_token(&token), "This account's password was reset, so you were signed out here.");
            token
        };
        self.save_or_retry().await;
        tracing::info!("'{name}' set a new password with a {} code", if own { "recovery" } else { "reset" });
        Ok((name, db::hash_token(&token), Some(token)))
    }

    /// Whoever holds a signed-in phone still has to know the password.
    async fn check_current(&self, ip: IpAddr, user: &str, password: String) -> Result<(), String> {
        let stored = {
            let mut i = self.inner.lock().unwrap();
            if i.limit(ip).login_fails >= LOGIN_FAILS_PER_WINDOW {
                return Err("Too many wrong passwords. Try again in a few minutes.".into());
            }
            i.db.users.get(user).map(|u| u.hash.clone())
        };
        if !self.verify(password, stored).await {
            self.inner.lock().unwrap().limit(ip).login_fails += 1;
            tokio::time::sleep(Duration::from_millis(800)).await;
            return Err("That isn't your current password.".into());
        }
        Ok(())
    }

    async fn account(&self, ip: IpAddr, user: &str, token: &TokenHash, req: IdRequest, tx: &mpsc::UnboundedSender<IdEvent>) -> Result<(), String> {
        let gone = || "You've been signed out.".to_string();
        match req {
            IdRequest::ChangePassword { old, new } => {
                check_password(&new)?;
                self.check_current(ip, user, old).await?;
                let hash = self.hash(new).await?;
                {
                    let mut i = self.inner.lock().unwrap();
                    if !i.db.is_signed_in(user, token) {
                        return Err(gone());
                    }
                    i.db.users.get_mut(user).ok_or_else(gone)?.hash = hash;
                    i.sign_out_others(user, token, "This account's password was changed, so you were signed out here.");
                }
                self.save_or_retry().await;
                let _ = tx.send(IdEvent::PasswordChanged);
            }
            IdRequest::NewRecoveryCode { password } => {
                self.check_current(ip, user, password).await?;
                let code = db::new_code();
                self.inner.lock().unwrap().unconfirmed.insert(user.into(), db::hash_token(&code));
                let _ = tx.send(IdEvent::RecoveryCode { code });
            }
            IdRequest::ConfirmRecoveryCode { code } => {
                {
                    let mut i = self.inner.lock().unwrap();
                    let hash = db::hash_token(&normalise_code(&code));
                    if !i.db.is_signed_in(user, token) || i.unconfirmed.get(user) != Some(&hash) {
                        return Err("That code can't be used any more. Make a new one.".into());
                    }
                    i.unconfirmed.remove(user);
                    i.db.users.get_mut(user).ok_or_else(gone)?.recovery = Some(hash);
                }
                self.save_or_retry().await;
                let i = self.inner.lock().unwrap();
                for s in i.sessions.values().filter(|s| s.user == user) {
                    let _ = s.tx.send(i.account_info(user));
                    // Nobody should be able to make one unnoticed.
                    if s.token != *token {
                        let _ = s.tx.send(IdEvent::Notice { message: "A new recovery code was made for this account on another device. If that wasn't you, change your password and make a new code.".into() });
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Before saying a password or code counts from now on.
    async fn save_or_retry(&self) {
        if let Err(e) = self.save_now().await {
            tracing::error!("save database: {e:#}");
            self.mark_dirty();
        }
    }

    async fn hash(&self, password: String) -> Result<String, String> {
        let _permit = self.hash_gate.acquire().await.map_err(|_| "server shutting down")?;
        tokio::task::spawn_blocking(move || {
            let salt = new_salt();
            argon().hash_password(password.as_bytes(), &salt).map(|h| h.to_string())
        })
        .await
        .map_err(|_| "server error".to_string())?
        .map_err(|e| format!("server error: {e}"))
    }

    /// Unknown users still cost a full hash, so timing doesn't reveal who exists.
    async fn verify(&self, password: String, stored: Option<String>) -> bool {
        let Ok(_permit) = self.hash_gate.acquire().await else { return false };
        tokio::task::spawn_blocking(move || {
            let dummy;
            let phc = match &stored {
                Some(s) => s.as_str(),
                None => {
                    dummy = argon()
                        .hash_password(b"not-a-real-password", &new_salt())
                        .map(|h| h.to_string())
                        .unwrap_or_default();
                    &dummy
                }
            };
            let ok = PasswordHash::new(phc).is_ok_and(|h| argon().verify_password(password.as_bytes(), &h).is_ok());
            ok && stored.is_some()
        })
        .await
        .unwrap_or(false)
    }

    /// Returns false to end the connection.
    fn handle(&self, sid: u64, user: &str, req: IdRequest, tx: &mpsc::UnboundedSender<IdEvent>) -> bool {
        let notice = |m: String| {
            let _ = tx.send(IdEvent::Notice { message: m });
        };
        let mut i = self.inner.lock().unwrap();
        match req {
            IdRequest::Register { .. } | IdRequest::Login { .. } | IdRequest::Resume { .. } | IdRequest::Recover { .. } => {
                notice("You're already signed in.".into());
            }
            IdRequest::Logout => {
                let token = i.sessions.get(&sid).map(|s| s.token);
                if let Some(t) = token {
                    i.db.revoke(user, &t);
                }
                self.mark_dirty();
                let _ = tx.send(IdEvent::SignedOut);
                return false;
            }
            IdRequest::AddFriend { username } => {
                let other = normalise_username(&username);
                match i.db.add_friend(user, &other) {
                    Ok(outcome) => {
                        self.mark_dirty();
                        i.push_lists([user, other.as_str()]);
                        if outcome == FriendOutcome::NowFriends {
                            tracing::debug!("{user} and {other} are now friends");
                        }
                    }
                    Err(m) => notice(m),
                }
            }
            IdRequest::RemoveFriend { username } => {
                let other = normalise_username(&username);
                if i.db.remove_friend(user, &other) {
                    self.mark_dirty();
                    i.push_lists([user, other.as_str()]);
                }
            }
            IdRequest::Hosting(ad) => {
                let ad = ad.map(|mut a| {
                    a.name = tidy(&a.name, MAX_MACHINE_NAME);
                    a.fingerprint = tidy(&a.fingerprint, 128);
                    a.lan.truncate(8);
                    a.public = a.public.filter(|p| !p.ip().is_unspecified());
                    a
                });
                if let Some(s) = i.sessions.get_mut(&sid) {
                    // New addresses are nobody's business until they connect.
                    let seen = |a: &Option<HostAd>| a.as_ref().map(|a| (a.name.clone(), a.fingerprint.clone(), a.accepts_friends));
                    let news = seen(&s.hosting) != seen(&ad);
                    s.hosting = ad;
                    if news {
                        i.notify_friends_of(user);
                        i.push_devices(user);
                    }
                }
            }
            IdRequest::Here { name } => {
                let name = tidy(&name, MAX_MACHINE_NAME);
                if let Some(s) = i.sessions.get_mut(&sid).filter(|s| s.name.as_ref() != Some(&name)) {
                    s.name = Some(name);
                    i.push_devices(user);
                }
            }
            IdRequest::Connect { username, machine, from } => {
                let other = normalise_username(&username);
                if let Err(m) = i.introduce(tx, user, &other, machine, None, from.as_slice()) {
                    notice(m);
                }
            }
            IdRequest::Reach { username, machine, name, from } => {
                let other = normalise_username(&username);
                if let Err(m) = i.introduce(tx, user, &other, machine, Some(&name), &from) {
                    notice(m);
                }
            }
            // `account` has these.
            IdRequest::ChangePassword { .. } | IdRequest::NewRecoveryCode { .. } | IdRequest::ConfirmRecoveryCode { .. } => {}
        }
        true
    }
}

/// Names come from apps, and are passed on to others.
fn tidy(s: &str, most: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(most).collect()
}

fn offline(user: &str, ad: Option<&HostAd>) -> String {
    match ad {
        Some(ad) => format!("{user}'s {} just went offline.", ad.name),
        None => "That computer just went offline.".into(),
    }
}

impl Inner {
    /// Make sure of the device's other connections.
    fn check_others(&self, user: &str, token: &TokenHash) {
        for s in self.by_user.get(user).into_iter().flatten().filter_map(|sid| self.sessions.get(sid)) {
            if s.token == *token {
                s.check();
            }
        }
    }

    /// What `user` shares, by connection. A device that reconnected counts once,
    /// though its old connection may take a moment to be missed.
    fn machines(&self, user: &str) -> Vec<(u64, &HostAd)> {
        let mut found: Vec<(u64, &TokenHash, &HostAd)> = Vec::new();
        for sid in self.by_user.get(user).into_iter().flatten() {
            let Some(s) = self.sessions.get(sid) else { continue };
            let Some(ad) = &s.hosting else { continue };
            found.retain(|(_, token, old)| *token != &s.token || old.fingerprint != ad.fingerprint);
            found.push((*sid, &s.token, ad));
        }
        found.into_iter().map(|(sid, _, ad)| (sid, ad)).collect()
    }

    fn account_info(&self, user: &str) -> IdEvent {
        IdEvent::AccountInfo { has_recovery: self.db.users.get(user).is_some_and(|u| u.recovery.is_some()) }
    }

    /// Every device but the one signed in with `keep`.
    fn sign_out_others(&mut self, user: &str, keep: &TokenHash, why: &str) {
        self.db.revoke_others(user, keep);
        for s in self.sessions.values().filter(|s| s.user == user && s.token != *keep) {
            let _ = s.tx.send(IdEvent::Notice { message: why.into() });
            let _ = s.tx.send(IdEvent::SignedOut);
        }
    }

    fn limit(&mut self, ip: IpAddr) -> &mut Limit {
        if self.limits.len() > 10_000 {
            self.limits.retain(|_, l| l.since.elapsed() < LIMIT_WINDOW);
        }
        let l = self.limits.entry(ip).or_insert_with(|| Limit { since: Instant::now(), login_fails: 0, registrations: 0 });
        if l.since.elapsed() >= LIMIT_WINDOW {
            *l = Limit { since: Instant::now(), login_fails: 0, registrations: 0 };
        }
        l
    }

    fn friend_list(&self, user: &str) -> FriendList {
        let Some(u) = self.db.users.get(user) else { return FriendList::default() };
        let friends = u
            .friends
            .iter()
            .map(|f| {
                let machines = self.machines(f).into_iter().map(|(id, ad)| Machine { id, name: ad.name.clone(), accepts_friends: ad.accepts_friends }).collect();
                Friend { username: f.clone(), online: self.by_user.get(f).is_some_and(|s| !s.is_empty()), machines }
            })
            .collect();
        FriendList { friends, incoming: u.incoming.iter().cloned().collect(), outgoing: u.outgoing.iter().cloned().collect() }
    }

    /// Send fresh friend lists to every connection of these users.
    fn push_lists<'a>(&self, users: impl IntoIterator<Item = &'a str>) {
        let mut seen = HashSet::new();
        for u in users {
            if !seen.insert(u) {
                continue;
            }
            let Some(sids) = self.by_user.get(u) else { continue };
            let list = self.friend_list(u);
            for sid in sids {
                if let Some(s) = self.sessions.get(sid) {
                    let _ = s.tx.send(IdEvent::Friends(list.clone()));
                }
            }
        }
    }

    /// `user` came online, went offline, or started/stopped hosting.
    fn notify_friends_of(&self, user: &str) {
        if let Some(u) = self.db.users.get(user) {
            let friends: Vec<&str> = u.friends.iter().map(String::as_str).collect();
            self.push_lists(friends);
        }
    }

    /// The other devices of `user`'s, seen from the one signed in with `token`.
    /// A device has several connections, all with its own token.
    fn devices(&self, user: &str, token: &TokenHash) -> Vec<MyDevice> {
        let mut found: HashMap<TokenHash, (Option<&str>, Option<(u64, &HostAd)>)> = HashMap::new();
        for sid in self.by_user.get(user).map(Vec::as_slice).unwrap_or_default() {
            let Some(s) = self.sessions.get(sid).filter(|s| s.token != *token) else { continue };
            let d = found.entry(s.token).or_default();
            d.0 = s.name.as_deref().or(d.0);
            d.1 = s.hosting.as_ref().map(|ad| (*sid, ad)).or(d.1);
        }
        let mut list: Vec<_> = found
            .into_values()
            .filter_map(|(name, ad)| {
                let name = ad.map(|(_, ad)| ad.name.as_str()).or(name).filter(|n| !n.is_empty())?;
                Some(MyDevice { name: name.into(), shared: ad.map(|(machine, ad)| MyShared { machine, fingerprint: ad.fingerprint.clone() }) })
            })
            .collect();
        list.sort_by_cached_key(|d| (d.name.to_lowercase(), d.shared.as_ref().map(|s| s.machine)));
        list
    }

    /// Tell `user`'s devices about each other, those that asked to know.
    fn push_devices(&self, user: &str) {
        for sid in self.by_user.get(user).map(Vec::as_slice).unwrap_or_default() {
            if let Some(s) = self.sessions.get(sid).filter(|s| s.name.is_some()) {
                let _ = s.tx.send(IdEvent::MyDevices(self.devices(user, &s.token)));
            }
        }
    }

    /// Tell both sides about each other, and make sure the host is really there.
    fn introduce(&mut self, tx: &mpsc::UnboundedSender<IdEvent>, viewer: &str, host_user: &str, machine: u64, name: Option<&str>, from: &[SocketAddr]) -> Result<(), String> {
        if viewer != host_user && !self.db.are_friends(viewer, host_user) {
            return Err(format!("You and {host_user} aren't friends."));
        }
        let shared = self.machines(host_user);
        let named = || {
            let mut same = shared.iter().filter(|(_, ad)| Some(ad.name.as_str()) == name);
            // Two with the same name can't be told apart.
            same.next().filter(|_| same.next().is_none())
        };
        let gone = || match name {
            Some(n) if !n.is_empty() => format!("{host_user} isn't sharing {n} right now."),
            _ => format!("{host_user} isn't sharing that computer any more."),
        };
        let machine = shared.iter().find(|(id, _)| *id == machine).or_else(named).ok_or_else(gone)?.0;
        let host = self.sessions.get_mut(&machine).ok_or_else(gone)?;
        let ad = host.hosting.as_ref().ok_or_else(gone)?;
        if !ad.accepts_friends {
            return Err(format!("{host_user} only accepts connections with their password on {}.", ad.name));
        }
        let public = from.iter().copied().find(|a| a.is_ipv4() && is_public(a.ip()));
        let same_network = matches!((public, ad.public), (Some(a), Some(b)) if a.ip() == b.ip());
        let ticket = db::random_hex(16);
        // Older apps only know the one address, which they look for as they send it.
        let first = public.or(from.first().copied());
        // Its own network's addresses mean something else on another.
        let also: Vec<_> = from.iter().copied().take(MAX_FROM).filter(|a| Some(*a) != first && (same_network || is_public(a.ip()))).collect();
        let mut told = host.tx.send(IdEvent::Incoming { ticket: ticket.clone(), from: viewer.to_string(), addr: first });
        if !also.is_empty() {
            told = told.and(host.tx.send(IdEvent::AlsoFrom { addrs: also }));
        }
        told.map_err(|_| offline(host_user, Some(ad)))?;

        // Behind the same router: the LAN addresses work and the public one may
        // not (many routers can't loop back). Otherwise public first.
        let (near, far): (Vec<_>, Vec<_>) = ad.lan.iter().copied().partition(|a| !is_public(a.ip()));
        let mut candidates = Vec::new();
        if same_network {
            candidates.extend(near.iter().copied());
        }
        candidates.extend(ad.public);
        candidates.extend(ad.forwarded);
        candidates.extend(far);
        if !same_network {
            candidates.extend(near);
        }
        let mut seen = HashSet::new();
        candidates.retain(|a| seen.insert(*a));
        tracing::debug!("introducing {viewer} to {host_user}'s {}", ad.name);
        let _ = tx.send(IdEvent::Route { ticket, fingerprint: ad.fingerprint.clone(), host_name: ad.name.clone(), candidates });
        // It may have vanished without a word (asleep, unplugged). If it doesn't
        // answer, whoever asks hears so, and so do its friends.
        host.asked_by.retain(|v| v.strong_count() > 0);
        host.asked_by.push(tx.downgrade());
        host.check();
        Ok(())
    }
}

/// The next binary message, skipping control frames.
async fn next_binary<S>(stream: &mut S) -> Result<Vec<u8>>
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    loop {
        match stream.next().await {
            Some(Ok(Message::Binary(b))) => return Ok(b.to_vec()),
            Some(Ok(Message::Close(_))) | None => bail!("closed"),
            Some(Ok(_)) => {}
            Some(Err(e)) => return Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IP: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
    const OLD: &str = "the old password";
    const NEW: &str = "the new password";

    struct Test {
        hub: Arc<Hub>,
        dir: PathBuf,
    }

    impl Drop for Test {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    type In = (String, TokenHash, mpsc::UnboundedReceiver<IdEvent>, mpsc::UnboundedSender<IdEvent>);

    impl Test {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("om-hub-test-{}", db::random_hex(4)));
            std::fs::create_dir_all(&dir).unwrap();
            Self { hub: Hub::new(Db::default(), dir.join("identity.db"), true, 10, 10), dir }
        }

        async fn enter(&self, req: IdRequest) -> Result<In, String> {
            let (user, token, _) = self.hub.authenticate(IP, req).await?;
            let (tx, rx) = mpsc::unbounded_channel();
            let id = self.hub.next_session.fetch_add(1, Ordering::Relaxed);
            let mut i = self.hub.inner.lock().unwrap();
            i.sessions.insert(id, Session::new(user.clone(), token, tx.clone()));
            i.by_user.entry(user.clone()).or_default().push(id);
            drop(i);
            Ok((user, token, rx, tx))
        }

        async fn login(&self, password: &str) -> Result<In, String> {
            self.enter(IdRequest::Login { username: "odin".into(), password: password.into() }).await
        }

        async fn register(&self) -> In {
            self.enter(IdRequest::Register { username: "odin".into(), password: OLD.into() }).await.unwrap()
        }

        async fn recover(&self, name: &str, code: &str) -> Result<In, String> {
            self.enter(IdRequest::Recover { username: name.into(), code: code.into(), password: NEW.into() }).await
        }

        async fn ask(&self, who: &mut In, req: IdRequest) -> Result<Option<IdEvent>, String> {
            self.hub.account(IP, &who.0, &who.1, req, &who.3).await?;
            Ok(who.2.try_recv().ok())
        }

        async fn code(&self, who: &mut In) -> String {
            match self.ask(who, IdRequest::NewRecoveryCode { password: OLD.into() }).await {
                Ok(Some(IdEvent::RecoveryCode { code })) => code,
                other => panic!("{other:?}"),
            }
        }

        fn signed_in(&self, who: &In) -> bool {
            self.hub.inner.lock().unwrap().db.is_signed_in(&who.0, &who.1)
        }
    }

    #[tokio::test]
    async fn a_recovery_code_works_once_and_signs_everyone_out() {
        let t = Test::new();
        let mut odin = t.register().await;
        let code = t.code(&mut odin).await;
        // Not before it's confirmed, in case nobody saw it.
        assert!(t.recover("odin", &code).await.is_err());
        let got = t.ask(&mut odin, IdRequest::ConfirmRecoveryCode { code: show_code(&code) }).await;
        assert_eq!(got, Ok(Some(IdEvent::AccountInfo { has_recovery: true })));
        // On disk, only its hash.
        let saved = std::fs::read(t.dir.join("identity.db")).unwrap();
        assert!(!saved.windows(code.len()).any(|w| w == code.as_bytes()));

        // Typed by hand.
        let typed = show_code(&code).to_lowercase().replace('-', " ");
        let back = t.recover(" Odin", &typed).await.unwrap();
        assert!(t.signed_in(&back) && !t.signed_in(&odin));
        assert!(matches!(odin.2.try_recv(), Ok(IdEvent::Notice { .. })));
        assert_eq!(odin.2.try_recv(), Ok(IdEvent::SignedOut));
        assert!(t.recover("odin", &code).await.is_err());
        assert!(t.login(OLD).await.is_err());
        assert!(t.login(NEW).await.is_ok());
    }

    #[tokio::test]
    async fn a_reset_code_from_the_server_works_once() {
        let t = Test::new();
        let mut odin = t.register().await;
        let own = t.code(&mut odin).await;
        t.ask(&mut odin, IdRequest::ConfirmRecoveryCode { code: own.clone() }).await.unwrap();
        let code = db::new_code();
        db::write_reset(&t.dir, "odin", &code).unwrap();
        assert!(t.recover("thor", &code).await.is_err());
        assert!(t.recover("odin", &code).await.is_ok());
        assert!(t.recover("odin", &code).await.is_err());
        // The lost recovery code may be in someone else's hands.
        assert!(t.recover("odin", &own).await.is_err());
        assert!(t.login(NEW).await.is_ok());
    }

    #[tokio::test]
    async fn changing_a_password_takes_the_old_one() {
        let t = Test::new();
        let mut here = t.register().await;
        let mut there = t.login(OLD).await.unwrap();
        let change = |old: &str, new: &str| IdRequest::ChangePassword { old: old.into(), new: new.into() };
        assert!(t.ask(&mut here, change(NEW, NEW)).await.is_err());
        assert!(t.ask(&mut here, change(OLD, "short")).await.is_err());
        assert_eq!(t.ask(&mut here, change(OLD, NEW)).await, Ok(Some(IdEvent::PasswordChanged)));
        assert!(t.signed_in(&here) && !t.signed_in(&there));
        // Whoever was signed out can't go on meanwhile.
        assert!(t.ask(&mut there, change(NEW, OLD)).await.is_err());
        assert!(t.login(OLD).await.is_err());
        assert!(t.login(NEW).await.is_ok());
    }

    #[tokio::test]
    async fn an_accounts_devices_see_each_other() {
        let t = Test::new();
        let mut pc = t.register().await;
        let mut phone = t.login(OLD).await.unwrap();
        let mut thor = t.enter(IdRequest::Register { username: "thor".into(), password: OLD.into() }).await.unwrap();
        let session = |who: &In| *t.hub.inner.lock().unwrap().sessions.iter().find(|(_, s)| s.tx.same_channel(&who.3)).unwrap().0;
        let (pc_id, phone_id, thor_id) = (session(&pc), session(&phone), session(&thor));
        let say = |id: u64, who: &In, req: IdRequest| assert!(t.hub.handle(id, &who.0, req, &who.3));
        let last = |who: &mut In| std::iter::from_fn(|| who.2.try_recv().ok()).last();

        say(thor_id, &thor, IdRequest::Here { name: "THOR".into() });
        assert_eq!(last(&mut thor), Some(IdEvent::MyDevices(vec![])));
        // Nothing for an app that hasn't asked: it may not know the message.
        say(phone_id, &phone, IdRequest::Here { name: "Pixel".into() });
        assert_eq!(last(&mut phone), Some(IdEvent::MyDevices(vec![])));
        assert_eq!(last(&mut pc), None);

        // Another connection of the same device, for hosting, is one device.
        let ad = HostAd { name: "PC".into(), fingerprint: "FP".into(), lan: vec!["192.168.1.2:47800".parse().unwrap()], public: None, forwarded: None, accepts_friends: true };
        say(pc_id, &pc, IdRequest::Here { name: "PC".into() });
        assert_eq!(last(&mut pc), Some(IdEvent::MyDevices(vec![MyDevice { name: "Pixel".into(), shared: None }])));
        let mut hosting = t.enter(IdRequest::Login { username: "odin".into(), password: OLD.into() }).await.unwrap();
        let hosting_id = session(&hosting);
        t.hub.inner.lock().unwrap().sessions.get_mut(&hosting_id).unwrap().token = pc.1;
        say(hosting_id, &hosting, IdRequest::Hosting(Some(ad)));
        let shared = MyShared { machine: hosting_id, fingerprint: "FP".into() };
        assert_eq!(last(&mut phone), Some(IdEvent::MyDevices(vec![MyDevice { name: "PC".into(), shared: Some(shared) }])));
        // It isn't listed for itself, nor for others.
        assert_eq!(last(&mut pc), Some(IdEvent::MyDevices(vec![MyDevice { name: "Pixel".into(), shared: None }])));
        assert_eq!(last(&mut thor), None);

        // One's own can be reached without being friends; others can't.
        let to = |user: &str| IdRequest::Connect { username: user.into(), machine: hosting_id, from: None };
        say(phone_id, &phone, to("odin"));
        assert!(matches!(last(&mut phone), Some(IdEvent::Route { .. })));
        assert!(matches!(last(&mut hosting), Some(IdEvent::Incoming { from, .. }) if from == "odin"));
        say(thor_id, &thor, to("odin"));
        assert!(matches!(last(&mut thor), Some(IdEvent::Notice { .. })));
        say(thor_id, &thor, to("thor"));
        assert!(matches!(last(&mut thor), Some(IdEvent::Notice { .. })));
        assert_eq!(last(&mut hosting), None);
    }

    fn ad(name: &str, fingerprint: &str) -> HostAd {
        HostAd { name: name.into(), fingerprint: fingerprint.into(), lan: vec!["192.168.1.2:47800".parse().unwrap(), "[2a00::2]:47800".parse().unwrap()], public: Some("81.2.69.160:47800".parse().unwrap()), forwarded: None, accepts_friends: true }
    }

    /// Two friends, and the connection each has.
    async fn friends(t: &Test) -> ((u64, In), (u64, In)) {
        let mut both = Vec::new();
        for name in ["odin", "thor"] {
            let who = t.enter(IdRequest::Register { username: name.into(), password: OLD.into() }).await.unwrap();
            both.push((t.hub.next_session.load(Ordering::Relaxed) - 1, who));
        }
        let mut i = t.hub.inner.lock().unwrap();
        i.db.add_friend("odin", "thor").unwrap();
        i.db.add_friend("thor", "odin").unwrap();
        drop(i);
        let thor = both.pop().unwrap();
        (both.pop().unwrap(), thor)
    }

    fn heard(who: &mut In) -> Vec<IdEvent> {
        std::iter::from_fn(|| who.2.try_recv().ok()).collect()
    }

    #[tokio::test]
    async fn friends_hear_only_what_they_can_see() {
        let t = Test::new();
        let ((pc, odin), (_, mut thor)) = friends(&t).await;
        let host = |ad: HostAd| assert!(t.hub.handle(pc, "odin", IdRequest::Hosting(Some(ad)), &odin.3));
        host(ad("PC", "FP"));
        assert_eq!(heard(&mut thor).len(), 1);
        host(HostAd { public: Some("81.2.69.161:1".parse().unwrap()), ..ad("PC", "FP") });
        assert_eq!(heard(&mut thor), []);
        // Cutting this one short in bytes would split a letter.
        host(ad(&"\u{e9}".repeat(100), "FP"));
        assert!(matches!(&heard(&mut thor)[..], [IdEvent::Friends(l)] if l.friends[0].machines[0].name.chars().count() == MAX_MACHINE_NAME));
    }

    #[tokio::test]
    async fn a_machine_that_reconnected_is_found_by_name() {
        let t = Test::new();
        let ((old, mut odin), (viewer, mut thor)) = friends(&t).await;
        assert!(t.hub.handle(old, "odin", IdRequest::Hosting(Some(ad("PC", "FP"))), &odin.3));
        // The same device again, while its old connection hasn't been missed yet.
        let mut again = t.login(OLD).await.unwrap();
        let new = t.hub.next_session.load(Ordering::Relaxed) - 1;
        t.hub.inner.lock().unwrap().sessions.get_mut(&new).unwrap().token = odin.1;
        assert!(t.hub.handle(new, "odin", IdRequest::Hosting(Some(ad("PC", "FP"))), &again.3));
        let seen = heard(&mut thor);
        assert!(matches!(seen.last(), Some(IdEvent::Friends(l)) if l.friends[0].machines.iter().map(|m| m.id).collect::<Vec<_>>() == [new]), "{seen:?}");
        heard(&mut again);
        heard(&mut odin);

        let from: Vec<SocketAddr> = ["9.9.9.9:5", "[2a00::9]:5", "192.168.7.7:5"].map(|a| a.parse().unwrap()).into();
        let reach = |name: &str| IdRequest::Reach { username: "Odin".into(), machine: old, name: name.into(), from: from.clone() };
        assert!(t.hub.handle(viewer, "thor", reach("PC"), &thor.3));
        let told = heard(&mut again);
        assert!(matches!(&told[..], [IdEvent::Incoming { addr, .. }, IdEvent::AlsoFrom { addrs }] if *addr == Some(from[0]) && *addrs == [from[1]]), "{told:?}");
        assert_eq!(heard(&mut odin), []);
        // What works from anywhere comes before what only works at home.
        let route = heard(&mut thor);
        assert!(matches!(&route[..], [IdEvent::Route { candidates, .. }] if *candidates == ["81.2.69.160:47800", "[2a00::2]:47800", "192.168.1.2:47800"].map(|a| a.parse().unwrap())), "{route:?}");
        assert!(t.hub.handle(viewer, "thor", reach("Laptop"), &thor.3));
        assert!(matches!(&heard(&mut thor)[..], [IdEvent::Notice { .. }]));
    }

    type Client = WebSocketStream<TcpStream>;

    /// Over a real connection.
    async fn connect(t: &Test, listener: &tokio::net::TcpListener, req: IdRequest) -> Client {
        let addr = listener.local_addr().unwrap();
        let (client, server) = tokio::join!(TcpStream::connect(addr), listener.accept());
        let (hub, server) = (t.hub.clone(), server.unwrap().0);
        tokio::spawn(async move { hub.serve(tokio_tungstenite::accept_async(server).await.unwrap(), IP).await });
        let (mut ws, _) = tokio_tungstenite::client_async(format!("ws://{addr}/v1"), client.unwrap()).await.unwrap();
        ws.send(Message::Binary(om_proto::encode_hello_version(&our_id_client_version()).into())).await.unwrap();
        next_binary(&mut ws).await.unwrap();
        say(&mut ws, req).await;
        ws
    }

    async fn say(ws: &mut Client, req: IdRequest) {
        ws.send(Message::Binary(om_proto::encode(&req).unwrap().into())).await.unwrap();
    }

    /// Reads until something is it.
    async fn until(ws: &mut Client, it: impl Fn(&IdEvent) -> bool) -> IdEvent {
        loop {
            let ev = om_proto::decode(&next_binary(ws).await.unwrap()).unwrap();
            if it(&ev) {
                return ev;
            }
        }
    }

    #[tokio::test]
    async fn a_pc_that_vanished_is_missed_when_someone_connects() {
        let t = Test::new();
        drop(friends(&t).await);
        {
            let mut i = t.hub.inner.lock().unwrap();
            i.sessions.clear();
            i.by_user.clear();
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let login = |name: &str| IdRequest::Login { username: name.into(), password: OLD.into() };
        let mut pc = connect(&t, &listener, login("odin")).await;
        say(&mut pc, IdRequest::Hosting(Some(ad("PC", "FP")))).await;
        until(&mut pc, |e| matches!(e, IdEvent::AccountInfo { .. })).await;
        let mut thor = connect(&t, &listener, login("thor")).await;
        let online = |e: &IdEvent| matches!(e, IdEvent::Friends(l) if l.friends[0].online && !l.friends[0].machines.is_empty());
        let IdEvent::Friends(list) = until(&mut thor, online).await else { unreachable!() };
        let machine = list.friends[0].machines[0].id;
        let connect_to = || IdRequest::Connect { username: "odin".into(), machine, from: None };

        // There, and says so (reading is what answers).
        say(&mut thor, connect_to()).await;
        until(&mut thor, |e| matches!(e, IdEvent::Route { .. })).await;
        assert!(tokio::time::timeout(ANSWER_WITHIN + Duration::from_secs(1), async {
            tokio::select! {
                _ = async { loop { let _ = pc.next().await; } } => {}
                e = until(&mut thor, |_| true) => panic!("{e:?}"),
            }
        })
        .await
        .is_err());

        // Still connected, as far as anyone can tell, but nobody's home.
        let since = Instant::now();
        say(&mut thor, connect_to()).await;
        until(&mut thor, |e| matches!(e, IdEvent::Route { .. })).await;
        let IdEvent::Notice { message } = until(&mut thor, |e| matches!(e, IdEvent::Notice { .. })).await else { unreachable!() };
        assert_eq!(message, "odin's PC just went offline.");
        until(&mut thor, |e| matches!(e, IdEvent::Friends(l) if !l.friends[0].online)).await;
        assert!(since.elapsed() < ANSWER_WITHIN + Duration::from_secs(2));
    }

    #[tokio::test]
    async fn guessing_is_stopped() {
        tokio::time::pause();
        let t = Test::new();
        let mut odin = t.register().await;
        let code = t.code(&mut odin).await;
        t.ask(&mut odin, IdRequest::ConfirmRecoveryCode { code: code.clone() }).await.unwrap();
        let mut said = HashSet::new();
        for n in 0..LOGIN_FAILS_PER_WINDOW {
            // The same words, whether or not there's such an account.
            said.insert(t.recover(if n % 2 == 0 { "odin" } else { "../nobody" }, &db::new_code()).await.err().unwrap());
        }
        assert_eq!(said.len(), 1);
        assert!(t.recover("odin", &code).await.err().unwrap().starts_with("Too many"));
        assert!(t.login(OLD).await.is_err());
    }
}
