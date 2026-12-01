//! Host-priority input arbitration.
//!
//! Rules:
//! 1. Physical host mouse activity (motion past a small jitter threshold, any
//!    click, any scroll) engages the lock.
//! 2. While locked, remote *mouse* events are dropped. Remote keyboard events
//!    are dropped too only if `block_keyboard` is set.
//! 3. When the lock engages, any remote buttons/keys currently held down are
//!    released, so a remote drag can't leave a button stuck while the host
//!    user is driving.
//! 4. The lock releases once the host has been idle for `cooldown`.
//!
//! The arbiter is pure logic (time is passed in), so it is fully unit-testable.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use om_proto::{HidKey, InputEvent, MouseButton};

#[derive(Debug, Clone)]
pub struct ArbiterConfig {
    /// How long the host must be idle before remote input is accepted again.
    pub cooldown: Duration,
    /// Motion smaller than this (in host pixels, accumulated over
    /// `jitter_window`) is treated as sensor noise / a bumped desk, not intent.
    pub move_threshold_px: f64,
    pub jitter_window: Duration,
    /// Also block remote keyboard while the host is active (host keyboard
    /// activity then engages the lock as well).
    pub block_keyboard: bool,
}

impl Default for ArbiterConfig {
    fn default() -> Self {
        Self {
            cooldown: Duration::from_millis(500),
            move_threshold_px: 3.0,
            jitter_window: Duration::from_millis(100),
            block_keyboard: false,
        }
    }
}

/// Physical input observed on the host machine.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HostActivity {
    Motion { dx: f64, dy: f64 },
    Button,
    Scroll,
    Key,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Inject,
    Drop,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LockChange {
    pub locked: bool,
    /// Events to inject immediately (releases for held remote buttons/keys).
    pub release: Vec<InputEvent>,
}

pub struct InputArbiter {
    cfg: ArbiterConfig,
    locked: bool,
    last_host_activity: Option<Instant>,
    jitter_start: Option<Instant>,
    jitter_accum: f64,
    remote_buttons: HashSet<MouseButton>,
    remote_keys: HashSet<HidKey>,
}

impl InputArbiter {
    pub fn new(cfg: ArbiterConfig) -> Self {
        Self {
            cfg,
            locked: false,
            last_host_activity: None,
            jitter_start: None,
            jitter_accum: 0.0,
            remote_buttons: HashSet::new(),
            remote_keys: HashSet::new(),
        }
    }

    pub fn is_locked(&self) -> bool {
        self.locked
    }

    /// Apply new settings (e.g. from the host GUI) without losing lock/press state.
    pub fn set_config(&mut self, cfg: ArbiterConfig) {
        self.cfg = cfg;
    }

    pub fn config(&self) -> &ArbiterConfig {
        &self.cfg
    }

    /// Feed one physical host input event. Returns `Some` if the lock engaged.
    pub fn on_host_activity(&mut self, act: HostActivity, now: Instant) -> Option<LockChange> {
        let counts = match act {
            HostActivity::Button | HostActivity::Scroll => true,
            HostActivity::Key => self.cfg.block_keyboard,
            HostActivity::Motion { dx, dy } => {
                let fresh = match self.jitter_start {
                    Some(start) => now.duration_since(start) > self.cfg.jitter_window,
                    None => true,
                };
                if fresh {
                    self.jitter_start = Some(now);
                    self.jitter_accum = 0.0;
                }
                self.jitter_accum += (dx * dx + dy * dy).sqrt();
                // Once locked, any real motion keeps it alive; jitter filtering
                // only matters for deciding whether to *start* blocking.
                self.locked || self.jitter_accum >= self.cfg.move_threshold_px
            }
        };
        if !counts {
            return None;
        }
        self.last_host_activity = Some(now);
        if self.locked {
            return None;
        }
        self.locked = true;
        Some(LockChange { locked: true, release: self.take_held_releases() })
    }

    /// Advance time. Returns `Some` if the lock released.
    pub fn tick(&mut self, now: Instant) -> Option<LockChange> {
        if !self.locked {
            return None;
        }
        let last = self.last_host_activity?;
        if now.duration_since(last) >= self.cfg.cooldown {
            self.locked = false;
            self.jitter_start = None;
            self.jitter_accum = 0.0;
            return Some(LockChange { locked: false, release: Vec::new() });
        }
        None
    }

    /// Decide whether a remote event may be injected. Call [`tick`](Self::tick) first.
    pub fn filter_remote(&mut self, ev: &InputEvent) -> Decision {
        let blocked = self.locked && (ev.is_mouse() || self.cfg.block_keyboard);
        if blocked {
            return Decision::Drop;
        }
        match *ev {
            InputEvent::MouseButton { button, pressed } => {
                track(&mut self.remote_buttons, button, pressed)
            }
            InputEvent::Key { key, pressed } => track(&mut self.remote_keys, key, pressed),
            _ => Decision::Inject,
        }
    }

    /// Release everything the remote side holds (e.g. when a client disconnects).
    pub fn release_all(&mut self) -> Vec<InputEvent> {
        let mut out: Vec<_> = self
            .remote_buttons
            .drain()
            .map(|button| InputEvent::MouseButton { button, pressed: false })
            .collect();
        out.extend(self.remote_keys.drain().map(|key| InputEvent::Key { key, pressed: false }));
        out
    }

    /// Release the remote side's held mouse buttons (`mouse`) and/or keys
    /// (`keys`), e.g. when the host takes that kind of input away from a viewer.
    pub fn release(&mut self, mouse: bool, keys: bool) -> Vec<InputEvent> {
        let mut out = Vec::new();
        if mouse {
            out.extend(self.remote_buttons.drain().map(|button| InputEvent::MouseButton { button, pressed: false }));
        }
        if keys {
            out.extend(self.remote_keys.drain().map(|key| InputEvent::Key { key, pressed: false }));
        }
        out
    }

    fn take_held_releases(&mut self) -> Vec<InputEvent> {
        let mut out: Vec<_> = self
            .remote_buttons
            .drain()
            .map(|button| InputEvent::MouseButton { button, pressed: false })
            .collect();
        if self.cfg.block_keyboard {
            out.extend(self.remote_keys.drain().map(|key| InputEvent::Key { key, pressed: false }));
        }
        out
    }
}

/// Track press state; drop releases for things we never pressed (e.g. the
/// press was swallowed by the lock, or already force-released).
fn track<T: Eq + std::hash::Hash>(held: &mut HashSet<T>, item: T, pressed: bool) -> Decision {
    if pressed {
        held.insert(item);
        Decision::Inject
    } else if held.remove(&item) {
        Decision::Inject
    } else {
        Decision::Drop
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn mv() -> InputEvent {
        InputEvent::MouseMoveAbs { x: 0.5, y: 0.5 }
    }

    fn arb() -> (InputArbiter, Instant) {
        (InputArbiter::new(ArbiterConfig::default()), Instant::now())
    }

    #[test]
    fn remote_passes_when_host_idle() {
        let (mut a, _) = arb();
        assert_eq!(a.filter_remote(&mv()), Decision::Inject);
    }

    #[test]
    fn host_motion_blocks_remote_mouse_until_cooldown() {
        let (mut a, t0) = arb();
        let ch = a.on_host_activity(HostActivity::Motion { dx: 10.0, dy: 0.0 }, t0).unwrap();
        assert!(ch.locked);
        assert_eq!(a.filter_remote(&mv()), Decision::Drop);

        // Host keeps moving: lock stays.
        a.on_host_activity(HostActivity::Motion { dx: 1.0, dy: 0.0 }, t0 + ms(400));
        assert!(a.tick(t0 + ms(800)).is_none());
        assert_eq!(a.filter_remote(&mv()), Decision::Drop);

        // 500ms after the last host motion, the lock releases.
        let ch = a.tick(t0 + ms(900)).unwrap();
        assert!(!ch.locked);
        assert_eq!(a.filter_remote(&mv()), Decision::Inject);
    }

    #[test]
    fn jitter_does_not_lock() {
        let (mut a, t0) = arb();
        assert!(a.on_host_activity(HostActivity::Motion { dx: 1.0, dy: 0.0 }, t0).is_none());
        assert!(a.on_host_activity(HostActivity::Motion { dx: 1.0, dy: 0.0 }, t0 + ms(200)).is_none());
        assert!(!a.is_locked());
        // ...but small moves in quick succession add up.
        assert!(a.on_host_activity(HostActivity::Motion { dx: 1.0, dy: 1.0 }, t0 + ms(210)).is_none());
        assert!(a.on_host_activity(HostActivity::Motion { dx: 1.0, dy: 1.0 }, t0 + ms(220)).is_some());
    }

    #[test]
    fn host_click_locks_immediately() {
        let (mut a, t0) = arb();
        assert!(a.on_host_activity(HostActivity::Button, t0).unwrap().locked);
    }

    #[test]
    fn keyboard_not_blocked_by_default() {
        let (mut a, t0) = arb();
        a.on_host_activity(HostActivity::Button, t0);
        let key = InputEvent::Key { key: HidKey(0x04), pressed: true };
        assert_eq!(a.filter_remote(&key), Decision::Inject);
        // Host typing alone doesn't lock either.
        let (mut b, t0) = arb();
        assert!(b.on_host_activity(HostActivity::Key, t0).is_none());
    }

    #[test]
    fn keyboard_blocked_when_configured() {
        let mut a = InputArbiter::new(ArbiterConfig { block_keyboard: true, ..Default::default() });
        let t0 = Instant::now();
        assert!(a.on_host_activity(HostActivity::Key, t0).is_some());
        let key = InputEvent::Key { key: HidKey(0x04), pressed: true };
        assert_eq!(a.filter_remote(&key), Decision::Drop);
    }

    #[test]
    fn held_remote_button_released_on_lock() {
        let (mut a, t0) = arb();
        let down = InputEvent::MouseButton { button: MouseButton::Left, pressed: true };
        let up = InputEvent::MouseButton { button: MouseButton::Left, pressed: false };
        assert_eq!(a.filter_remote(&down), Decision::Inject);

        let ch = a.on_host_activity(HostActivity::Button, t0).unwrap();
        assert_eq!(ch.release, vec![up]);

        // The remote's own release arrives later, after unlock: it's stale, drop it.
        a.tick(t0 + ms(600));
        assert_eq!(a.filter_remote(&up), Decision::Drop);
    }

    #[test]
    fn release_all_on_disconnect() {
        let (mut a, _) = arb();
        a.filter_remote(&InputEvent::MouseButton { button: MouseButton::Right, pressed: true });
        a.filter_remote(&InputEvent::Key { key: HidKey(0xE1), pressed: true });
        let rel = a.release_all();
        assert_eq!(rel.len(), 2);
        assert!(a.release_all().is_empty());
    }
}
