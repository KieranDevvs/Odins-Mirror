//! Fingers on the picture, read as a trackpad: one finger moves the pointer,
//! a tap clicks, holding still right-clicks (as a two-finger tap does),
//! tap-then-drag holds the left button, two fingers scroll or pinch, and a
//! three-finger tap middle-clicks.
//!
//! On a picture of another phone, one finger touches what's under it instead.

use egui::{Pos2, TouchPhase, Vec2};
use om_proto::MouseButton;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Act {
    /// Move the pointer, in points the finger moved (sped up when it's quick).
    Move(Vec2),
    /// Put the pointer under the finger (when touching directly).
    At(Pos2),
    Button(MouseButton, bool),
    /// A finger was held long enough: a right-click follows.
    Held,
    /// Two fingers moved this far together.
    Scroll(Vec2),
    /// Pinched around `at` by `factor`, and moved by `by`.
    Zoom { factor: f32, at: Pos2, by: Vec2 },
}

/// A finger that moved less than this hasn't moved.
const SLOP: f32 = 8.0;
/// While scrolling, how much of the way there still counts towards a pinch.
const RECENT: f32 = 40.0;
/// Fingers down for less than this can be a tap, in seconds.
const TAP: f64 = 0.25;
/// A tap followed by a finger within this holds the button for a drag.
const AGAIN: f64 = 0.3;
/// Touching directly, a finger still for this long presses: until then it may
/// be the first of two.
const PRESS: f64 = 0.12;
/// Moving a pointer, a finger still for this long right-clicks.
const HOLD: f64 = 0.5;

struct Finger {
    id: u64,
    pos: Pos2,
    start: Pos2,
    at: f64,
}

#[derive(Default, PartialEq, Clone, Copy)]
enum Mode {
    /// Nothing has moved yet: still a possible tap.
    #[default]
    Still,
    Moving,
    /// Moving with the left button held.
    Dragging,
    Scrolling,
    Zooming,
}

#[derive(Default)]
pub struct Fingers {
    /// One finger touches what's under it, rather than moving a pointer.
    pub direct: bool,
    /// Holding a finger still does nothing: in games it rests between moves.
    pub rests: bool,
    down: Vec<Finger>,
    mode: Mode,
    /// The most fingers down at once since the first, and when that came down.
    most: usize,
    since: f64,
    /// When the last one-finger tap ended.
    tapped: Option<f64>,
}

impl Fingers {
    /// Any fingers on the picture?
    pub fn any(&self) -> bool {
        !self.down.is_empty()
    }

    /// Follows finger `id` (it came down on the picture, not on a button).
    pub fn has(&self, id: u64) -> bool {
        self.down.iter().any(|f| f.id == id)
    }

    /// A finger that may turn out to be pressing, or held for a right-click:
    /// `resting` has the answer this many seconds after `now`.
    pub fn undecided(&self, now: f64) -> Option<f64> {
        if self.mode != Mode::Still || self.most != 1 || self.down.is_empty() {
            return None;
        }
        // Just after a tap, it's about to drag.
        let holds = !self.rests && self.tapped.is_none_or(|t| self.since - t >= AGAIN);
        let after = if self.direct { PRESS } else { holds.then_some(HOLD)? };
        Some((self.since + after - now).max(0.0))
    }

    /// Press, or right-click, once a finger has rested for long enough.
    pub fn resting(&mut self, now: f64) -> Vec<Act> {
        match self.undecided(now) {
            Some(left) if left <= 0.0 && self.direct => self.press(),
            Some(left) if left <= 0.0 => {
                // From here it moves the pointer, and lifting it clicks nothing.
                self.mode = Mode::Moving;
                vec![Act::Held, Act::Button(MouseButton::Right, true), Act::Button(MouseButton::Right, false)]
            }
            _ => Vec::new(),
        }
    }

    fn press(&mut self) -> Vec<Act> {
        self.mode = Mode::Dragging;
        vec![Act::At(self.down[0].start), Act::Button(MouseButton::Left, true)]
    }

    /// One change to one finger, at `now` seconds.
    pub fn touch(&mut self, id: u64, phase: TouchPhase, pos: Pos2, now: f64) -> Vec<Act> {
        match phase {
            TouchPhase::Start => {
                self.down.retain(|f| f.id != id);
                if self.down.is_empty() {
                    self.mode = Mode::Still;
                    self.most = 0;
                    self.since = now;
                }
                self.down.push(Finger { id, pos, start: pos, at: now });
                self.most = self.most.max(self.down.len());
                // A second finger ends a drag, and starts something new.
                let out = self.let_go();
                if self.mode == Mode::Moving && self.down.len() == 2 {
                    self.mode = Mode::Still;
                    for f in &mut self.down {
                        f.start = f.pos;
                    }
                }
                out
            }
            TouchPhase::Move => self.moved(id, pos, now),
            TouchPhase::End => {
                self.down.retain(|f| f.id != id);
                if !self.down.is_empty() {
                    return Vec::new();
                }
                let mut out = self.let_go();
                let direct = self.direct && self.most == 1;
                if self.mode == Mode::Still && (direct || now - self.since < TAP) {
                    let b = match self.most {
                        1 => MouseButton::Left,
                        2 => MouseButton::Right,
                        _ => MouseButton::Middle,
                    };
                    if direct {
                        out.push(Act::At(pos));
                    }
                    out.extend([Act::Button(b, true), Act::Button(b, false)]);
                    self.tapped = (self.most == 1).then_some(now);
                } else {
                    self.tapped = None;
                }
                out
            }
            TouchPhase::Cancel => self.cancel(),
        }
    }

    /// Forget every finger, letting go of a held button.
    pub fn cancel(&mut self) -> Vec<Act> {
        self.down.clear();
        self.tapped = None;
        self.let_go()
    }

    fn let_go(&mut self) -> Vec<Act> {
        if self.mode != Mode::Dragging {
            return Vec::new();
        }
        self.mode = Mode::Moving;
        vec![Act::Button(MouseButton::Left, false)]
    }

    /// The middle of the first two fingers and how far apart they are.
    fn two(&self) -> (Pos2, f32) {
        let (a, b) = (self.down[0].pos, self.down[1].pos);
        (a + (b - a) / 2.0, (b - a).length())
    }

    fn moved(&mut self, id: u64, pos: Pos2, now: f64) -> Vec<Act> {
        let before = (self.down.len() >= 2).then(|| self.two());
        let Some(f) = self.down.iter_mut().find(|f| f.id == id) else { return Vec::new() };
        let by = pos - f.pos;
        let secs = (now - f.at).max(0.001) as f32;
        let from_start = pos - f.start;
        (f.pos, f.at) = (pos, now);
        let mut out = Vec::new();

        let Some((mid0, apart0)) = before else {
            // What's left of a two-finger gesture doesn't move the pointer.
            if self.most > 1 && matches!(self.mode, Mode::Still | Mode::Scrolling | Mode::Zooming) {
                return out;
            }
            if self.direct {
                if self.mode == Mode::Still && from_start.length() >= SLOP {
                    out = self.press();
                }
                if self.mode == Mode::Dragging {
                    out.push(Act::At(pos));
                }
                return out;
            }
            if self.mode == Mode::Still {
                if from_start.length() < SLOP {
                    return out;
                }
                self.mode = Mode::Moving;
                if self.tapped.take().is_some_and(|t| self.since - t < AGAIN) {
                    self.mode = Mode::Dragging;
                    out.push(Act::Button(MouseButton::Left, true));
                }
            }
            if by != Vec2::ZERO {
                out.push(Act::Move(by * gain(by.length() / secs)));
            }
            return out;
        };

        let (mid, apart) = self.two();
        // Both fingers' news comes together, one after the other: judge what
        // they're doing once the second's is in.
        if matches!(self.mode, Mode::Still | Mode::Scrolling) && id == self.down[1].id {
            let start = |i: usize| self.down[i].start;
            let mid_start = start(0) + (start(1) - start(0)) / 2.0;
            let spread = (apart - (start(1) - start(0)).length()).abs();
            let slid = (mid - mid_start).length();
            // With one finger resting and the other pinching, the middle still
            // slides half as far as they part. Together, they hardly part.
            let still = self.mode == Mode::Still;
            if spread > if still { SLOP } else { SLOP * 2.5 } && spread > slid * 1.2 {
                self.mode = Mode::Zooming;
                return out;
            } else if still && slid > SLOP {
                self.mode = Mode::Scrolling;
                return out;
            } else if !still && slid > RECENT {
                // A scroll can turn into a pinch, judged by what's recent.
                for f in &mut self.down {
                    f.start = f.pos;
                }
            }
        }
        match self.mode {
            Mode::Scrolling => out.push(Act::Scroll(mid - mid0)),
            Mode::Zooming if apart0 > 1.0 => out.push(Act::Zoom { factor: apart / apart0, at: mid, by: mid - mid0 }),
            _ => {}
        }
        out
    }
}

/// Slow fingers are precise, quick ones cross the screen in one go.
fn gain(points_per_second: f32) -> f32 {
    (0.8 + points_per_second / 600.0).min(2.8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::pos2;
    use TouchPhase::{End, Move, Start};

    const L: MouseButton = MouseButton::Left;

    #[test]
    fn on_a_phone_a_finger_touches() {
        let (a, b, far) = (pos2(10.0, 10.0), pos2(10.0, 60.0), pos2(200.0, 10.0));
        let mut f = Fingers { direct: true, ..Default::default() };
        assert_eq!(f.touch(1, Start, a, 0.0), []);
        assert_eq!(f.touch(1, End, a, 0.05), [Act::At(a), Act::Button(L, true), Act::Button(L, false)]);
        // A swipe starts where the finger came down.
        f.touch(1, Start, a, 1.0);
        assert_eq!(f.touch(1, Move, b, 1.02), [Act::At(a), Act::Button(L, true), Act::At(b)]);
        assert_eq!(f.touch(1, End, b, 1.1), [Act::Button(L, false)]);
        // Holding still presses, and lets go with the finger.
        f.touch(1, Start, a, 2.0);
        assert!(f.undecided(2.0).is_some() && f.resting(2.05).is_empty());
        assert_eq!(f.resting(2.2), [Act::At(a), Act::Button(L, true)]);
        assert_eq!((f.undecided(2.3), f.touch(1, End, a, 3.0)), (None, vec![Act::Button(L, false)]));
        // Two fingers never touch it.
        f.touch(1, Start, a, 4.0);
        f.touch(2, Start, far, 4.05);
        assert!(f.resting(5.0).is_empty());
        f.touch(1, End, a, 5.0);
        assert!(f.touch(2, Move, b, 5.1).is_empty() && f.touch(2, End, b, 5.2).is_empty());
    }

    #[test]
    fn tap_clicks_and_double_tap_double_clicks() {
        let mut f = Fingers::default();
        for t in [0.0, 0.2] {
            assert!(f.touch(1, Start, pos2(10.0, 10.0), t).is_empty());
            assert!(f.touch(1, Move, pos2(12.0, 10.0), t + 0.02).is_empty(), "a wobble isn't a move");
            assert_eq!(f.touch(1, End, pos2(12.0, 10.0), t + 0.05), [Act::Button(L, true), Act::Button(L, false)]);
        }
    }

    #[test]
    fn holding_right_clicks() {
        let (a, r) = (pos2(10.0, 10.0), MouseButton::Right);
        let mut f = Fingers::default();
        f.touch(1, Start, a, 1.0);
        f.touch(1, Move, pos2(13.0, 10.0), 1.2);
        assert!(f.undecided(1.2).is_some() && f.resting(1.4).is_empty());
        assert_eq!(f.resting(1.51), [Act::Held, Act::Button(r, true), Act::Button(r, false)]);
        // Once only, then the finger can move to the menu, and lifting doesn't click.
        assert_eq!((f.undecided(1.6), f.resting(3.0)), (None, vec![]));
        assert!(matches!(f.touch(1, Move, pos2(40.0, 10.0), 3.1)[..], [Act::Move(_)]));
        assert!(f.touch(1, End, pos2(40.0, 10.0), 3.2).is_empty());

        // Not once it has moved, nor with a second finger.
        f.touch(1, Start, a, 5.0);
        f.touch(1, Move, pos2(40.0, 10.0), 5.1);
        assert!(f.resting(6.0).is_empty());
        f.touch(1, End, a, 6.0);
        f.touch(1, Start, a, 7.0);
        f.touch(2, Start, pos2(90.0, 10.0), 7.1);
        assert!(f.resting(8.0).is_empty());
        f.touch(2, End, a, 8.0);
        assert!(f.resting(9.0).is_empty() && f.touch(1, End, a, 9.0).is_empty());

        // After a tap it still drags, however long that takes to start.
        f.touch(1, Start, a, 10.0);
        f.touch(1, End, a, 10.1);
        f.touch(1, Start, a, 10.2);
        assert!(f.resting(11.5).is_empty());
        assert!(matches!(f.touch(1, Move, pos2(40.0, 10.0), 11.6)[..], [Act::Button(L, true), Act::Move(_)]));
        f.touch(1, End, a, 12.0);

        // In a game, a resting finger does nothing.
        f.rests = true;
        f.touch(1, Start, a, 15.0);
        assert!(f.resting(16.0).is_empty() && f.touch(1, End, a, 16.0).is_empty());
    }

    #[test]
    fn drag_moves_and_tap_drag_holds() {
        let mut f = Fingers::default();
        f.touch(1, Start, pos2(0.0, 0.0), 0.0);
        assert!(matches!(f.touch(1, Move, pos2(20.0, 0.0), 0.1)[..], [Act::Move(v)] if v.x > 0.0));
        assert!(f.touch(1, End, pos2(20.0, 0.0), 0.2).is_empty(), "no click after a move");

        f.touch(1, Start, pos2(0.0, 0.0), 1.0);
        f.touch(1, End, pos2(0.0, 0.0), 1.1);
        f.touch(1, Start, pos2(0.0, 0.0), 1.2);
        let a = f.touch(1, Move, pos2(20.0, 0.0), 1.3);
        assert!(matches!(a[..], [Act::Button(L, true), Act::Move(_)]), "{a:?}");
        assert_eq!(f.touch(1, End, pos2(20.0, 0.0), 2.0), [Act::Button(L, false)]);
    }

    #[test]
    fn leaving_mid_drag_lets_go() {
        let mut f = Fingers::default();
        f.touch(1, Start, pos2(0.0, 0.0), 1.0);
        f.touch(1, End, pos2(0.0, 0.0), 1.1);
        f.touch(1, Start, pos2(0.0, 0.0), 1.2);
        f.touch(1, Move, pos2(20.0, 0.0), 1.3);
        assert_eq!(f.cancel(), [Act::Button(L, false)]);
        assert!(!f.any());
    }

    #[test]
    fn two_fingers() {
        let two = |f: &mut Fingers, t| {
            f.touch(1, Start, pos2(100.0, 100.0), t);
            f.touch(2, Start, pos2(200.0, 100.0), t + 0.01);
        };
        let mut f = Fingers::default();
        two(&mut f, 0.0);
        f.touch(1, End, pos2(100.0, 100.0), 0.1);
        let r = MouseButton::Right;
        assert_eq!(f.touch(2, End, pos2(200.0, 100.0), 0.12), [Act::Button(r, true), Act::Button(r, false)]);

        // Together: scroll.
        two(&mut f, 1.0);
        let (mut scrolled, mut other) = (0.0, 0);
        for i in 1..10 {
            for (id, x) in [(1, 100.0), (2, 200.0)] {
                for a in f.touch(id, Move, pos2(x, 100.0 + i as f32 * 5.0), 1.0 + i as f64 * 0.02) {
                    match a {
                        Act::Scroll(v) => scrolled += v.y,
                        _ => other += 1,
                    }
                }
            }
        }
        assert!(scrolled > 25.0 && other == 0, "{scrolled} {other}");
        f.touch(1, End, pos2(0.0, 0.0), 1.5);
        assert!(f.touch(2, Move, pos2(300.0, 300.0), 1.6).is_empty(), "the last finger doesn't throw the pointer");
        f.touch(2, End, pos2(0.0, 0.0), 1.7);

        // One finger resting while the other pinches, across or up: zoom, at once.
        for (i, end) in [pos2(260.0, 100.0), pos2(150.0, 100.0), pos2(240.0, 60.0)].into_iter().enumerate() {
            let t = 10.0 + i as f64;
            two(&mut f, t);
            let mut zoomed = false;
            for s in 1..=12 {
                let p = pos2(200.0, 100.0) + (end - pos2(200.0, 100.0)) * (s as f32 / 12.0);
                for (id, p) in [(1, pos2(100.0, 100.0)), (2, p)] {
                    for a in f.touch(id, Move, p, t + s as f64 * 0.02) {
                        assert!(matches!(a, Act::Zoom { .. }), "{a:?}");
                        zoomed = true;
                    }
                }
            }
            assert!(zoomed, "{end:?}");
            f.touch(1, End, pos2(0.0, 0.0), t + 0.5);
            f.touch(2, End, pos2(0.0, 0.0), t + 0.5);
        }

        // A scroll that turns into a pinch.
        two(&mut f, 20.0);
        let mut acts = Vec::new();
        for i in 1..60 {
            let (down, out) = (i.min(30) as f32 * 4.0, (i - 30).max(0) as f32 * 3.0);
            for (id, x) in [(1, 100.0 - out), (2, 200.0 + out)] {
                acts.extend(f.touch(id, Move, pos2(x, 100.0 + down), 20.0 + i as f64 * 0.02));
            }
        }
        assert!(matches!(acts[0], Act::Scroll(_)) && matches!(acts.last(), Some(Act::Zoom { .. })));
        f.touch(1, End, pos2(0.0, 0.0), 22.0);
        f.touch(2, End, pos2(0.0, 0.0), 22.0);

        // Fingers one above the other scrolling: the first's news is no pinch.
        f.touch(1, Start, pos2(100.0, 100.0), 30.0);
        f.touch(2, Start, pos2(100.0, 200.0), 30.01);
        for i in 1..10 {
            for (id, y) in [(1, 100.0), (2, 200.0)] {
                let a = f.touch(id, Move, pos2(100.0, y + i as f32 * 14.0), 30.0 + i as f64 * 0.02);
                assert!(a.iter().all(|a| matches!(a, Act::Scroll(_))), "{a:?}");
            }
        }
        f.touch(1, End, pos2(0.0, 0.0), 31.0);
        f.touch(2, End, pos2(0.0, 0.0), 31.0);

        // Apart: zoom.
        two(&mut f, 3.0);
        let mut zoom = 1.0;
        for i in 1..20 {
            for (id, x) in [(1, 100.0 - i as f32 * 3.0), (2, 200.0 + i as f32 * 3.0)] {
                for a in f.touch(id, Move, pos2(x, 100.0), 3.0 + i as f64 * 0.02) {
                    match a {
                        Act::Zoom { factor, .. } => zoom *= factor,
                        a => panic!("{a:?}"),
                    }
                }
            }
        }
        assert!(zoom > 1.4, "{zoom}");
    }
}
