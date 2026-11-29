//! The viewer's mouse, sent to the host as datagrams of running totals (see
//! `om_proto::Pointer`). Mouse events only update the totals; a thread of its
//! own sends them, at most once a millisecond (a 4-8 kHz mouse doesn't need a
//! packet per event), so neither drawing the window nor a lost packet ever
//! holds the mouse up.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use om_net::quinn::Connection;
use om_proto::Pointer;

/// Shortest time between two updates.
const SPACING: Duration = Duration::from_millis(1);
/// After the mouse stops, the last update is sent again this long after it
/// first went: if it was lost, the host still ends up where the mouse did.
const RESEND: [Duration; 3] = [Duration::from_millis(5), Duration::from_millis(20), Duration::from_millis(60)];

pub struct PointerOut {
    inner: Mutex<Inner>,
    wake: Condvar,
    /// The host's clock as this viewer estimates it, in µs (0 = not known yet).
    host_clock: Box<dyn Fn() -> u64 + Send + Sync>,
}

#[derive(Default)]
struct Inner {
    seq: u32,
    rel: (f64, f64),
    abs: Option<(f32, f32)>,
    /// Ordered events sent so far (see `Pointer::after`).
    after: u32,
    /// Moved since the last update went out.
    dirty: bool,
    closed: bool,
    started: bool,
}

impl PointerOut {
    pub fn new(host_clock: impl Fn() -> u64 + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self { inner: Mutex::default(), wake: Condvar::new(), host_clock: Box::new(host_clock) })
    }

    /// Relative motion (game mode), in mouse counts.
    pub fn add_rel(&self, dx: f64, dy: f64) {
        let mut g = self.inner.lock().unwrap();
        g.rel.0 += dx;
        g.rel.1 += dy;
        g.dirty = true;
        drop(g);
        self.wake.notify_one();
    }

    /// Absolute position, normalised to the streamed monitor (desktop mode).
    pub fn set_abs(&self, x: f32, y: f32) {
        let mut g = self.inner.lock().unwrap();
        if g.abs != Some((x, y)) {
            g.abs = Some((x, y));
            g.dirty = true;
            drop(g);
            self.wake.notify_one();
        }
    }

    /// Where the mouse is, for a click or wheel turn in desktop mode (sent
    /// reliably with it). Updates after this one wait on the host for it.
    pub fn ordered(&self) -> Pointer {
        let mut g = self.inner.lock().unwrap();
        let p = self.make(&mut g);
        g.after = g.after.wrapping_add(1);
        p
    }

    fn make(&self, g: &mut Inner) -> Pointer {
        g.seq = g.seq.wrapping_add(1);
        Pointer {
            seq: g.seq,
            rel_x: g.rel.0.round() as i64,
            rel_y: g.rel.1.round() as i64,
            abs: g.abs,
            after: g.after,
            sent_us: (self.host_clock)(),
        }
    }

    /// Start sending on `conn` (once connected).
    pub fn start(self: &Arc<Self>, conn: Connection) {
        {
            let mut g = self.inner.lock().unwrap();
            if g.started {
                return;
            }
            g.started = true;
        }
        let me = self.clone();
        let _ = std::thread::Builder::new().name("om-pointer".into()).spawn(move || me.run(conn));
    }

    pub fn close(&self) {
        self.inner.lock().unwrap().closed = true;
        self.wake.notify_one();
    }

    fn run(&self, conn: Connection) {
        let mut last: Option<om_net::Bytes> = None;
        let mut sent_at: Option<Instant> = None;
        let mut resends = RESEND.len();
        loop {
            let mut g = self.inner.lock().unwrap();
            let fresh = loop {
                if g.closed {
                    return;
                }
                if g.dirty {
                    break true;
                }
                match sent_at {
                    Some(at) if resends < RESEND.len() => {
                        let due = at + RESEND[resends];
                        let now = Instant::now();
                        if now >= due {
                            break false;
                        }
                        g = self.wake.wait_timeout(g, due - now).unwrap().0;
                    }
                    _ => g = self.wake.wait(g).unwrap(),
                }
            };
            if fresh {
                if let Some(at) = sent_at {
                    let since = at.elapsed();
                    if since < SPACING {
                        // More moves gather meanwhile and go in one update.
                        drop(g);
                        std::thread::sleep(SPACING - since);
                        continue;
                    }
                }
                let p = self.make(&mut g);
                g.dirty = false;
                drop(g);
                let bytes = om_net::Bytes::from(om_proto::pointer_datagram(&p));
                if conn.send_datagram(bytes.clone()).is_err() && conn.close_reason().is_some() {
                    return;
                }
                last = Some(bytes);
                sent_at = Some(Instant::now());
                resends = 0;
            } else {
                drop(g);
                if let Some(b) = &last {
                    let _ = conn.send_datagram(b.clone());
                }
                resends += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn totals_and_ordering() {
        let p = PointerOut::new(|| 0);
        p.add_rel(1.4, -2.0);
        p.add_rel(0.4, 0.0);
        p.set_abs(0.5, 0.5);
        let a = p.ordered();
        assert_eq!((a.rel_x, a.rel_y, a.abs, a.after), (2, -2, Some((0.5, 0.5)), 0));
        // Updates after a click say so, so the host keeps them behind it.
        p.add_rel(0.0, 1.0);
        let b = p.make(&mut p.inner.lock().unwrap());
        assert_eq!((b.after, b.rel_y), (1, -1));
        assert!(b.seq > a.seq);
    }
}
