//! Watching and controlling a host that trusts this device: the connection
//! behind the phone's viewer. What arrives goes to a callback; drawing,
//! decoding and playing it is up to the app.

use std::sync::Arc;
use std::time::Duration;

use om_net::{Bytes, Identity};
use om_proto::{Auth, ClientMsg, Codec, ColorInfo, CursorShape, HostKind, HostMsg, InputEvent, MonitorDesc, PROTOCOL_VERSION};
use tokio::sync::mpsc;

use crate::media::{self, Frame, HostClock};
use crate::pointer::PointerOut;
use crate::Error;

pub enum Event {
    /// The host is asking its user first (it no longer trusts this device,
    /// but may still let it in). The code to compare.
    Waiting(String),
    Connected { host_name: String, kind: HostKind },
    Monitors(Vec<MonitorDesc>),
    /// A new video stream; frames of others are stale.
    Stream { stream_id: u32, monitor: u32, codec: Codec, color: ColorInfo, width: u32, height: u32 },
    Frame(Frame),
    /// The host sends sound (or doesn't).
    Audio(bool),
    /// One audio datagram.
    Sound(Bytes),
    /// The host's own user has the mouse; ours is ignored meanwhile.
    Locked(bool),
    Allowed { keyboard: bool, mouse: bool },
    /// `view_only`: a phone that can't be controlled until its user turns that on.
    Access { system_keys: bool, ctrl_alt_del: bool, view_only: bool },
    CursorShape(CursorShape),
    /// The host's pointer, normalised to the stream. Hidden: a game has it.
    Cursor { visible: bool, shape: u64, x: f32, y: f32 },
}

/// Sends the viewer's input. Cheap to clone; does nothing once disconnected.
#[derive(Clone)]
pub struct Controls {
    tx: mpsc::UnboundedSender<ClientMsg>,
    pub pointer: Arc<PointerOut>,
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
        let c = Self { tx, pointer, clock };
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

/// Connect and stay connected; returns why it ended. Dropping the future
/// disconnects.
pub async fn run(id: &Identity, address: &str, fingerprint: &str, name: &str, out: Outbox, on: impl Fn(Event) + Send + Sync + 'static) -> Error {
    match session(id, address, fingerprint, name, out, Arc::new(on)).await {
        Ok(()) => Error::Other("It ended the connection.".into()),
        Err(e) => e,
    }
}

/// Ends everything belonging to the connection, however `session` ends.
struct CloseOnDrop(om_net::quinn::Connection, Arc<PointerOut>);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.1.close();
        self.0.close(0u32.into(), b"done");
    }
}

async fn session(
    id: &Identity,
    address: &str,
    fingerprint: &str,
    name: &str,
    mut out: Outbox,
    on: Arc<impl Fn(Event) + Send + Sync + 'static>,
) -> Result<(), Error> {
    if fingerprint.is_empty() {
        return Err(Error::WrongHost);
    }
    let c = out.controls;
    let crate::Link { _endpoint, conn, mut send, mut recv } = crate::dial(id, address, Some(fingerprint)).await?;
    let _close = CloseOnDrop(conn.clone(), c.pointer.clone());
    om_net::write_msg(&mut send, &ClientMsg::Hello { version: PROTOCOL_VERSION, name: name.into(), auth: Auth::Direct }).await?;
    loop {
        match crate::next(&conn, &mut recv).await? {
            HostMsg::AwaitingApproval => on(Event::Waiting(om_net::pairing_code(&conn)?)),
            HostMsg::Welcome { host_name, kind, .. } => {
                on(Event::Connected { host_name, kind });
                break;
            }
            _ => return Err(Error::Other("Unexpected answer.".into())),
        }
    }
    c.pointer.start(conn.clone());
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
            HostMsg::Stream { stream_id, monitor, codec, color, width, height, .. } => {
                on(Event::Stream { stream_id, monitor, codec, color, width, height });
                // The first keyframe may have raced ahead of this message.
                c.send(ClientMsg::RequestKeyframe);
            }
            HostMsg::Audio { enabled } => on(Event::Audio(enabled)),
            HostMsg::InputLock { locked } => on(Event::Locked(locked)),
            HostMsg::InputAccess { keyboard, mouse } => on(Event::Allowed { keyboard, mouse }),
            HostMsg::Access { system_keys, ctrl_alt_del, view_only } => on(Event::Access { system_keys, ctrl_alt_del, view_only }),
            HostMsg::CursorShape(s) => on(Event::CursorShape(s)),
            HostMsg::Cursor { visible, shape, x, y } => on(Event::Cursor { visible, shape, x, y }),
            HostMsg::Pong { nonce, host_us } => c.clock.answered(nonce, host_us),
            // The clipboard isn't shared with phones; the rest is for other
            // kinds of connection.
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
