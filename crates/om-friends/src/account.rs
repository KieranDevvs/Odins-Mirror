//! Signing in to an identity server (optional: direct connections with an
//! address and password never need it).
//!
//! The server is reached over a WebSocket (`wss://<server>/v1`), so it can sit
//! behind an HTTPS proxy such as Cloudflare. [`Account`] keeps one connection
//! open while signed in, for the friend list and presence, and reconnects by
//! itself. Hosting and viewing open their own (see `presence` and `route`);
//! each finds its own public UDP address with STUN (`om_net::nat`).

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use om_proto::identity::{Friend, FriendList, IdEvent, IdRequest, Machine, MyDevice, DEFAULT_ID_PORT, ID_PATH};
use serde::{Deserialize, Serialize};
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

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

impl SavedAccount {
    /// The way to one of `friend`'s devices, or (our own name) our own.
    pub fn to(&self, friend: &str, machine: u64) -> crate::route::To {
        crate::route::To { server: self.server.clone(), token: self.token.clone(), friend: friend.into(), machine: Some(machine) }
    }

    /// What `device` calls itself there: friends are told whose it is.
    pub fn name_for(&self, friend: &str, device: &str) -> String {
        if self.username == friend { device.into() } else { format!("{} ({device})", self.username) }
    }
}

impl AccountState {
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
}

pub struct Account {
    pub state: Arc<Mutex<AccountState>>,
    /// Current sign-in; the app saves it, hosting uses it to advertise this PC.
    pub saved: watch::Receiver<Option<SavedAccount>>,
    cmd: mpsc::UnboundedSender<Cmd>,
}

impl Account {
    /// `name`: what this device is called, for the account's other devices.
    pub fn start(rt: &tokio::runtime::Handle, saved: Option<SavedAccount>, name: impl Fn() -> String + Send + Sync + 'static, repaint: impl Fn() + Send + Sync + 'static) -> Self {
        let (saved_tx, saved_rx) = watch::channel(saved.filter(|s| !s.token.is_empty()));
        let state = Arc::new(Mutex::new(AccountState::default()));
        let (cmd, cmds) = mpsc::unbounded_channel();
        rt.spawn(run(saved_tx, state.clone(), cmds, Arc::new(name), Arc::new(repaint)));
        Self { state, saved: saved_rx, cmd }
    }

    pub fn send(&self, c: Cmd) {
        let _ = self.cmd.send(c);
    }

    pub fn state(&self) -> AccountState {
        self.state.lock().unwrap().clone()
    }
}

type Repaint = Arc<dyn Fn() + Send + Sync>;
type Name = Arc<dyn Fn() -> String + Send + Sync>;

async fn run(
    saved: watch::Sender<Option<SavedAccount>>,
    state: Arc<Mutex<AccountState>>,
    mut cmds: mpsc::UnboundedReceiver<Cmd>,
    name: Name,
    repaint: Repaint,
) {
    let set = |f: &dyn Fn(&mut AccountState)| {
        f(&mut state.lock().unwrap());
        repaint();
    };
    let mut backoff = Duration::from_secs(1);
    // Just chosen: enough to ask for a recovery code once signed in.
    let mut chosen = None::<String>;
    loop {
        let Some(acc) = saved.borrow().clone() else {
            set(&|s| {
                s.phase = Phase::SignedOut;
                (s.friends, s.mine) = (FriendList::default(), Vec::new());
                (s.has_recovery, s.code, s.busy, s.done) = (None, None, false, None);
            });
            chosen = None;
            match cmds.recv().await {
                None => return,
                Some(c @ (Cmd::SignIn { .. } | Cmd::Recover { .. })) => {
                    set(&|s| {
                        s.phase = Phase::SigningIn;
                        s.notice = None;
                    });
                    let r = match c {
                        Cmd::SignIn { server, username, password, register } => {
                            chosen = register.then(|| password.clone());
                            sign_in(&server, &username, &password, register).await
                        }
                        Cmd::Recover { server, username, code, password } => {
                            chosen = Some(password.clone());
                            recover(&server, &username, &code, &password).await
                        }
                        _ => continue,
                    };
                    match r {
                        Ok(acc) => {
                            saved.send_replace(Some(acc));
                        }
                        Err(e) => {
                            let msg = format!("{e:#}");
                            set(&|s| {
                                s.phase = Phase::SignedOut;
                                s.notice = Some(msg.clone());
                            });
                        }
                    }
                }
                Some(_) => {}
            }
            continue;
        };

        let attempt = async {
            let mut link = IdLink::open(&acc.server).await?;
            match link.sign_in(IdRequest::Resume { token: acc.token.clone() }).await? {
                Ok(_) => anyhow::Ok(Ok(link)),
                Err(reason) => anyhow::Ok(Err(reason)),
            }
        };
        match attempt.await {
            Ok(Ok(link)) => {
                backoff = Duration::from_secs(1);
                set(&|s| s.phase = Phase::Online);
                match online(link, chosen.take(), &state, &mut cmds, &name, &repaint).await {
                    Ended::SignedOut => {
                        saved.send_replace(None);
                        set(&|s| s.notice = None);
                    }
                    // The notice says why.
                    Ended::SignedOutElsewhere => {
                        saved.send_replace(None);
                    }
                    Ended::Lost(why) => set(&|s| s.phase = Phase::Reconnecting(why.clone())),
                    Ended::Quit => return,
                }
            }
            // The server no longer accepts the token (expired or revoked elsewhere).
            Ok(Err(reason)) => {
                saved.send_replace(None);
                set(&|s| s.notice = Some(reason.clone()));
            }
            Err(e) => {
                let why = format!("{e:#}");
                set(&|s| s.phase = Phase::Reconnecting(why.clone()));
                // Wait before retrying, but act on sign-out at once.
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    c = cmds.recv() => match c {
                        None => return,
                        Some(Cmd::SignOut) => {
                            // Can't reach the server to revoke the token; forget it here.
                            saved.send_replace(None);
                        }
                        Some(_) => set(&|s| s.notice = Some("Not connected to the identity server right now.".into())),
                    }
                }
                backoff = (backoff * 2).min(Duration::from_secs(30));
            }
        }
    }
}

enum Ended {
    SignedOut,
    SignedOutElsewhere,
    Lost(String),
    Quit,
}

async fn online(mut link: IdLink, chosen: Option<String>, state: &Arc<Mutex<AccountState>>, cmds: &mut mpsc::UnboundedReceiver<Cmd>, name: &Name, repaint: &Repaint) -> Ended {
    let set = |f: &dyn Fn(&mut AccountState)| {
        f(&mut state.lock().unwrap());
        repaint();
    };
    // Whatever was under way when the connection was lost is lost too.
    set(&|s| s.busy = false);
    if let Some(password) = chosen.filter(|_| link.can_recover()) {
        let _ = link.send(&IdRequest::NewRecoveryCode { password }).await;
    }
    let mut called = None;
    let mut look = tokio::time::interval(Duration::from_secs(5));
    let old = !link.knows_devices();
    state.lock().unwrap().old_server = old;
    loop {
        tokio::select! {
            // First at once; then it may have been renamed.
            _ = look.tick(), if link.knows_devices() => {
                let now = Some(name());
                if called != now {
                    let _ = link.send(&IdRequest::Here { name: now.clone().unwrap_or_default() }).await;
                    called = now;
                }
            }
            ev = link.recv() => match ev {
                Some(IdEvent::MyDevices(list)) => {
                    state.lock().unwrap().mine = list;
                    repaint();
                }
                Some(IdEvent::Friends(list)) => {
                    state.lock().unwrap().friends = list;
                    repaint();
                }
                Some(IdEvent::Notice { message }) => {
                    state.lock().unwrap().notice = Some(message);
                    repaint();
                }
                Some(IdEvent::SignedOut) => return Ended::SignedOutElsewhere,
                Some(IdEvent::AccountInfo { has_recovery }) => set(&|s| {
                    s.has_recovery = Some(has_recovery);
                    if has_recovery && s.busy && s.code.take().is_some() {
                        (s.busy, s.done) = (false, Some(Ok("Your recovery code is ready. Any older one no longer works.")));
                    }
                }),
                Some(IdEvent::RecoveryCode { code }) => set(&|s| (s.code, s.busy, s.done) = (Some(code.clone()), false, None)),
                Some(IdEvent::PasswordChanged) => set(&|s| (s.busy, s.done) = (false, Some(Ok("Your password is changed. Your other devices were signed out.")))),
                Some(IdEvent::AccountRefused { reason }) => set(&|s| (s.busy, s.done) = (false, Some(Err(reason.clone())))),
                Some(_) => {}
                None => return Ended::Lost("connection lost".into()),
            },
            c = cmds.recv() => {
                let req = match c {
                    None => {
                        link.close().await;
                        return Ended::Quit;
                    }
                    Some(Cmd::SignOut) => IdRequest::Logout,
                    Some(Cmd::AddFriend(u)) => IdRequest::AddFriend { username: u },
                    Some(Cmd::RemoveFriend(u)) => IdRequest::RemoveFriend { username: u },
                    Some(Cmd::ChangePassword { old, new }) => IdRequest::ChangePassword { old, new },
                    Some(Cmd::NewCode { password }) => IdRequest::NewRecoveryCode { password },
                    Some(Cmd::KeptCode) => match state.lock().unwrap().code.clone() {
                        Some(code) => IdRequest::ConfirmRecoveryCode { code },
                        None => continue,
                    },
                    Some(Cmd::DropCode) => {
                        set(&|s| s.code = None);
                        continue;
                    }
                    Some(Cmd::SignIn { .. } | Cmd::Recover { .. }) => continue,
                };
                let logout = req == IdRequest::Logout;
                let account = matches!(req, IdRequest::ChangePassword { .. } | IdRequest::NewRecoveryCode { .. } | IdRequest::ConfirmRecoveryCode { .. });
                set(&|s| (s.notice, s.busy, s.done) = (None, account, None));
                if link.send(&req).await.is_err() {
                    if logout {
                        return Ended::SignedOut;
                    }
                    return Ended::Lost("connection lost".into());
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
        let reply = tokio::time::timeout(Duration::from_secs(10), next_binary(&mut stream))
            .await
            .context("the identity server didn't answer")??;
        let reply = om_proto::decode_handshake_reply(&reply).context("that isn't an Odin's Mirror identity server")?;
        if !reply.accepted {
            bail!("{}", reply.reason);
        }
        // Read on a task of its own (a half-read message is never cancelled);
        // it also answers the server's pings.
        let (tx, events) = mpsc::unbounded_channel();
        let reader = tokio::spawn(async move {
            while let Ok(b) = next_binary(&mut stream).await {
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
        Ok(Self { sink, events, reader, protocol: reply.host.protocol })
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

/// The server pings every 30 seconds. Silence for three of those: the way to it
/// is gone, though nothing says so (a phone that changed networks, a computer
/// that slept).
const SILENCE: Duration = Duration::from_secs(90);

async fn next_binary(stream: &mut SplitStream<Ws>) -> Result<Vec<u8>> {
    loop {
        match tokio::time::timeout(SILENCE, stream.next()).await.context("the server went quiet")? {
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
