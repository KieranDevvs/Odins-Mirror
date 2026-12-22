//! Watching and controlling a host: the connection behind the phone's viewer.
//! The host lets in devices it trusts, and asks its user about others. What arrives goes to a callback; drawing,
//! decoding and playing it is up to the app.

use std::sync::Arc;
use std::time::Duration;

use om_clip::{Fetch, Local, Policy, QuicFetch};
use om_friends::route;
use om_net::{Bytes, Identity};
use om_proto::{Auth, ClientMsg, ClipOffer, Codec, ColorInfo, ControllerState, CursorShape, HostKind, HostMsg, InputEvent, MonitorDesc, PROTOCOL_VERSION};
use tokio::sync::{mpsc, watch};

use crate::media::{self, Frame, HostClock};
use crate::pads::PadsOut;
use crate::pointer::PointerOut;
use crate::Error;

/// How to get to the host.
#[derive(Debug, Clone)]
pub enum To {
    /// `pin`: its fingerprint, if it's known: then nobody else will do.
    Address { address: String, pin: Option<String> },
    /// A friend's, through the identity server.
    Friend(route::To),
}

pub enum Event {
    /// The host is asking its user first. The code to compare.
    Waiting(String),
    /// `fingerprint`: the host's own.
    Connected { host_name: String, kind: HostKind, fingerprint: String },
    Monitors(Vec<MonitorDesc>),
    /// A new video stream; frames of others are stale.
    Stream { stream_id: u32, monitor: u32, codec: Codec, color: ColorInfo, width: u32, height: u32, fps: u32 },
    Frame(Frame),
    /// The host sends sound (or doesn't).
    Audio(bool),
    /// One audio datagram.
    Sound(Bytes),
    /// The host's own user has the mouse; ours is ignored meanwhile.
    Locked(bool),
    Allowed { keyboard: bool, mouse: bool },
    /// How our controllers are doing there.
    Controller(ControllerState),
    /// Shake controller `pad` until told otherwise: strong and weak motor.
    Rumble { pad: u8, strong: u8, weak: u8 },
    /// `view_only`: a phone that can't be controlled until its user turns that on.
    /// How our mouse is arriving there.
    Mouse { delay_us: u32, stalls: u32, worst_stall_ms: u32 },
    Access { system_keys: bool, ctrl_alt_del: bool, view_only: bool },
    CursorShape(CursorShape),
    /// Which way copies go, from this side's view: the host's choice.
    Clipboard(Policy),
    /// Something was copied there. Its image and files are fetched when wanted.
    Copied(ClipOffer, Arc<dyn Fetch>),
    /// The host's pointer, normalised to the stream. Hidden: a game has it.
    Cursor { visible: bool, shape: u64, x: f32, y: f32 },
}

/// Sends the viewer's input. Cheap to clone; does nothing once disconnected.
#[derive(Clone)]
pub struct Controls {
    tx: mpsc::UnboundedSender<ClientMsg>,
    pub pointer: Arc<PointerOut>,
    pub pads: Arc<PadsOut>,
    pub clock: Arc<HostClock>,
}

impl Controls {
    /// The controls, and what `run` needs to carry them out.
    pub fn new() -> (Self, Outbox) {
        let (tx, rx) = mpsc::unbounded_channel();
        let clock = Arc::new(HostClock::default());
        let pointer = PointerOut::new({
            let clock = clock.clone();
            move || clock.now_us().unwrap_or(0)
        });
        let c = Self { tx, pointer, pads: Arc::default(), clock };
        (c.clone(), Outbox { rx, controls: c })
    }

    pub fn send(&self, msg: ClientMsg) {
        let _ = self.tx.send(msg);
    }

    /// A key, character, click or wheel turn. Clicks and wheel turns carry
    /// where the mouse is, so they never land before it gets there.
    pub fn input(&self, ev: InputEvent) {
        let pointer = ev.is_mouse().then(|| self.pointer.ordered());
        self.send(ClientMsg::Input { ev, pointer });
    }
}

pub struct Outbox {
    rx: mpsc::UnboundedReceiver<ClientMsg>,
    controls: Controls,
}

/// What's copied here, for the host.
pub type Copies = watch::Receiver<Option<Arc<Local>>>;

/// Connect and stay connected; returns why it ended. Dropping the future
/// disconnects. `copies` go to the host as they're made, if it takes them.
pub async fn run(id: &Identity, to: &To, name: &str, out: Outbox, copies: Copies, on: impl Fn(Event) + Send + Sync + 'static) -> Error {
    match session(id, to, name, out, copies, Arc::new(on)).await {
        Ok(()) => Error::Other("It ended the connection.".into()),
        Err(e) => e,
    }
}

/// Ends everything belonging to the connection, however `session` ends.
struct CloseOnDrop(om_net::quinn::Connection, Controls);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.1.pointer.close();
        self.1.pads.close();
        self.0.close(0u32.into(), b"done");
    }
}

async fn session(
    id: &Identity,
    to: &To,
    name: &str,
    mut out: Outbox,
    mut copies: Copies,
    on: Arc<impl Fn(Event) + Send + Sync + 'static>,
) -> Result<(), Error> {
    let c = out.controls;
    let (link, auth) = match to {
        To::Address { address, pin } => (crate::dial(id, address, pin.as_deref()).await?, Auth::Direct),
        To::Friend(to) => {
            let r = route::dial(id, to).await?;
            (crate::greet(r.endpoint, r.conn).await?, Auth::Ticket(r.ticket))
        }
    };
    let crate::Link { _endpoint, conn, mut send, mut recv } = link;
    let fingerprint = om_net::peer_fingerprint(&conn).ok_or(Error::Other("The computer has no key.".into()))?;
    let _close = CloseOnDrop(conn.clone(), c.clone());
    om_net::write_msg(&mut send, &ClientMsg::Hello { version: PROTOCOL_VERSION, name: name.into(), auth }).await?;
    loop {
        match crate::next(&conn, &mut recv).await? {
            HostMsg::AwaitingApproval => on(Event::Waiting(om_net::pairing_code(&conn)?)),
            HostMsg::Welcome { host_name, kind, .. } => {
                on(Event::Connected { host_name, kind, fingerprint });
                break;
            }
            _ => return Err(Error::Other("Unexpected answer.".into())),
        }
    }
    c.pointer.start(conn.clone());
    c.pads.start(conn.clone());
    media::receive(
        &conn,
        {
            let on = on.clone();
            move |f| {
                on(Event::Frame(f));
                true
            }
        },
        {
            let on = on.clone();
            move |d| {
                on(Event::Sound(d));
                true
            }
        },
    );

    // The host says which way copies go (nowhere until it does).
    let policy = watch::channel(Policy::default()).0;
    let _serve = AbortOnDrop(tokio::spawn(om_clip::serve(conn.clone(), copies.clone(), policy.subscribe())));
    let _copies = AbortOnDrop(tokio::spawn({
        let (policy, c) = (policy.subscribe(), c.clone());
        copies.borrow_and_update();
        async move {
            while copies.changed().await.is_ok() {
                let offer = copies.borrow_and_update().as_ref().and_then(|l| policy.borrow().outgoing(&l.offer));
                if let Some(offer) = offer {
                    c.send(ClientMsg::Clipboard(offer));
                }
            }
        }
    }));

    // Everything we send, and a ping twice a second.
    let clock = c.clock.clone();
    let _writer = AbortOnDrop(tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        let mut nonce = 0;
        loop {
            let msg = tokio::select! {
                m = out.rx.recv() => match m {
                    Some(m) => m,
                    None => break,
                },
                _ = tick.tick() => {
                    nonce += 1;
                    clock.sent(nonce);
                    ClientMsg::Ping { nonce }
                }
            };
            if om_net::write_msg(&mut send, &msg).await.is_err() {
                break;
            }
        }
    }));

    loop {
        match crate::next(&conn, &mut recv).await? {
            HostMsg::Monitors { list } => on(Event::Monitors(list)),
            HostMsg::Stream { stream_id, monitor, codec, color, width, height, fps } => {
                on(Event::Stream { stream_id, monitor, codec, color, width, height, fps });
                // The first keyframe may have raced ahead of this message.
                c.send(ClientMsg::RequestKeyframe);
            }
            HostMsg::Audio { enabled } => on(Event::Audio(enabled)),
            HostMsg::InputLock { locked } => on(Event::Locked(locked)),
            HostMsg::InputAccess { keyboard, mouse } => on(Event::Allowed { keyboard, mouse }),
            HostMsg::Controller(s) => on(Event::Controller(s)),
            HostMsg::Rumble { pad, strong, weak } => on(Event::Rumble { pad, strong, weak }),
            HostMsg::InputStats { delay_us, stalls, worst_stall_ms } => on(Event::Mouse { delay_us, stalls, worst_stall_ms }),
            HostMsg::Access { system_keys, ctrl_alt_del, view_only } => on(Event::Access { system_keys, ctrl_alt_del, view_only }),
            HostMsg::CursorShape(s) => on(Event::CursorShape(s)),
            HostMsg::Cursor { visible, shape, x, y } => on(Event::Cursor { visible, shape, x, y }),
            HostMsg::Pong { nonce, host_us } => c.clock.answered(nonce, host_us),
            HostMsg::ClipboardAccess { to_viewer, from_viewer, files } => {
                let p = Policy { send: from_viewer, receive: to_viewer, files };
                policy.send_replace(p);
                on(Event::Clipboard(p));
            }
            HostMsg::Clipboard(offer) => {
                let offer = policy.borrow().incoming(offer);
                if let Some(offer) = offer {
                    on(Event::Copied(offer, Arc::new(QuicFetch { conn: conn.clone(), rt: tokio::runtime::Handle::current() })));
                }
            }
            // For other kinds of connection.
            _ => {}
        }
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}
