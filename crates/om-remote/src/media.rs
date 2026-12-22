//! What a viewer receives (video frames and audio) and how it lines its clock
//! up with the host's. Shared by the desktop viewer and the phone.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use om_net::quinn::Connection;
use om_net::Bytes;
use tokio::sync::mpsc;

/// One encoded frame, whole.
pub struct Frame {
    pub stream_id: u32,
    pub capture_us: u64,
    pub keyframe: bool,
    pub data: Vec<u8>,
    /// Rebuilt from repair data instead of waiting for lost packets.
    pub repaired: bool,
}

/// Hand over frames and audio datagrams as they arrive, until the connection
/// ends or the callback returns false. Call within a tokio runtime.
///
/// Frames arrive on one stream each. They're read concurrently, but handed
/// over strictly in order. Each can be rebuilt from repair datagrams as soon
/// as enough has arrived (see `om_net::fec`).
pub fn receive(
    conn: &Connection,
    mut on_frame: impl FnMut(Frame) -> bool + Send + 'static,
    mut on_audio: impl FnMut(Bytes) -> bool + Send + 'static,
) {
    let fec = om_net::fec::FecInbox::new();
    let (order_tx, mut order_rx) = mpsc::channel::<tokio::task::JoinHandle<anyhow::Result<Frame>>>(64);
    {
        let (conn, fec) = (conn.clone(), fec.clone());
        tokio::spawn(async move {
            while let Ok(stream) = conn.accept_uni().await {
                let fec = fec.clone();
                let h = tokio::spawn(async move {
                    let (h, data, repaired) = om_net::fec::recv_frame(stream, fec).await?;
                    Ok(Frame { stream_id: h.stream_id, capture_us: h.capture_us, keyframe: h.keyframe, data, repaired })
                });
                if order_tx.send(h).await.is_err() {
                    break;
                }
            }
        });
    }
    tokio::spawn(async move {
        while let Some(h) = order_rx.recv().await {
            if let Ok(Ok(frame)) = h.await {
                if !on_frame(frame) {
                    break;
                }
            }
        }
    });
    let conn = conn.clone();
    tokio::spawn(async move {
        let mut audio = true;
        while let Ok(d) = conn.read_datagram().await {
            match d.first() {
                Some(&om_proto::DATAGRAM_FEC) => fec.add(&d),
                _ if audio => audio = on_audio(d),
                _ => {}
            }
        }
    });
}

/// A frame arriving this much later than its spacing when captured was held
/// up on the way (a resend, a queue): a hitch you'd see.
const HITCH_US: i64 = 40_000;

/// Notices frames that were held up on the way.
#[derive(Default)]
pub struct Hitches {
    last: Option<(u64, Instant)>,
}

impl Hitches {
    /// A frame captured at `capture_us` arrived: was it held up?
    pub fn held_up(&mut self, capture_us: u64, now: Instant) -> bool {
        let last = self.last.replace((capture_us, now));
        last.is_some_and(|(cap, at)| now.duration_since(at).as_micros() as i64 - capture_us.saturating_sub(cap) as i64 > HITCH_US)
    }
}

/// Smooth frame pacing: show frames one stream interval apart, instead of the
/// moment each arrives. Network jitter then no longer shows as uneven motion,
/// for about one frame of extra delay (never more than two: frames pile up
/// only that far before the oldest are skipped).
#[derive(Default)]
pub struct Pacer {
    /// When the next frame is due.
    pub next: Option<Instant>,
}

impl Pacer {
    /// Whether to show the oldest waiting frame now (`waiting` frames queued,
    /// one every `interval`); updates the schedule if so.
    pub fn due(&mut self, now: Instant, waiting: usize, interval: Duration) -> bool {
        if waiting == 0 {
            return false;
        }
        // A little early is fine: the display only shows it at its next refresh.
        let slack = interval / 8;
        match self.next {
            Some(next) if now + slack < next => false,
            // On schedule: keep the cadence. Fallen behind: start again from now.
            Some(next) if now < next + interval => {
                self.next = Some(next + interval);
                true
            }
            _ => {
                self.next = Some(now + interval);
                true
            }
        }
    }
}

/// The viewer's clock, in microseconds.
pub fn clock_us() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_micros() as u64
}

/// The host's clock as the viewer estimates it from pings, and the round trip.
#[derive(Default)]
pub struct HostClock {
    rtt_us: AtomicU64,
    /// Host clock minus viewer clock, from the ping with the shortest round
    /// trip (the most accurate); `best_rtt_us` is that round trip.
    offset_us: AtomicI64,
    best_rtt_us: AtomicU64,
    /// The last ping: its number and when it went.
    sent: Mutex<Option<(u64, Instant)>>,
}

impl HostClock {
    pub fn sent(&self, nonce: u64) {
        *self.sent.lock().unwrap() = Some((nonce, Instant::now()));
    }

    /// The answer to ping `nonce`, stamped with the host's clock.
    pub fn answered(&self, nonce: u64, host_us: u64) {
        if let Some((n, at)) = *self.sent.lock().unwrap() {
            if n == nonce {
                self.learn(clock_us(), at.elapsed(), host_us);
            }
        }
    }

    fn learn(&self, now_us: u64, rtt: Duration, host_us: u64) {
        let rtt = rtt.as_micros() as u64;
        self.rtt_us.store(rtt, Ordering::Relaxed);
        // The host stamped its time about half way through the round trip.
        // Trust the quickest round trips most, but let the best one age so
        // drift is followed.
        let best = self.best_rtt_us.load(Ordering::Relaxed);
        if best == 0 || rtt <= best + best / 10 + 500 {
            let mid = now_us as i64 - (rtt / 2) as i64;
            self.offset_us.store(host_us as i64 - mid, Ordering::Relaxed);
            self.best_rtt_us.store(rtt.max(1), Ordering::Relaxed);
        } else {
            self.best_rtt_us.store(best + best / 50 + 1, Ordering::Relaxed);
        }
    }

    /// The last round trip (0 = not known yet).
    pub fn rtt_us(&self) -> u64 {
        self.rtt_us.load(Ordering::Relaxed)
    }

    /// The host's clock now, once a ping has been answered.
    pub fn now_us(&self) -> Option<u64> {
        let known = self.best_rtt_us.load(Ordering::Relaxed) != 0;
        known.then(|| (clock_us() as i64 + self.offset_us.load(Ordering::Relaxed)).max(1) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacer_keeps_an_even_cadence() {
        let iv = Duration::from_millis(16);
        let t0 = Instant::now();
        let mut p = Pacer::default();
        assert!(!p.due(t0, 0, iv), "nothing waiting");
        assert!(p.due(t0, 1, iv), "first frame at once");
        // Two frames arrived together (jitter): the second waits its turn.
        assert!(!p.due(t0 + Duration::from_millis(1), 1, iv));
        assert!(p.due(t0 + Duration::from_millis(15), 1, iv), "a little early is fine");
        assert_eq!(p.next, Some(t0 + iv * 2));
        // Fell well behind (nothing arrived for a while): start again from now.
        let late = t0 + Duration::from_millis(200);
        assert!(p.due(late, 1, iv));
        assert_eq!(p.next, Some(late + iv));
    }

    #[test]
    fn trusts_the_quickest_ping() {
        let c = HostClock::default();
        assert_eq!(c.now_us(), None);
        c.learn(1_000_000, Duration::from_millis(10), 5_000_000);
        assert_eq!(c.offset_us.load(Ordering::Relaxed), 4_005_000);
        // Held up on the way: the estimate stays, the round trip shows.
        c.learn(2_000_000, Duration::from_millis(200), 6_100_000);
        assert_eq!(c.offset_us.load(Ordering::Relaxed), 4_005_000);
        assert_eq!(c.rtt_us(), 200_000);
        assert!(c.now_us().is_some());
    }
}
