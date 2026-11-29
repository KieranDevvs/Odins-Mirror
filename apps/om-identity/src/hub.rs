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
const PING_EVERY: Duration = Duration::from_secs(30);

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
}

struct Session {
    user: String,
    token: TokenHash,
    tx: mpsc::UnboundedSender<IdEvent>,
    hosting: Option<HostAd>,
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
        {
            let mut i = self.inner.lock().unwrap();
            let first_session = i.by_user.get(&user).is_none_or(|v| v.is_empty());
            i.sessions.insert(sid, Session { user: user.clone(), token, tx: tx.clone(), hosting: None });
            i.by_user.entry(user.clone()).or_default().push(sid);
            let _ = tx.send(IdEvent::Friends(i.friend_list(&user)));
            if first_session {
                i.notify_friends_of(&user);
            }
        }
        tracing::debug!("{user} signed in from {ip} (session {sid})");

        // Writer: events, plus a ping every 30 s. Proxies drop idle WebSockets
        // (Cloudflare after 100 s) and the pongs tell us the client is alive.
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
                };
                if sink.send(msg).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        });

        let result = async {
            loop {
                // Silence for three pings: the client (or the path to it) is gone.
                let msg = match tokio::time::timeout(PING_EVERY * 3, stream.next()).await {
                    Err(_) => bail!("{user}: no response"),
                    Ok(None) | Ok(Some(Ok(Message::Close(_)))) => break,
                    Ok(Some(Err(e))) => return Err(e.into()),
                    Ok(Some(Ok(m))) => m,
                };
                let Message::Binary(b) = msg else { continue };
                let req: IdRequest = om_proto::decode(&b)?;
                if !self.handle(sid, &user, req, &tx) {
                    break;
                }
            }
            anyhow::Ok(())
        }
        .await;

        {
            let mut i = self.inner.lock().unwrap();
            let was_hosting = i.sessions.remove(&sid).is_some_and(|s| s.hosting.is_some());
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
                let user = i.db.resume(&token).ok_or("Your sign-in has expired. Sign in again.")?;
                drop(i);
                self.mark_dirty();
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
                let ok = self.verify(password, stored).await;
                if !ok {
                    self.inner.lock().unwrap().limit(ip).login_fails += 1;
                    tokio::time::sleep(Duration::from_millis(800)).await;
                    return Err("Wrong username or password.".into());
                }
                let mut i = self.inner.lock().unwrap();
                let token = i.db.issue_token(&name);
                drop(i);
                self.mark_dirty();
                Ok((name, db::hash_token(&token), Some(token)))
            }
            _ => Err("Sign in first.".into()),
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
            IdRequest::Register { .. } | IdRequest::Login { .. } | IdRequest::Resume { .. } => {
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
                    a.name.truncate(MAX_MACHINE_NAME);
                    a.fingerprint.truncate(128);
                    a.lan.truncate(8);
                    a.public = a.public.filter(|p| !p.ip().is_unspecified());
                    a
                });
                if let Some(s) = i.sessions.get_mut(&sid) {
                    if s.hosting != ad {
                        s.hosting = ad;
                        i.notify_friends_of(user);
                    }
                }
            }
            IdRequest::Connect { username, machine, from } => {
                let other = normalise_username(&username);
                match i.introduce(user, &other, machine, from) {
                    Ok(route) => {
                        let _ = tx.send(route);
                    }
                    Err(m) => notice(m),
                }
            }
        }
        true
    }
}

impl Inner {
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
                let sessions = self.by_user.get(f).map(Vec::as_slice).unwrap_or_default();
                let machines = sessions
                    .iter()
                    .filter_map(|sid| {
                        let s = self.sessions.get(sid)?;
                        let ad = s.hosting.as_ref()?;
                        Some(Machine { id: *sid, name: ad.name.clone(), accepts_friends: ad.accepts_friends })
                    })
                    .collect();
                Friend { username: f.clone(), online: !sessions.is_empty(), machines }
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

    fn introduce(&self, viewer: &str, host_user: &str, machine: u64, from: Option<SocketAddr>) -> Result<IdEvent, String> {
        if !self.db.are_friends(viewer, host_user) {
            return Err(format!("You and {host_user} aren't friends."));
        }
        let gone = || format!("{host_user} isn't sharing that computer any more.");
        let host = self.sessions.get(&machine).filter(|s| s.user == host_user).ok_or_else(gone)?;
        let ad = host.hosting.as_ref().ok_or_else(gone)?;
        if !ad.accepts_friends {
            return Err(format!("{host_user} only accepts connections with their password on {}.", ad.name));
        }
        let ticket = db::random_hex(16);
        host.tx
            .send(IdEvent::Incoming { ticket: ticket.clone(), from: viewer.to_string(), addr: from })
            .map_err(|_| "That computer just went offline.".to_string())?;

        // Behind the same router: the LAN addresses work and the public one may
        // not (many routers can't loop back). Otherwise public first.
        let same_network = matches!((from, ad.public), (Some(a), Some(b)) if a.ip() == b.ip());
        let mut candidates = Vec::new();
        if same_network {
            candidates.extend(ad.lan.iter().copied());
        }
        candidates.extend(ad.public);
        candidates.extend(ad.forwarded);
        if !same_network {
            candidates.extend(ad.lan.iter().copied());
        }
        let mut seen = HashSet::new();
        candidates.retain(|a| seen.insert(*a));
        tracing::debug!("introducing {viewer} to {host_user}'s {}", ad.name);
        Ok(IdEvent::Route { ticket, fingerprint: ad.fingerprint.clone(), host_name: ad.name.clone(), candidates })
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