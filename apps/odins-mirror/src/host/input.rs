//! Remote input on the host: one thread applies every viewer's mouse and keys
//! through the arbiter (the host's own mouse always wins).
//!
//! Mouse movement arrives as `Pointer` updates (running totals, by datagram):
//! each one is turned into the move from the last applied update, so a lost
//! update just makes the next one a little bigger. Clicks and wheel turns in
//! desktop mode carry the pointer they happened at and are ordered: updates
//! sent after one wait here until it arrives.

use std::collections::HashMap;
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use om_input::{ArbiterConfig, Decision, HostActivity, InputArbiter, ScreenMap};
use om_proto::{HostMsg, InputEvent, Pointer};
use tokio::sync::watch;

use super::access;

pub enum InputCmd {
    /// A key, click or wheel turn; `pointer`: where the mouse was (ordered event).
    Remote { client: u64, ev: InputEvent, pointer: Option<Pointer>, map: ScreenMap },
    /// A mouse update.
    Pointer { client: u64, p: Pointer, map: ScreenMap },
    Host(HostActivity),
    ClientGone(u64),
    Config(ArbiterConfig),
}

/// What has been applied of one viewer's mouse.
#[derive(Default)]
struct Remote {
    seq: Option<u32>,
    rel: (i64, i64),
    abs: Option<(f32, f32)>,
    /// Ordered events applied.
    events: u32,
    /// The newest update that has to wait for an ordered event, and since when.
    held: Option<(Pointer, ScreenMap, Instant)>,
}

/// `a` comes after `b` (sequence numbers wrap).
fn newer(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

impl Remote {
    /// The moves that take the mouse from what was applied to `p` (nothing
    /// if `p` is old or a repeat), and remember `p` as applied.
    fn advance(&mut self, p: &Pointer) -> Vec<InputEvent> {
        if self.seq.is_some_and(|s| !newer(p.seq, s)) {
            return Vec::new();
        }
        self.seq = Some(p.seq);
        let mut out = Vec::new();
        if let Some((x, y)) = p.abs.filter(|a| Some(*a) != self.abs) {
            out.push(InputEvent::MouseMoveAbs { x, y });
            self.abs = p.abs;
        }
        let (dx, dy) = (p.rel_x - self.rel.0, p.rel_y - self.rel.1);
        self.rel = (p.rel_x, p.rel_y);
        if dx != 0 || dy != 0 {
            let clamp = |v: i64| v.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
            out.push(InputEvent::MouseMoveRel { dx: clamp(dx), dy: clamp(dy) });
        }
        out
    }

    /// Every ordered event sent before `p` has been applied.
    fn ready(&self, p: &Pointer) -> bool {
        !newer(p.after, self.events)
    }
}

/// Longest a mouse update waits for the click sent before it.
const MAX_HOLD: Duration = Duration::from_millis(500);

pub fn input_loop(cfg: ArbiterConfig, rx: std_mpsc::Receiver<InputCmd>, lock_tx: watch::Sender<bool>) {
    let mut injector = match om_input::create_injector() {
        Ok(i) => Some(i),
        Err(e) => {
            tracing::error!("input injection unavailable, clients will be view-only: {e:#}");
            None
        }
    };
    // Releases are sent to the monitor the last remote event targeted.
    let mut last_map: Option<ScreenMap> = None;
    let mut inject = |ev: &InputEvent, map: Option<&ScreenMap>| {
        let Some(map) = map else { return };
        // Admin windows and the secure desktop are only reachable through the
        // system helper (running as SYSTEM); everything else, or without it,
        // is injected from here.
        let a = access::get();
        let secure = a.secure_desktop && access::secure_active();
        if (a.admin_windows || secure) && crate::helper::inject(std::slice::from_ref(ev), map, a.secure_desktop) {
            return;
        }
        if let Some(inj) = injector.as_mut() {
            if let Err(e) = inj.inject(ev, map) {
                tracing::debug!("inject {ev:?}: {e:#}");
            }
        }
    };
    let mut arbiter = InputArbiter::new(cfg);
    let mut remotes: HashMap<u64, Remote> = HashMap::new();
    // Moves pass the arbiter like any mouse event; while the host's user has
    // the mouse they're dropped, but still count as applied (so nothing jumps
    // when it's handed back).
    let moves = |arbiter: &mut InputArbiter, inject: &mut dyn FnMut(&InputEvent, Option<&ScreenMap>), evs: Vec<InputEvent>, map: &ScreenMap| {
        for ev in evs {
            if arbiter.filter_remote(&ev) == Decision::Inject {
                inject(&ev, Some(map));
            }
        }
    };
    loop {
        let cmd = rx.recv_timeout(Duration::from_millis(20));
        let now = Instant::now();
        let mut changes = vec![arbiter.tick(now)];
        match cmd {
            Ok(InputCmd::Host(act)) => changes.push(arbiter.on_host_activity(act, now)),
            Ok(InputCmd::Pointer { client, p, map }) => {
                last_map = Some(map);
                let r = remotes.entry(client).or_default();
                if r.ready(&p) {
                    let evs = r.advance(&p);
                    moves(&mut arbiter, &mut inject, evs, &map);
                } else if r.held.as_ref().is_none_or(|(h, ..)| newer(p.seq, h.seq)) {
                    let since = r.held.as_ref().map_or(now, |(.., t)| *t);
                    r.held = Some((p, map, since));
                }
            }
            Ok(InputCmd::Remote { client, ev, pointer, map }) => {
                last_map = Some(map);
                let r = remotes.entry(client).or_default();
                if let Some(p) = pointer {
                    let evs = r.advance(&p);
                    moves(&mut arbiter, &mut inject, evs, &map);
                }
                if arbiter.filter_remote(&ev) == Decision::Inject {
                    inject(&ev, Some(&map));
                }
                if pointer.is_some() {
                    r.events = r.events.wrapping_add(1);
                    if let Some((held, hmap, since)) = r.held.take() {
                        if r.ready(&held) {
                            let evs = r.advance(&held);
                            moves(&mut arbiter, &mut inject, evs, &hmap);
                        } else {
                            r.held = Some((held, hmap, since));
                        }
                    }
                }
            }
            Ok(InputCmd::ClientGone(client)) => {
                remotes.remove(&client);
                for ev in arbiter.release_all() {
                    inject(&ev, last_map.as_ref());
                }
            }
            Ok(InputCmd::Config(cfg)) => {
                tracing::info!("input settings: cooldown {:?}, block keyboard {}", cfg.cooldown, cfg.block_keyboard);
                arbiter.set_config(cfg);
            }
            Err(std_mpsc::RecvTimeoutError::Timeout) => {}
            Err(std_mpsc::RecvTimeoutError::Disconnected) => return,
        }
        // An ordered event that never came (dropped before it got here):
        // don't keep the mouse waiting for it.
        for r in remotes.values_mut() {
            if let Some((held, hmap, _)) = r.held.take_if(|(.., since)| now.duration_since(*since) > MAX_HOLD) {
                tracing::debug!("a mouse update waited too long for a click; applying it");
                r.events = held.after;
                let evs = r.advance(&held);
                moves(&mut arbiter, &mut inject, evs, &hmap);
            }
        }
        for ch in changes.into_iter().flatten() {
            for ev in &ch.release {
                inject(ev, last_map.as_ref());
            }
            tracing::info!(
                "{}",
                if ch.locked { "host is using the mouse: remote mouse blocked" } else { "host idle: remote mouse resumed" }
            );
            let _ = lock_tx.send(ch.locked);
        }
    }
}

/// How one viewer's mouse updates are arriving, reported back to it.
pub struct Arrival {
    last: Option<(u32, u64, u64)>,
    delay_sum: u64,
    delay_n: u64,
    stalls: u32,
    worst_us: u64,
    since: Instant,
}

/// Updates sent this close together that arrive this much further apart were
/// held up on the way (a lost packet, a queue).
const STALL: u64 = 25_000;
const REPORT_EVERY: Duration = Duration::from_secs(2);

impl Default for Arrival {
    fn default() -> Self {
        Self { last: None, delay_sum: 0, delay_n: 0, stalls: 0, worst_us: 0, since: Instant::now() }
    }
}

impl Arrival {
    /// `now_us`: the host's clock (`video::clock_us`).
    pub fn add(&mut self, p: &Pointer, now_us: u64) {
        if self.last.is_some_and(|(seq, ..)| !newer(p.seq, seq)) {
            return; // a repeat
        }
        if p.sent_us != 0 {
            self.delay_sum += now_us.saturating_sub(p.sent_us);
            self.delay_n += 1;
            if let Some((_, sent, arrived)) = self.last.filter(|(_, s, _)| *s != 0) {
                let late = now_us.saturating_sub(arrived).saturating_sub(p.sent_us.saturating_sub(sent));
                if late >= STALL {
                    self.stalls += 1;
                    self.worst_us = self.worst_us.max(late);
                }
            }
        }
        self.last = Some((p.seq, p.sent_us, now_us));
    }

    /// Every couple of seconds while the mouse moves: the report to send.
    pub fn report(&mut self, now: Instant) -> Option<HostMsg> {
        if now.duration_since(self.since) < REPORT_EVERY {
            return None;
        }
        self.since = now;
        if self.delay_n == 0 && self.stalls == 0 {
            return None;
        }
        let msg = HostMsg::InputStats {
            delay_us: (self.delay_sum / self.delay_n.max(1)).min(u32::MAX as u64) as u32,
            stalls: self.stalls,
            worst_stall_ms: (self.worst_us / 1000) as u32,
        };
        (self.delay_sum, self.delay_n, self.stalls, self.worst_us) = (0, 0, 0, 0);
        Some(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(seq: u32, rel: (i64, i64), abs: Option<(f32, f32)>, after: u32) -> Pointer {
        Pointer { seq, rel_x: rel.0, rel_y: rel.1, abs, after, sent_us: 0 }
    }

    #[test]
    fn totals_become_moves_and_losses_cost_nothing() {
        let mut r = Remote::default();
        assert_eq!(r.advance(&p(1, (3, 0), None, 0)), vec![InputEvent::MouseMoveRel { dx: 3, dy: 0 }]);
        // Update 2 was lost: 3 carries its motion too.
        assert_eq!(r.advance(&p(3, (10, -4), None, 0)), vec![InputEvent::MouseMoveRel { dx: 7, dy: -4 }]);
        // Late or repeated updates do nothing.
        assert!(r.advance(&p(2, (5, 0), None, 0)).is_empty());
        assert!(r.advance(&p(3, (10, -4), None, 0)).is_empty());
        // Absolute positions only when they change.
        assert_eq!(r.advance(&p(4, (10, -4), Some((0.5, 0.5)), 0)), vec![InputEvent::MouseMoveAbs { x: 0.5, y: 0.5 }]);
        assert!(r.advance(&p(5, (10, -4), Some((0.5, 0.5)), 0)).is_empty());
    }

    #[test]
    fn sequence_numbers_wrap() {
        assert!(newer(0, u32::MAX));
        assert!(!newer(u32::MAX, 0));
        let mut r = Remote { seq: Some(u32::MAX), ..Default::default() };
        assert_eq!(r.advance(&p(0, (1, 0), None, 0)).len(), 1);
    }

    #[test]
    fn updates_wait_for_the_click_before_them() {
        let r = Remote::default();
        assert!(r.ready(&p(1, (0, 0), None, 0)));
        assert!(!r.ready(&p(2, (0, 0), None, 1)), "sent after click #1, which hasn't arrived");
        let r = Remote { events: 1, ..Default::default() };
        assert!(r.ready(&p(2, (0, 0), None, 1)));
    }

    #[test]
    fn arrival_counts_hold_ups() {
        let mut a = Arrival::default();
        let at = |seq, sent| Pointer { seq, sent_us: sent, ..Default::default() };
        a.add(&at(1, 1_000_000), 1_010_000);
        a.add(&at(2, 1_001_000), 1_011_000); // on time
        a.add(&at(3, 1_002_000), 1_060_000); // 48 ms late
        a.add(&at(3, 1_002_000), 1_070_000); // a repeat: ignored
        a.since = Instant::now() - REPORT_EVERY;
        match a.report(Instant::now()) {
            Some(HostMsg::InputStats { delay_us, stalls, worst_stall_ms }) => {
                assert_eq!((stalls, worst_stall_ms), (1, 48));
                assert_eq!(delay_us, (10_000 + 10_000 + 58_000) / 3);
            }
            other => panic!("{other:?}"),
        }
    }
}
