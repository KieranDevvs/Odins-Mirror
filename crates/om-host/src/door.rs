//! Who gets in. Every connection starts here: the version handshake, then
//! either asking to be trusted, sending commands (trusted devices only), or
//! asking to watch, which the person at the host is asked about unless the
//! device is trusted. Also keeps who is watching.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use om_net::quinn::{Connection, RecvStream, SendStream};
use om_proto::{Auth, ClientMsg, ControllerState, HostCommand, HostMsg, HostStatus, PROTOCOL_VERSION};
use tokio::sync::{oneshot, watch, Notify};

use crate::input::Allowed;
use crate::pads;
use crate::trust::TrustStore;

/// How long a viewer waits for the host's answer before being turned away.
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(60);

/// Most viewers waiting for an answer at once, so nobody can flood the prompt.
const MAX_WAITING: usize = 5;

/// Someone watching.
pub struct ClientInfo {
    pub id: u64,
    pub name: String,
    pub addr: SocketAddr,
    pub monitor: usize,
    pub since: Instant,
    /// Wakes the session to disconnect this viewer (see [`Door::disconnect`]).
    kick: Arc<Notify>,
    /// What this viewer may control (see [`Door::allow`]).
    allowed: watch::Sender<Allowed>,
    /// How their controllers are doing, if they have any.
    pads: pads::Status,
}

impl ClientInfo {
    pub fn allowed(&self) -> Allowed {
        *self.allowed.borrow()
    }

    pub fn controller(&self) -> Option<ControllerState> {
        *self.pads.lock().unwrap()
    }
}

/// A viewer asking to be let in, as shown to the person at the host.
#[derive(Clone, Debug)]
pub struct ApprovalRequest {
    pub id: u64,
    /// Name the viewer gave (for friends: "username (machine)").
    pub name: String,
    /// Set when the identity server introduced them as a friend.
    pub friend: Option<String>,
    /// That's this device's own account: another of its devices.
    pub own: bool,
    pub addr: SocketAddr,
    pub since: Instant,
    /// Asking to be trusted from now on, not to watch: only [`Door::trust`]
    /// says yes to that.
    pub pairing: bool,
    /// The device's proven fingerprint (none from a device without a key,
    /// which can't be trusted).
    pub fingerprint: Option<String>,
    /// The same code is on the device's screen (see `om_net::pairing_code`).
    pub code: String,
}

struct Approval {
    req: ApprovalRequest,
    reply: oneshot::Sender<bool>,
}

enum Verdict {
    Allowed,
    Denied,
    NoAnswer,
    /// Too many waiting already (or this address already has one waiting).
    Busy,
    GaveUp,
}

/// What a trusted device can tell this host to do without watching it.
pub trait Commands: Send + Sync + 'static {
    /// `viewers`: how many are watching. All three may block for a moment.
    fn status(&self, viewers: u32) -> HostStatus;
    /// Whether `cmd` can work here. Asked before answering the device, because
    /// the host may be gone by the time a sleep or shutdown has worked.
    fn check(&self, cmd: HostCommand) -> Result<()>;
    fn run(&self, cmd: HostCommand) -> Result<()>;
}

type OnAsked = Box<dyn Fn(bool) + Send + Sync>;

pub struct Door {
    /// What this host calls itself.
    pub host_name: Mutex<String>,
    pub clients: Mutex<Vec<ClientInfo>>,
    next_client: AtomicU64,
    /// Viewers waiting for an answer, oldest first.
    approvals: Mutex<Vec<Approval>>,
    next_approval: AtomicU64,
    /// Called when the approvals list changes, with `true` for a new request
    /// (the app wakes its window and says someone is there).
    pub on_approvals_changed: Mutex<Option<OnAsked>>,
    /// Devices let in without asking, and allowed to send commands.
    pub trust: TrustStore,
}

/// Someone at the door who wants to watch, not let in yet.
pub struct Visitor {
    pub send: SendStream,
    pub recv: RecvStream,
    /// The name they gave.
    pub name: String,
    pub auth: Auth,
    device: Option<String>,
    /// Cuts them off if the host stops trusting their device. Keep it as long
    /// as the connection.
    pub guard: AbortOnDrop,
}

/// A viewer on the list of those watching. [`Door::leave`] takes it off.
pub struct Seat {
    pub id: u64,
    pub kick: Arc<Notify>,
    pub allowed: watch::Receiver<Allowed>,
    pub pads: pads::Status,
}

impl Door {
    pub fn new(host_name: String, trust: TrustStore) -> Self {
        Self {
            host_name: Mutex::new(host_name),
            clients: Mutex::default(),
            next_client: AtomicU64::new(1),
            approvals: Mutex::default(),
            next_approval: AtomicU64::new(1),
            on_approvals_changed: Mutex::new(None),
            trust,
        }
    }

    fn host_name(&self) -> String {
        self.host_name.lock().unwrap().clone()
    }

    /// Viewers currently waiting for an answer.
    pub fn pending_approvals(&self) -> Vec<ApprovalRequest> {
        self.approvals.lock().unwrap().iter().map(|a| a.req.clone()).collect()
    }

    /// Disconnect a viewer who is watching (they're told the host ended it).
    pub fn disconnect(&self, id: u64) {
        if let Some(c) = self.clients.lock().unwrap().iter().find(|c| c.id == id) {
            c.kick.notify_one();
        }
    }

    /// Give a watching viewer the keyboard, mouse and controller, or take any away.
    pub fn allow(&self, id: u64, allowed: Allowed) {
        if let Some(c) = self.clients.lock().unwrap().iter().find(|c| c.id == id) {
            c.allowed.send_replace(allowed);
        }
    }

    /// A viewer has the keyboard or mouse, so could be the one clicking:
    /// nobody can be trusted right now. (Or a controller: Steam, for one, can
    /// have those move the mouse.)
    pub fn trust_blocked(&self) -> bool {
        self.clients.lock().unwrap().iter().any(|c| {
            let a = c.allowed();
            a.keyboard || a.mouse || (a.controller && c.controller().is_some())
        })
    }

    /// Trust the device behind a waiting request from now on, and let it in.
    /// The only way a device becomes trusted.
    pub fn trust(&self, id: u64) -> Result<(), String> {
        if self.trust_blocked() {
            return Err("Turn off viewers' keyboard and mouse first.".into());
        }
        let req = self.approvals.lock().unwrap().iter().find(|a| a.req.id == id).map(|a| a.req.clone());
        let req = req.ok_or("They're no longer waiting.")?;
        let fp = req.fingerprint.ok_or("That device has no key to know it by.")?;
        self.trust.grant(&fp, &req.name).map_err(|e| format!("{e:#}"))?;
        self.finish(id, true);
        Ok(())
    }

    /// Let a waiting viewer in this once, or turn them away.
    pub fn answer(&self, id: u64, allow: bool) {
        let pairing = self.approvals.lock().unwrap().iter().any(|a| a.req.id == id && a.req.pairing);
        if allow && pairing {
            return; // That takes `trust`.
        }
        self.finish(id, allow);
    }

    fn finish(&self, id: u64, allow: bool) {
        let found = {
            let mut list = self.approvals.lock().unwrap();
            list.iter().position(|a| a.req.id == id).map(|i| list.remove(i))
        };
        if let Some(a) = found {
            tracing::info!("{} '{}'", if allow { "allowed" } else { "declined" }, a.req.name);
            let _ = a.reply.send(allow);
        }
        self.approvals_changed(false);
    }

    fn approvals_changed(&self, new: bool) {
        if let Some(f) = self.on_approvals_changed.lock().unwrap().as_ref() {
            f(new);
        }
    }

    async fn ask(&self, name: &str, friend: Option<String>, own: bool, pairing: bool, conn: &Connection) -> Verdict {
        let addr = conn.remote_address();
        let Ok(code) = om_net::pairing_code(conn) else { return Verdict::GaveUp };
        let fingerprint = om_net::peer_fingerprint(conn);
        let id = self.next_approval.fetch_add(1, Ordering::Relaxed);
        let (reply, rx) = oneshot::channel();
        let req = ApprovalRequest { id, name: name.to_string(), friend, own, addr, since: Instant::now(), pairing, fingerprint, code };
        {
            let mut list = self.approvals.lock().unwrap();
            if list.len() >= MAX_WAITING || list.iter().any(|a| a.req.addr.ip() == addr.ip()) {
                return Verdict::Busy;
            }
            list.push(Approval { req, reply });
        }
        self.approvals_changed(true);
        let verdict = tokio::select! {
            r = tokio::time::timeout(APPROVAL_TIMEOUT, rx) => match r {
                Ok(Ok(true)) => Verdict::Allowed,
                Ok(Ok(false)) => Verdict::Denied,
                _ => Verdict::NoAnswer,
            },
            _ = conn.closed() => Verdict::GaveUp,
        };
        self.approvals.lock().unwrap().retain(|a| a.req.id != id);
        self.approvals_changed(false);
        verdict
    }

    /// Meet a new connection: check its version and find out what it wants.
    /// Asking to be trusted and sending commands are dealt with here (`None`
    /// once that's over); someone who wants to watch is returned.
    pub async fn meet(self: &Arc<Self>, conn: &Connection, commands: Arc<dyn Commands>) -> Result<Option<Visitor>> {
        let (mut send, mut recv) = conn.accept_bi().await?;

        // Version handshake first, in a layout every version understands.
        let peer = tokio::time::timeout(Duration::from_secs(10), om_net::read_peer_version(&mut recv))
            .await
            .context("version handshake timeout")??;
        let Some(peer) = peer else {
            conn.close(om_net::CLOSE_INCOMPATIBLE.into(), b"incompatible Odin's Mirror version: update the app to connect");
            bail!("client from an older version without the version handshake");
        };
        let verdict = om_proto::check_client_version(&peer);
        om_net::send_handshake_reply(
            &mut send,
            &om_proto::HandshakeReply {
                host: om_proto::PeerVersion::ours(),
                accepted: verdict.is_ok(),
                reason: verdict.clone().err().unwrap_or_default(),
            },
        )
        .await?;
        if let Err(reason) = verdict {
            say_goodbye(conn, &mut send).await;
            bail!("refused client {} (protocol {}): {reason}", peer.app_version, peer.protocol);
        }

        let hello: ClientMsg = tokio::time::timeout(Duration::from_secs(10), om_net::read_msg(&mut recv))
            .await
            .context("hello timeout")??
            .context("no hello")?;
        // Who this is, as far as trust goes: proven by the handshake.
        let device = om_net::peer_fingerprint(conn);
        // Watching starts here, before trust is looked at, so a revocation can't
        // slip in between.
        let changes = self.trust.watch();
        let since = *changes.borrow();
        let guard = AbortOnDrop(tokio::spawn(cut_when_revoked(conn.clone(), self.clone(), device.clone(), changes, since)));
        let (version, name, auth) = match hello {
            ClientMsg::Hello { version, name, auth } => (version, name, auth),
            ClientMsg::Pair { name } => return self.pair(conn, send, &name, device).await.map(|()| None),
            ClientMsg::Control => return self.control(conn, send, recv, device, commands).await.map(|()| None),
            _ => bail!("expected Hello"),
        };
        if version != PROTOCOL_VERSION {
            refuse(conn, &mut send, &format!("protocol {version} unsupported, need {PROTOCOL_VERSION}")).await?;
            bail!("client protocol mismatch");
        }
        Ok(Some(Visitor { send, recv, name: clean_name(&name), auth, device, guard }))
    }

    /// Nobody gets in without the person at the host saying yes: now, or
    /// earlier by trusting the device. `friend`: who the identity server says
    /// they are; `own`: that's our own account. An error means they were turned away (and told why).
    pub async fn admit(&self, conn: &Connection, v: &mut Visitor, friend: Option<String>, own: bool) -> Result<()> {
        if let Some(d) = self.trust.find(v.device.as_deref()) {
            // The name it was trusted by, not what it calls itself today.
            v.name = d.name;
            self.trust.seen(&d.fingerprint);
            tracing::info!("letting '{}' in from {}: trusted", v.name, conn.remote_address());
            return Ok(());
        }
        self.wait_for_yes(conn, &mut v.send, &v.name, friend, own, false).await
    }

    /// Put someone who was let in on the list of those watching.
    pub fn seat(&self, name: &str, addr: SocketAddr, monitor: usize) -> Seat {
        let id = self.next_client.fetch_add(1, Ordering::Relaxed);
        let kick = Arc::new(Notify::new());
        let (tx, allowed) = watch::channel(Allowed::default());
        let pads = pads::Status::default();
        self.clients.lock().unwrap().push(ClientInfo {
            id,
            name: name.into(),
            addr,
            monitor,
            since: Instant::now(),
            kick: kick.clone(),
            allowed: tx,
            pads: pads.clone(),
        });
        Seat { id, kick, allowed, pads }
    }

    pub fn leave(&self, id: u64) {
        self.clients.lock().unwrap().retain(|c| c.id != id);
    }

    /// Ask the person at the host. `Ok` means yes; otherwise the device has
    /// been told why not.
    async fn wait_for_yes(&self, conn: &Connection, send: &mut SendStream, name: &str, friend: Option<String>, own: bool, pairing: bool) -> Result<()> {
        om_net::write_msg(send, &HostMsg::AwaitingApproval).await?;
        let what = if pairing { "trust" } else { "let in" };
        tracing::info!("asking whether to {what} '{name}' from {}", conn.remote_address());
        let reason = match self.ask(name, friend, own, pairing, conn).await {
            Verdict::Allowed => return Ok(()),
            Verdict::Denied => "the host declined",
            Verdict::NoAnswer => "the host didn't answer",
            Verdict::Busy => "the host already has people waiting; try again in a minute",
            Verdict::GaveUp => bail!("'{name}' gave up waiting"),
        };
        refuse(conn, send, reason).await?;
        bail!("'{name}' refused: {reason}");
    }

    /// A device asking to be trusted (`ClientMsg::Pair`).
    async fn pair(&self, conn: &Connection, mut send: SendStream, name: &str, device: Option<String>) -> Result<()> {
        if device.is_none() {
            refuse(conn, &mut send, "this device has no key; update the app").await?;
            bail!("pairing without a certificate");
        }
        // Asking again changes nothing for a device that's trusted already.
        if self.trust.find(device.as_deref()).is_none() {
            self.wait_for_yes(conn, &mut send, &clean_name(name), None, false, true).await?;
            // The yes is what's on the list, not the answer to the question.
            if self.trust.find(device.as_deref()).is_none() {
                refuse(conn, &mut send, "the host declined").await?;
                bail!("not trusted after all");
            }
        }
        om_net::write_msg(&mut send, &HostMsg::Trusted { host_name: self.host_name() }).await?;
        say_goodbye(conn, &mut send).await;
        Ok(())
    }

    /// Commands from a trusted device that isn't watching (`ClientMsg::Control`).
    async fn control(&self, conn: &Connection, mut send: SendStream, mut recv: RecvStream, device: Option<String>, commands: Arc<dyn Commands>) -> Result<()> {
        use om_proto::NOT_TRUSTED;
        let Some(d) = self.trust.find(device.as_deref()) else {
            refuse(conn, &mut send, NOT_TRUSTED).await?;
            bail!("commands refused: not a trusted device");
        };
        self.trust.seen(&d.fingerprint);
        let status = {
            let (viewers, commands) = (self.clients.lock().unwrap().len() as u32, commands.clone());
            tokio::task::spawn_blocking(move || commands.status(viewers)).await?
        };
        om_net::write_msg(&mut send, &HostMsg::Status(status)).await?;
        while let Some(msg) = om_net::read_msg::<ClientMsg>(&mut recv).await? {
            let ClientMsg::Command(cmd) = msg else { bail!("expected a command") };
            // Again for every command: it may have been revoked since.
            let trusted = || self.trust.find(device.as_deref()).is_some();
            if !trusted() {
                refuse(conn, &mut send, NOT_TRUSTED).await?;
                bail!("command refused: no longer trusted");
            }
            tracing::warn!("'{}' ({}): {cmd:?}", d.name, conn.remote_address());
            use HostCommand as C;
            let leaving = matches!(cmd, C::Sleep | C::Shutdown { .. } | C::Restart { .. });
            let ready = commands.check(cmd).map_err(|e| format!("{e:#}"));
            if leaving || ready.is_err() {
                // Answer while there's still a network to answer on.
                let go = ready.is_ok();
                om_net::write_msg(&mut send, &HostMsg::CommandResult(ready)).await?;
                if !go {
                    continue;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                if !trusted() {
                    bail!("command dropped: no longer trusted");
                }
            }
            let c = commands.clone();
            let r = tokio::task::spawn_blocking(move || c.run(cmd)).await?.map_err(|e| format!("{e:#}"));
            if let Err(e) = &r {
                tracing::warn!("{cmd:?}: {e}");
            }
            if !leaving {
                om_net::write_msg(&mut send, &HostMsg::CommandResult(r)).await?;
            }
        }
        Ok(())
    }
}

fn clean_name(name: &str) -> String {
    let n: String = name.chars().filter(|c| !c.is_control()).take(40).collect();
    if n.trim().is_empty() {
        "Unnamed device".into()
    } else {
        n.trim().to_string()
    }
}

pub struct AbortOnDrop(pub tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Runs beside every connection: closes it the moment the host stops trusting
/// its device, whatever the connection is doing.
///
/// `since` was read before anyone looked at whether it's trusted, so however
/// late this gets to run, no revocation is missed.
async fn cut_when_revoked(conn: Connection, door: Arc<Door>, device: Option<String>, mut changes: watch::Receiver<u64>, since: u64) {
    let Some(device) = device else { return };
    while changes.changed().await.is_ok() {
        if door.trust.revoked_since(&device, since) {
            tracing::warn!("cutting off {}: no longer trusted", conn.remote_address());
            conn.close(0u32.into(), om_proto::REVOKED.as_bytes());
            return;
        }
    }
}

/// Turn a connection away, telling it why.
pub async fn refuse(conn: &Connection, send: &mut SendStream, reason: &str) -> Result<()> {
    om_net::write_msg(send, &HostMsg::Bye { reason: reason.into() }).await?;
    say_goodbye(conn, send).await;
    Ok(())
}

/// Let a refused viewer actually receive its Bye before the connection is
/// dropped (otherwise it only sees "connection lost").
async fn say_goodbye(conn: &Connection, send: &mut SendStream) {
    send.finish().ok();
    let _ = tokio::time::timeout(Duration::from_secs(3), conn.closed()).await;
}
