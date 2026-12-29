//! Remote input on the host: one thread applies every viewer's mouse and keys
//! through the arbiter (the host's own mouse always wins).
//!
//! Mouse movement arrives as `Pointer` updates (running totals, by datagram):
//! each one is turned into the move from the last applied update, so a lost
//! update just makes the next one a little bigger. Clicks and wheel turns in
//! desktop mode carry the pointer they happened at and are ordered: updates
//! sent after one wait here until it arrives.
//!
//! With smoothing on (Settings › Sharing), updates are replayed spaced as the
//! viewer sent them, a few milliseconds late (see [`Playout`]), so a game sees
//! steady motion rather than the bunches the network delivers.
//!
//! The host's user can take the keyboard or the mouse away from any viewer
//! (the Sharing tab): that viewer's input of that kind is dropped here, and
//! anything they held down is let go.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use om_input::owed::Owed;
use om_input::{ArbiterConfig, Decision, HostActivity, InputArbiter, ScreenMap};
use om_proto::{HostMsg, InputEvent, Pointer};
use tokio::sync::watch;

pub enum InputCmd {
    /// A key, click or wheel turn; `pointer`: where the mouse was (ordered event).
    Remote { client: u64, ev: InputEvent, pointer: Option<Pointer>, map: ScreenMap },
    /// A mouse update.
    Pointer { client: u64, p: Pointer, map: ScreenMap },
    Host(HostActivity),
    ClientGone(u64),
    Config(ArbiterConfig),
    /// Replay viewers' mouse movement evenly spaced (see [`Playout`]).
    Smooth(bool),
    /// What one viewer may control.
    Allow { client: u64, allowed: Allowed },
}

/// What the host lets one viewer control. All on when they connect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Allowed {
    pub keyboard: bool,
    pub mouse: bool,
    /// Handled by [`crate::pads`].
    pub controller: bool,
}

impl Allowed {
    /// What they can't do, to add to a line about them: ", no mouse".
    /// `has_controller`: they've connected one.
    pub fn limits(&self, has_controller: bool) -> &'static str {
        match (self.keyboard, self.mouse, self.controller || !has_controller) {
            (true, true, true) => "",
            (true, true, false) => ", no controller",
            (true, false, true) => ", no mouse",
            (false, true, true) => ", no keyboard",
            (true, false, false) => ", only keyboard",
            (false, true, false) => ", only mouse",
            (false, false, _) if self.controller && has_controller => ", only controller",
            (false, false, _) => ", view only",
        }
    }
}

impl Default for Allowed {
    fn default() -> Self {
        Self { keyboard: true, mouse: true, controller: true }
    }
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
    playout: Playout,
    allowed: Allowed,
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

/// Smoothing: each update is applied at the time it was sent plus a fixed
/// delay, the quickest delivery lately plus a small buffer for jitter (twice
/// the average, between 1 and 12 ms). Updates the network bunched together
/// come out as evenly spaced as the viewer sent them.
#[derive(Default)]
struct Playout {
    /// Quickest delivery (arrival minus sent, µs, on the host's clock) and when seen.
    base: Option<(i64, Instant)>,
    /// Average lateness beyond `base`, µs.
    jitter: f64,
    queue: VecDeque<(Instant, Pointer, ScreenMap)>,
}

const PLAYOUT_MIN: Duration = Duration::from_millis(1);
const PLAYOUT_MAX: Duration = Duration::from_millis(12);
/// The quickest delivery is forgotten after this, so a slower path is followed.
const BASE_WINDOW: Duration = Duration::from_secs(2);

impl Playout {
    /// When to apply an update sent at `sent_us` that arrived now (`now`,
    /// `now_us` on the host's clock).
    fn due(&mut self, sent_us: u64, now: Instant, now_us: u64) -> Instant {
        let delay = now_us as i64 - sent_us as i64;
        let base = match self.base {
            Some((b, at)) if b <= delay && now.duration_since(at) < BASE_WINDOW => b,
            _ => {
                self.base = Some((delay, now));
                delay
            }
        };
        let late = (delay - base) as f64;
        self.jitter += (late - self.jitter) / 16.0;
        let buffer = Duration::from_micros((self.jitter * 2.0) as u64).clamp(PLAYOUT_MIN, PLAYOUT_MAX);
        let wait = (base + buffer.as_micros() as i64 - delay).max(0) as u64;
        // Never ahead of an update queued before it.
        let at = now + Duration::from_micros(wait);
        self.queue.back().map_or(at, |(last, ..)| at.max(*last))
    }

    fn next_due(&self) -> Option<Instant> {
        self.queue.front().map(|(at, ..)| *at)
    }
}

/// Longest a mouse update waits for the click sent before it.
const MAX_HOLD: Duration = Duration::from_millis(500);

type InjectFn<'a> = Box<dyn FnMut(&InputEvent, Option<&ScreenMap>) + 'a>;

/// Everything the input thread keeps.
struct Inputs<'a> {
    arbiter: InputArbiter,
    remotes: HashMap<u64, Remote>,
    smooth: bool,
    inject: InjectFn<'a>,
    /// Keys let go of, until it's sure they came up.
    owed: Rc<RefCell<Owed>>,
}

impl Inputs<'_> {
    /// Apply `p` now. Moves pass the arbiter like any mouse event; while the
    /// host's user has the mouse they're dropped, but still count as applied
    /// (so nothing jumps when it's handed back).
    fn apply(&mut self, client: u64, p: &Pointer, map: &ScreenMap) {
        let Some(r) = self.remotes.get_mut(&client) else { return };
        // Movement while the mouse is taken away still counts as applied, so
        // the pointer doesn't jump when it's given back.
        let allowed = r.allowed.mouse;
        for ev in r.advance(p) {
            if allowed && self.arbiter.filter_remote(&ev) == Decision::Inject {
                (self.inject)(&ev, Some(map));
            }
        }
    }

    /// Apply what's queued for smoothing, up to `until` (all of it if None).
    fn play(&mut self, client: u64, until: Option<Instant>) {
        loop {
            let Some(r) = self.remotes.get_mut(&client) else { return };
            match r.playout.queue.front() {
                Some((at, ..)) if until.is_none_or(|u| *at <= u) => {
                    let (_, p, map) = r.playout.queue.pop_front().unwrap();
                    self.apply(client, &p, &map);
                }
                _ => return,
            }
        }
    }

    /// A mouse update that may be applied (no ordered event before it is missing).
    fn pointer(&mut self, client: u64, p: Pointer, map: ScreenMap, now: Instant) {
        let smooth = self.smooth && p.sent_us != 0;
        let Some(r) = self.remotes.get_mut(&client) else { return };
        if smooth {
            let at = r.playout.due(p.sent_us, now, crate::clock_us());
            if at > now {
                r.playout.queue.push_back((at, p, map));
                return;
            }
        }
        self.play(client, None);
        self.apply(client, &p, &map);
    }

    /// A key, click or wheel turn (`pointer`: where the mouse was, for ordered events).
    fn remote(&mut self, client: u64, ev: InputEvent, pointer: Option<Pointer>, map: ScreenMap, now: Instant) {
        let allowed = self.remotes.entry(client).or_default().allowed;
        if let Some(p) = pointer {
            // Everything before the click first, then where it was.
            self.play(client, None);
            self.apply(client, &p, &map);
        }
        let ok = if ev.is_mouse() { allowed.mouse } else { allowed.keyboard };
        if ok && self.arbiter.filter_remote(&ev) == Decision::Inject {
            (self.inject)(&ev, Some(&map));
        }
        if pointer.is_some() {
            let r = self.remotes.get_mut(&client).unwrap();
            r.events = r.events.wrapping_add(1);
            if let Some((held, hmap, since)) = r.held.take() {
                if r.ready(&held) {
                    self.pointer(client, held, hmap, now);
                } else {
                    r.held = Some((held, hmap, since));
                }
            }
        }
    }

    /// Change what a viewer may control; let go of what they held of what's taken away.
    fn allow(&mut self, client: u64, allowed: Allowed, map: Option<&ScreenMap>) {
        let r = self.remotes.entry(client).or_default();
        let was = std::mem::replace(&mut r.allowed, allowed);
        for ev in self.arbiter.release(was.mouse && !allowed.mouse, was.keyboard && !allowed.keyboard) {
            (self.inject)(&ev, map);
        }
    }

    fn next_due(&self) -> Option<Instant> {
        self.remotes.values().filter_map(|r| r.playout.next_due()).min()
    }

    /// Repeat releases that never arrived (see [`om_input::owed`]).
    fn settle(&mut self, map: Option<&ScreenMap>, now: Instant) {
        let again = self.owed.borrow_mut().due(now, om_input::key_down);
        for ev in &again {
            tracing::info!("{ev:?} didn't arrive: letting go again");
            (self.inject)(ev, map);
        }
        self.owed.borrow_mut().repeated(&again);
    }
}

/// Runs until `rx` closes. `inject` presses keys and moves the mouse for real
/// (the map: which screen the event is about).
pub fn input_loop(cfg: ArbiterConfig, smooth: bool, rx: std_mpsc::Receiver<InputCmd>, lock_tx: watch::Sender<bool>, mut inject: impl FnMut(&InputEvent, &ScreenMap)) {
    let owed = Rc::new(RefCell::new(Owed::default()));
    let watched = owed.clone();
    let inject = move |ev: &InputEvent, map: Option<&ScreenMap>| {
        if let Some(map) = map {
            inject(ev, map);
            watched.borrow_mut().injected(ev, Instant::now());
        }
    };
    let mut s = Inputs { arbiter: InputArbiter::new(cfg), remotes: HashMap::new(), smooth, inject: Box::new(inject), owed };
    // Releases are sent to the monitor the last remote event targeted.
    let mut last_map: Option<ScreenMap> = None;
    loop {
        // Smoothed updates due within a few milliseconds: poll at 1 ms (sleeps
        // are precise; waiting on a channel isn't, on Windows).
        let soon = s.next_due().filter(|d| d.saturating_duration_since(Instant::now()) < Duration::from_millis(20));
        let cmd = match soon {
            Some(due) => match rx.try_recv() {
                Ok(c) => Ok(c),
                Err(std_mpsc::TryRecvError::Empty) => {
                    std::thread::sleep(due.saturating_duration_since(Instant::now()).min(Duration::from_millis(1)));
                    Err(std_mpsc::RecvTimeoutError::Timeout)
                }
                Err(std_mpsc::TryRecvError::Disconnected) => Err(std_mpsc::RecvTimeoutError::Disconnected),
            },
            // With no remote input, only the host's own idle time runs out.
            None => rx.recv_timeout(Duration::from_millis(if s.remotes.is_empty() { 250 } else { 20 })),
        };
        let now = Instant::now();
        let mut changes = vec![s.arbiter.tick(now)];
        match cmd {
            Ok(InputCmd::Host(act)) => changes.push(s.arbiter.on_host_activity(act, now)),
            Ok(InputCmd::Pointer { client, p, map }) => {
                last_map = Some(map);
                let r = s.remotes.entry(client).or_default();
                if r.ready(&p) {
                    s.pointer(client, p, map, now);
                } else if r.held.as_ref().is_none_or(|(h, ..)| newer(p.seq, h.seq)) {
                    let since = r.held.as_ref().map_or(now, |(.., t)| *t);
                    r.held = Some((p, map, since));
                }
            }
            Ok(InputCmd::Remote { client, ev, pointer, map }) => {
                last_map = Some(map);
                s.remote(client, ev, pointer, map, now);
            }
            Ok(InputCmd::Allow { client, allowed }) => {
                tracing::info!("viewer {client}: keyboard {}, mouse {}", on_off(allowed.keyboard), on_off(allowed.mouse));
                s.allow(client, allowed, last_map.as_ref());
            }
            Ok(InputCmd::ClientGone(client)) => {
                s.remotes.remove(&client);
                for ev in s.arbiter.release_all() {
                    (s.inject)(&ev, last_map.as_ref());
                }
            }
            Ok(InputCmd::Config(cfg)) => {
                tracing::info!("input settings: cooldown {:?}, block keyboard {}", cfg.cooldown, cfg.block_keyboard);
                s.arbiter.set_config(cfg);
            }
            Ok(InputCmd::Smooth(on)) => {
                if on != s.smooth {
                    tracing::info!("smooth viewers' mouse: {}", if on { "on" } else { "off" });
                    s.smooth = on;
                    let clients: Vec<u64> = s.remotes.keys().copied().collect();
                    for c in clients {
                        s.play(c, None);
                    }
                }
            }
            Err(std_mpsc::RecvTimeoutError::Timeout) => {}
            Err(std_mpsc::RecvTimeoutError::Disconnected) => return,
        }
        let clients: Vec<u64> = s.remotes.keys().copied().collect();
        for c in clients {
            // Smoothed updates that are due.
            s.play(c, Some(Instant::now()));
            // An ordered event that never came (dropped before it got here):
            // don't keep the mouse waiting for it.
            let r = s.remotes.get_mut(&c).unwrap();
            if let Some((held, hmap, _)) = r.held.take_if(|(.., since)| now.duration_since(*since) > MAX_HOLD) {
                tracing::debug!("a mouse update waited too long for a click; applying it");
                r.events = held.after;
                s.pointer(c, held, hmap, now);
            }
        }
        for ch in changes.into_iter().flatten() {
            for ev in &ch.release {
                (s.inject)(ev, last_map.as_ref());
            }
            tracing::info!(
                "{}",
                if ch.locked { "host is using the mouse: remote mouse blocked" } else { "host idle: remote mouse resumed" }
            );
            let _ = lock_tx.send(ch.locked);
        }
        s.settle(last_map.as_ref(), Instant::now());
    }
}

fn on_off(on: bool) -> &'static str {
    if on {
        "on"
    } else {
        "off"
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
    /// `now_us`: the host's clock (`crate::clock_us`).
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
    fn playout_restores_the_spacing_the_network_bunched() {
        let mut po = Playout::default();
        let t0 = Instant::now();
        let ms = |n: u64| Duration::from_millis(n);
        let us = |d: Duration| d.as_micros() as u64;
        // Sent 1 ms apart; the first arrived after 20 ms (the quickest).
        let first = po.due(1_000_000, t0, 1_000_000 + us(ms(20)));
        assert_eq!(first, t0 + PLAYOUT_MIN, "the quickest waits only the smallest buffer");
        // A jittery path: deliveries take 20 or 28 ms. The buffer grows to suit.
        for i in 1..200u64 {
            let sent = 1_000_000 + i * 1000;
            let delay = if i % 2 == 0 { 20_000 } else { 28_000 };
            po.due(sent, t0 + ms(i), sent + delay);
        }
        assert!(po.jitter > 2_000.0);
        // Two updates sent 1 ms apart arrive together: they go out apart again.
        let sent = 1_000_000 + 300_000;
        let arrive = t0 + ms(300);
        let now_us = sent + 1000 + 23_000; // within the buffer
        let a = po.due(sent, arrive, now_us);
        po.queue.push_back((a, Pointer::default(), dummy_map()));
        let b = po.due(sent + 1000, arrive, now_us);
        assert!(b > a, "spaced apart again, in order");
        assert!(b <= arrive + PLAYOUT_MAX);
    }

    #[test]
    fn input_the_host_took_away_is_dropped_and_let_go() {
        use om_proto::{HidKey, MouseButton};
        use std::{cell::RefCell, rc::Rc};
        let injected: Rc<RefCell<Vec<InputEvent>>> = Rc::default();
        let log = injected.clone();
        let mut s = Inputs {
            arbiter: InputArbiter::new(ArbiterConfig::default()),
            remotes: HashMap::new(),
            smooth: false,
            inject: Box::new(move |ev: &InputEvent, _: Option<&ScreenMap>| log.borrow_mut().push(*ev)),
            owed: Rc::default(),
        };
        let (map, now) = (dummy_map(), Instant::now());
        let key = |pressed| InputEvent::Key { key: HidKey(0x04), pressed };
        let click = |pressed| InputEvent::MouseButton { button: MouseButton::Left, pressed };
        let take = |v: &Rc<RefCell<Vec<InputEvent>>>| std::mem::take(&mut *v.borrow_mut());

        // Allowed by default.
        s.remote(1, key(true), None, map, now);
        s.remote(1, click(true), None, map, now);
        assert_eq!(take(&injected), vec![key(true), click(true)]);

        // Keyboard taken away: the held key is let go, the mouse button isn't.
        s.allow(1, Allowed { keyboard: false, mouse: true, controller: true }, Some(&map));
        assert_eq!(take(&injected), vec![key(false)]);
        s.remote(1, key(true), None, map, now);
        assert!(take(&injected).is_empty(), "keys are dropped");
        s.remote(1, click(false), None, map, now);
        assert_eq!(take(&injected), vec![click(false)], "the mouse still works");

        // Mouse taken away: movement counts as applied but isn't injected.
        s.allow(1, Allowed { keyboard: false, mouse: false, controller: true }, Some(&map));
        s.pointer(1, p(1, (5, 5), None, 0), map, now);
        assert!(take(&injected).is_empty());
        // Given back: only movement after this point is applied.
        s.allow(1, Allowed::default(), Some(&map));
        s.pointer(1, p(2, (7, 5), None, 0), map, now);
        assert_eq!(take(&injected), vec![InputEvent::MouseMoveRel { dx: 2, dy: 0 }]);
    }

    fn dummy_map() -> ScreenMap {
        let r = om_input::Rect { x: 0.0, y: 0.0, w: 1.0, h: 1.0 };
        ScreenMap { monitor: r, desktop: r }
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
