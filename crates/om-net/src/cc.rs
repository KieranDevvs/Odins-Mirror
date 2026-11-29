//! Congestion control that doesn't mistake random loss for a full queue.
//!
//! Cubic halves its window (and with it the sending rate) for every lost
//! packet, as if each loss meant a router queue had overflowed. On Wi-Fi and
//! across the internet, packets are also lost at random, with no queue
//! anywhere: then Cubic chokes the stream for nothing (1-3% random loss on an
//! otherwise fast link held video to a fraction of a megabit). Real
//! congestion shows as a growing round trip before any loss, so here a loss
//! only counts when the round trip has risen above the path's minimum, or
//! for persistent congestion. The host's own rate control (see the app's
//! `congestion` module) watches delay on top of this.

use std::any::Any;
use std::sync::Arc;
use std::time::{Duration, Instant};

use quinn::congestion::{Controller, ControllerFactory, ControllerMetrics, Cubic, CubicConfig};
use quinn_proto::RttEstimator;

/// A loss counts as congestion when the smoothed round trip is this far over
/// the minimum (or a quarter of the minimum, if that's more).
const QUEUE_SIGN: Duration = Duration::from_millis(10);

#[derive(Default)]
pub struct LossTolerantConfig {
    cubic: Arc<CubicConfig>,
}

impl ControllerFactory for LossTolerantConfig {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        Box::new(LossTolerant { cubic: Cubic::new(self.cubic.clone(), now, current_mtu), queueing: false, ignored: 0 })
    }
}

#[derive(Clone)]
pub struct LossTolerant {
    cubic: Cubic,
    /// The round trip is up: data is queueing somewhere.
    queueing: bool,
    /// Losses not treated as congestion (for tests and logs).
    ignored: u64,
}

/// Round trip `smoothed` against the path's minimum: queueing?
fn queueing(smoothed: Duration, min: Duration) -> bool {
    smoothed > min + QUEUE_SIGN.max(min / 4)
}

impl Controller for LossTolerant {
    fn on_sent(&mut self, now: Instant, bytes: u64, last_packet_number: u64) {
        self.cubic.on_sent(now, bytes, last_packet_number);
    }

    fn on_ack(&mut self, now: Instant, sent: Instant, bytes: u64, app_limited: bool, rtt: &RttEstimator) {
        self.queueing = queueing(rtt.get(), rtt.min());
        self.cubic.on_ack(now, sent, bytes, app_limited, rtt);
    }

    fn on_end_acks(&mut self, now: Instant, in_flight: u64, app_limited: bool, largest_packet_num_acked: Option<u64>) {
        self.cubic.on_end_acks(now, in_flight, app_limited, largest_packet_num_acked);
    }

    fn on_congestion_event(&mut self, now: Instant, sent: Instant, is_persistent_congestion: bool, lost_bytes: u64) {
        if self.queueing || is_persistent_congestion {
            self.cubic.on_congestion_event(now, sent, is_persistent_congestion, lost_bytes);
        } else {
            self.ignored += 1;
        }
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.cubic.on_mtu_update(new_mtu);
    }

    fn window(&self) -> u64 {
        self.cubic.window()
    }

    fn metrics(&self) -> ControllerMetrics {
        self.cubic.metrics()
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        self.cubic.initial_window()
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loss_without_a_rising_round_trip_is_not_congestion() {
        let ms = Duration::from_millis;
        assert!(!queueing(ms(42), ms(40)), "jitter");
        assert!(queueing(ms(60), ms(40)), "a queue");
        assert!(!queueing(ms(9), ms(1)), "LAN: small absolute rises don't count");
        assert!(queueing(ms(130), ms(100)), "long paths: a quarter of the minimum");
    }

    #[test]
    fn ignored_losses_keep_the_window() {
        let now = Instant::now();
        let mut c = Arc::new(LossTolerantConfig::default()).build(now, 1200);
        let before = c.window();
        c.on_congestion_event(now, now, false, 1200);
        assert_eq!(c.window(), before);
        // Persistent congestion always counts.
        c.on_congestion_event(now, now, true, 1200);
        assert!(c.window() < before);
    }
}
