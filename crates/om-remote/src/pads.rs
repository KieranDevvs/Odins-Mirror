//! The viewer's controllers, sent to the host as datagrams that each hold
//! everything about one of them (see `om_proto::PadUpdate`), so a lost one
//! only matters until the next. Sent from a thread of their own, like the
//! mouse (see `pointer`).

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use om_net::quinn::Connection;
use om_proto::{Pad, PadUpdate, MAX_PADS};

/// Shortest time between two updates of one controller.
const SPACING: Duration = Duration::from_millis(2);
/// The last update is sent again this long after it first went, in case it was
/// lost, and then every [`STILL_HERE`]: a host that hears nothing lets go.
const RESEND: [Duration; 3] = [Duration::from_millis(5), Duration::from_millis(20), Duration::from_millis(60)];
const STILL_HERE: Duration = Duration::from_millis(250);

#[derive(Default)]
pub struct PadsOut {
    inner: Mutex<Inner>,
    wake: Condvar,
}

#[derive(Default)]
struct Inner {
    pads: [Option<Out>; MAX_PADS],
    closed: bool,
    started: bool,
}

struct Out {
    update: PadUpdate,
    /// Changed since it was last sent.
    dirty: bool,
    sent: Option<Instant>,
    resends: usize,
}

impl Out {
    /// When it's next to be sent; None: never again.
    fn due(&self, now: Instant) -> Option<Instant> {
        let Some(sent) = self.sent else { return Some(now) };
        if self.dirty {
            return Some(sent + SPACING);
        }
        match RESEND.get(self.resends) {
            Some(after) => Some(sent + *after),
            None if self.update.connected => Some(sent + STILL_HERE),
            None => None,
        }
    }

    fn send(&mut self, now: Instant) -> Vec<u8> {
        if self.dirty || self.resends >= RESEND.len() {
            self.sent = Some(now);
        }
        self.resends = if self.dirty { 0 } else { self.resends + 1 };
        self.dirty = false;
        om_proto::pad_datagram(&self.update)
    }
}

impl PadsOut {
    /// How controller `pad` (0..MAX_PADS) is now; plugs it in at first.
    pub fn set(&self, pad: u8, now: Pad) {
        self.change(pad, Some(now));
    }

    pub fn unplug(&self, pad: u8) {
        self.change(pad, None);
    }

    fn change(&self, pad: u8, now: Option<Pad>) {
        let mut g = self.inner.lock().unwrap();
        let Some(slot) = g.pads.get_mut(pad as usize) else { return };
        let (connected, now) = (now.is_some(), now.unwrap_or_default());
        match slot {
            Some(o) if (o.update.connected, o.update.now) == (connected, now) => return,
            Some(o) => {
                o.update = PadUpdate { pad, seq: o.update.seq.wrapping_add(1), connected, now };
                o.dirty = true;
            }
            None if connected => *slot = Some(Out { update: PadUpdate { pad, seq: 1, connected, now }, dirty: true, sent: None, resends: 0 }),
            None => return,
        }
        drop(g);
        self.wake.notify_one();
    }

    /// Start sending on `conn` (once connected).
    pub fn start(self: &Arc<Self>, conn: Connection) {
        if std::mem::replace(&mut self.inner.lock().unwrap().started, true) {
            return;
        }
        let me = self.clone();
        let _ = std::thread::Builder::new().name("om-pads".into()).spawn(move || me.run(conn));
    }

    pub fn close(&self) {
        self.inner.lock().unwrap().closed = true;
        self.wake.notify_one();
    }

    fn run(&self, conn: Connection) {
        let mut g = self.inner.lock().unwrap();
        while !g.closed {
            let now = Instant::now();
            let next = g.pads.iter_mut().flatten().filter_map(|o| Some((o.due(now)?, o))).min_by_key(|(at, _)| *at);
            g = match next {
                Some((at, o)) if at <= now => {
                    let d = o.send(now);
                    drop(g);
                    if conn.send_datagram(d.into()).is_err() && conn.close_reason().is_some() {
                        return;
                    }
                    self.inner.lock().unwrap()
                }
                Some((at, _)) => self.wake.wait_timeout(g, at - now).unwrap().0,
                None => self.wake.wait(g).unwrap(),
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_go_at_once_and_the_last_is_repeated() {
        let p = PadsOut::default();
        p.unplug(0); // Was never there: nothing to say.
        assert!(p.inner.lock().unwrap().pads[0].is_none());
        let a = Pad { buttons: Pad::A, ..Default::default() };
        p.set(0, a);
        let start = Instant::now();
        let mut g = p.inner.lock().unwrap();
        let o = g.pads[0].as_mut().unwrap();
        assert_eq!(o.due(start), Some(start));
        assert_eq!(om_proto::parse_pad_datagram(&o.send(start)), Some(PadUpdate { pad: 0, seq: 1, connected: true, now: a }));
        // Again a few times, then now and then for as long as it's there.
        let mut at = start;
        for _ in 0..RESEND.len() {
            at = o.due(at).unwrap();
            o.send(at);
        }
        assert_eq!(at, start + RESEND[2]);
        at = o.due(at).unwrap();
        o.send(at);
        assert_eq!(o.due(at), Some(at + STILL_HERE));
        drop(g);
        // Unplugged: said, repeated, and then silence.
        p.unplug(0);
        let mut g = p.inner.lock().unwrap();
        let o = g.pads[0].as_mut().unwrap();
        for _ in 0..=RESEND.len() {
            at = o.due(at).unwrap();
            o.send(at);
        }
        assert_eq!((o.due(at), o.update.connected, o.update.seq), (None, false, 2));
    }
}
