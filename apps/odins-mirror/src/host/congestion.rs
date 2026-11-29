//! Keeping the stream live on a connection slower than the video bitrate.
//!
//! Without this, frames the network can't carry yet pile up in QUIC's send
//! buffer and the picture falls seconds behind. Per viewer:
//! - [`InFlight`] tracks frames sent but not yet acknowledged, and learns how
//!   long acknowledgements normally take on this connection (round trip, ACK
//!   delay, jitter). When the oldest frame is well past that, data is queueing
//!   somewhere: new frames are skipped (never queued) until it drains, then the
//!   stream resumes from a fresh keyframe.
//! - [`RateControl`] lowers that viewer's bitrate ceiling while it keeps
//!   falling behind, and raises it again gradually while it keeps up. The
//!   encoder follows the lowest ceiling among its viewers.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use om_net::quinn::SendStream;

/// Lowest bitrate we'll go to; below this the picture isn't worth watching.
pub const MIN_KBPS: u32 = 1500;
/// Queueing delay tolerated on top of the connection's normal ACK time. (Was
/// 120 ms; with lost packets repaired from recovery data, late frames are
/// rarer, so queueing is caught sooner, before it shows as lag.)
pub const SLACK: Duration = Duration::from_millis(80);
/// How far back the normal ACK time is remembered.
const BASELINE_WINDOW: Duration = Duration::from_secs(10);

#[derive(Default)]
pub struct InFlight {
    /// Unacknowledged frames: sequence number -> (sent at, bytes).
    pending: Mutex<BTreeMap<u64, (Instant, usize)>>,
    /// Recent acknowledgements: (when, how long it took, bytes).
    acked: Mutex<VecDeque<(Instant, Duration, usize)>>,
}

impl InFlight {
    /// Watch a sent (finished) frame until the viewer has acknowledged it all.
    pub fn track(self: &Arc<Self>, stream: SendStream, seq: u64, bytes: usize) {
        let sent = Instant::now();
        self.pending.lock().unwrap().insert(seq, (sent, bytes));
        let me = self.clone();
        let stopped = stream.stopped();
        tokio::spawn(async move {
            // Stopped as REPAIRED: the viewer rebuilt it from repair data and
            // has it all, which counts as delivered.
            let acked = match stopped.await {
                Ok(None) => true,
                Ok(Some(code)) => code.into_inner() == om_net::fec::REPAIRED as u64,
                Err(_) => false,
            };
            me.pending.lock().unwrap().remove(&seq);
            if acked {
                let now = Instant::now();
                let mut a = me.acked.lock().unwrap();
                a.push_back((now, now - sent, bytes));
                while a.front().is_some_and(|(t, ..)| now.saturating_duration_since(*t) > BASELINE_WINDOW) {
                    a.pop_front();
                }
            }
        });
    }

    pub fn pending_count(&self) -> usize {
        self.pending.lock().unwrap().len()
    }

    /// The quickest acknowledgement lately: this connection's normal delay
    /// with nothing queued.
    pub fn baseline(&self) -> Option<Duration> {
        self.acked.lock().unwrap().iter().map(|(_, d, _)| *d).min()
    }

    /// How far the oldest unacknowledged frame is past when it should have
    /// been acknowledged: the normal delay (or `rtt` until one is known), plus
    /// the time a frame that size needs at `kbps`.
    pub fn overdue(&self, now: Instant, rtt: Duration, kbps: u32) -> Duration {
        let oldest = self.pending.lock().unwrap().values().min_by_key(|(t, _)| *t).copied();
        let Some((sent, bytes)) = oldest else { return Duration::ZERO };
        let normal = self.baseline().unwrap_or(rtt + Duration::from_millis(30));
        let transmit = Duration::from_micros(bytes as u64 * 8 * 1000 / kbps.max(1) as u64);
        now.saturating_duration_since(sent).saturating_sub(normal + transmit)
    }

    /// What actually got through over the last second, in kbit/s (for logs).
    pub fn delivered_kbps(&self, now: Instant) -> u32 {
        let a = self.acked.lock().unwrap();
        let bytes: usize = a.iter().filter(|(t, ..)| now.saturating_duration_since(*t) <= Duration::from_secs(1)).map(|(.., b)| b).sum();
        (bytes as u64 * 8 / 1000) as u32
    }
}

/// One viewer's bitrate ceiling: cut quickly on congestion, raised slowly.
pub struct RateControl {
    pub max: u32,
    pub limit: u32,
    last_cut: Option<Instant>,
    last_raise: Instant,
    clean_since: Instant,
}

impl RateControl {
    pub fn new(max: u32, now: Instant) -> Self {
        Self { max, limit: max, last_cut: None, last_raise: now, clean_since: now }
    }

    /// The host changed the configured bitrate. A viewer that was keeping up
    /// at the old one moves straight to the new one; one held lower by its
    /// connection stays there (capped at the new rate) and climbs as usual.
    pub fn set_max(&mut self, max: u32) {
        self.limit = if self.limit >= self.max { max } else { self.limit.min(max) };
        self.max = max;
    }

    /// The connection fell behind. Returns the new ceiling if it changed.
    pub fn congested(&mut self, now: Instant) -> Option<u32> {
        self.clean_since = now;
        // At most one cut a second: give the encoder and the queue time to react.
        if self.last_cut.is_some_and(|t| now.saturating_duration_since(t) < Duration::from_secs(1)) {
            return None;
        }
        self.last_cut = Some(now);
        let next = (self.limit * 7 / 10).max(MIN_KBPS.min(self.max));
        (next != self.limit).then(|| {
            self.limit = next;
            next
        })
    }

    /// The connection is keeping up. Returns the new ceiling if it rose.
    pub fn keeping_up(&mut self, now: Instant) -> Option<u32> {
        if self.limit >= self.max
            || now.saturating_duration_since(self.clean_since) < Duration::from_secs(3)
            || now.saturating_duration_since(self.last_raise) < Duration::from_secs(2)
        {
            return None;
        }
        self.limit = (self.limit + self.limit / 8 + 250).min(self.max);
        self.last_raise = now;
        Some(self.limit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cuts_while_behind_then_recovers_slowly() {
        let t0 = Instant::now();
        let mut rc = RateControl::new(30_000, t0);
        assert_eq!(rc.congested(t0), Some(21_000));
        // Same episode: no second cut straight away.
        assert_eq!(rc.congested(t0 + Duration::from_millis(300)), None);
        assert_eq!(rc.congested(t0 + Duration::from_millis(1100)), Some(14_700));
        // Not clean for long enough yet.
        assert_eq!(rc.keeping_up(t0 + Duration::from_secs(3)), None);
        // Clean for 3 s: step up, then at most every 2 s.
        let up = rc.keeping_up(t0 + Duration::from_millis(4200)).unwrap();
        assert!(up > 14_700 && up < 17_000, "{up}");
        assert_eq!(rc.keeping_up(t0 + Duration::from_secs(5)), None);
        // Eventually back at the configured rate, never above it.
        let mut t = t0 + Duration::from_secs(7);
        for _ in 0..100 {
            rc.keeping_up(t);
            t += Duration::from_secs(2);
        }
        assert_eq!(rc.limit, 30_000);
    }

    #[test]
    fn configured_bitrate_changes_live() {
        let t0 = Instant::now();
        let mut rc = RateControl::new(20_000, t0);
        rc.set_max(40_000);
        assert_eq!(rc.limit, 40_000, "keeping up: straight to the new rate");
        rc.congested(t0);
        assert_eq!(rc.limit, 28_000);
        rc.set_max(50_000);
        assert_eq!(rc.limit, 28_000, "held back by the connection: climbs as usual");
        rc.set_max(10_000);
        assert_eq!(rc.limit, 10_000);
    }

    #[test]
    fn never_below_the_floor() {
        let t0 = Instant::now();
        let mut rc = RateControl::new(20_000, t0);
        let mut t = t0;
        for _ in 0..20 {
            rc.congested(t);
            t += Duration::from_secs(2);
        }
        assert_eq!(rc.limit, MIN_KBPS);
    }

    #[test]
    fn overdue_allows_for_normal_delay_and_frame_size() {
        let f = InFlight::default();
        let t0 = Instant::now();
        f.acked.lock().unwrap().push_back((t0, Duration::from_millis(160), 1000));
        // A 100 KB keyframe at 8 Mbit/s needs 100 ms on the wire.
        f.pending.lock().unwrap().insert(1, (t0, 100_000));
        assert_eq!(f.overdue(t0 + Duration::from_millis(250), Duration::from_millis(50), 8000), Duration::ZERO);
        assert_eq!(f.overdue(t0 + Duration::from_millis(400), Duration::from_millis(50), 8000), Duration::from_millis(140));
        assert!(InFlight::default().overdue(t0, Duration::from_millis(50), 8000).is_zero());
    }
}
