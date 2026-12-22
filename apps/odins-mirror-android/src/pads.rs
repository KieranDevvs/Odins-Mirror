//! Controllers connected to this phone (by Bluetooth or USB, or built in),
//! passed on to the computer being watched. Android gives their buttons and
//! sticks to the app's window, along with touches; `android` below takes them
//! out before the UI sees them, which would take the sticks for fingers.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use om_proto::{Pad, MAX_PADS};
use om_remote::pads::PadsOut;

use crate::phone::{self, Do};

struct Controller {
    slot: u8,
    /// Its triggers say how far they're pulled, rather than being buttons.
    analog: bool,
    /// Held buttons and D-pad keys, and the D-pad where that's an axis.
    keys: u16,
    hat: u16,
    /// Triggers that are only buttons: left and right.
    pulled: [bool; 2],
    axes: Axes,
}

/// Where its sticks are (-1..1, right and down positive) and triggers (0..1).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Axes {
    pub left: (f32, f32),
    pub right: (f32, f32),
    pub triggers: (f32, f32),
    pub hat: (f32, f32),
}

#[derive(Default)]
struct Hub {
    /// By Android's number for the device.
    connected: HashMap<i32, Controller>,
    /// To the computer being watched.
    out: Option<Arc<PadsOut>>,
}

fn hub() -> MutexGuard<'static, Hub> {
    static HUB: std::sync::LazyLock<Mutex<Hub>> = std::sync::LazyLock::new(Mutex::default);
    HUB.lock().unwrap()
}

/// Android's numbers for a controller's buttons, by where they are on an Xbox one.
fn button(key: i32) -> Option<u16> {
    Some(match key {
        19 => Pad::UP,
        20 => Pad::DOWN,
        21 => Pad::LEFT,
        22 => Pad::RIGHT,
        96 => Pad::A,
        97 => Pad::B,
        99 => Pad::X,
        100 => Pad::Y,
        102 => Pad::LB,
        103 => Pad::RB,
        106 => Pad::LEFT_STICK,
        107 => Pad::RIGHT_STICK,
        108 => Pad::START,
        // "Back" is what some have for Select.
        109 | 4 => Pad::BACK,
        110 => Pad::GUIDE,
        _ => return None,
    })
}

const L2: i32 = 104;
const R2: i32 = 105;

impl Controller {
    fn pad(&self) -> Pad {
        let stick = |(x, y): (f32, f32)| {
            let whole = |v: f32| (v.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            (whole(x), whole(-y))
        };
        let trigger = |v: f32, pulled: bool| if pulled && !self.analog { 255 } else { (v.clamp(0.0, 1.0) * 255.0).round() as u8 };
        Pad {
            buttons: self.keys | self.hat,
            left_trigger: trigger(self.axes.triggers.0, self.pulled[0]),
            right_trigger: trigger(self.axes.triggers.1, self.pulled[1]),
            left: stick(self.axes.left),
            right: stick(self.axes.right),
        }
    }
}

impl Hub {
    /// `list`: every controller there is: its number, a tab, and "1" if its
    /// triggers are analogue, a line each.
    fn sync(&mut self, list: &str) {
        let now: HashMap<i32, bool> =
            list.lines().filter_map(|l| l.split_once('\t')).filter_map(|(id, analog)| Some((id.parse().ok()?, analog == "1"))).collect();
        let out = self.out.clone();
        self.connected.retain(|id, c| {
            let stays = now.contains_key(id);
            if let (false, Some(out)) = (stays, &out) {
                out.unplug(c.slot);
            }
            stays
        });
        let mut new: Vec<_> = now.into_iter().filter(|(id, _)| !self.connected.contains_key(id)).collect();
        new.sort();
        for (id, analog) in new {
            let free = (0..MAX_PADS as u8).find(|s| self.connected.values().all(|c| c.slot != *s));
            let Some(slot) = free else { break };
            tracing::info!("controller {} connected", slot + 1);
            self.connected.insert(id, Controller { slot, analog, keys: 0, hat: 0, pulled: [false; 2], axes: Axes::default() });
            self.send(id);
        }
    }

    fn send(&self, id: i32) {
        if let (Some(out), Some(c)) = (&self.out, self.connected.get(&id)) {
            out.set(c.slot, c.pad());
        }
    }

    /// Whether it was a controller's, and somebody wants it.
    fn key(&mut self, id: i32, key: i32, down: bool) -> bool {
        if self.out.is_none() {
            return false;
        }
        let Some(c) = self.connected.get_mut(&id) else { return false };
        match (key, button(key)) {
            (L2, _) => c.pulled[0] = down,
            (R2, _) => c.pulled[1] = down,
            (_, Some(b)) if down => c.keys |= b,
            (_, Some(b)) => c.keys &= !b,
            // Volume, or a headset's buttons.
            _ => return false,
        }
        self.send(id);
        true
    }

    fn moved(&mut self, id: i32, axes: Axes) {
        let Some(c) = self.connected.get_mut(&id) else { return };
        c.axes = axes;
        let side = |v: f32, less: u16, more: u16| if v < -0.5 { less } else if v > 0.5 { more } else { 0 };
        c.hat = side(axes.hat.0, Pad::LEFT, Pad::RIGHT) | side(axes.hat.1, Pad::UP, Pad::DOWN);
        self.send(id);
    }

    fn let_go(&mut self) {
        let ids: Vec<i32> = self.connected.keys().copied().collect();
        for id in ids {
            let c = self.connected.get_mut(&id).unwrap();
            (c.keys, c.hat, c.pulled, c.axes) = (0, 0, [false; 2], Axes::default());
            self.send(id);
        }
    }
}

/// Look again at which there are.
pub fn look() {
    let list = phone::call(Do::Controllers);
    hub().sync(&list);
}

/// How many there are.
pub fn count() -> usize {
    hub().connected.len()
}

/// Pass them on to the computer `out` leads to, from now on.
pub fn give(out: &Arc<PadsOut>) {
    let mut h = hub();
    h.out = Some(out.clone());
    for id in h.connected.keys() {
        h.send(*id);
    }
}

/// Stop passing them on to it.
pub fn take_back(out: &Arc<PadsOut>) {
    let mut h = hub();
    if h.out.as_ref().is_some_and(|o| Arc::ptr_eq(o, out)) {
        h.out = None;
        let slots: Vec<u8> = h.connected.values().map(|c| c.slot).collect();
        drop(h);
        for slot in slots {
            shake(slot, 0, 0);
        }
    }
}

/// Shake one until told otherwise.
pub fn shake(slot: u8, strong: u8, weak: u8) {
    let id = hub().connected.iter().find(|(_, c)| c.slot == slot).map(|(id, _)| *id);
    if let Some(id) = id {
        phone::call(Do::Shake { id, strong, weak });
    }
}

/// Another window has the controller now: what's let go there isn't heard here.
pub fn let_go() {
    hub().let_go();
}

/// Takes controllers' events out of the queue that the window's come in.
///
/// winit reads that queue (through android-activity and the NDK's
/// `AInputQueue_getEvent`), knows nothing of controllers, and reports sticks
/// as touches in a corner of the screen; Java never sees any of it. So this
/// library has an `AInputQueue_getEvent` of its own, which winit's calls are
/// linked to instead: the real one, minus what's from a controller.
#[cfg(target_os = "android")]
mod android {
    use std::ffi::{c_char, c_int, c_void, CStr};
    use std::sync::OnceLock;

    use super::{hub, look, Axes};

    #[link(name = "android")]
    extern "C" {
        fn AInputQueue_finishEvent(queue: *mut c_void, event: *mut c_void, handled: c_int);
        fn AInputEvent_getType(event: *const c_void) -> i32;
        fn AInputEvent_getSource(event: *const c_void) -> i32;
        fn AInputEvent_getDeviceId(event: *const c_void) -> i32;
        fn AKeyEvent_getKeyCode(event: *const c_void) -> i32;
        fn AKeyEvent_getAction(event: *const c_void) -> i32;
        fn AMotionEvent_getAxisValue(event: *const c_void, axis: i32, pointer: usize) -> f32;
    }
    #[link(name = "dl")]
    extern "C" {
        fn dlopen(name: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(library: *mut c_void, name: *const c_char) -> *mut c_void;
    }

    type GetEvent = unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> i32;
    const RTLD_NOW: c_int = 2;
    const TYPE_KEY: i32 = 1;
    const TYPE_MOTION: i32 = 2;
    const SOURCE_GAMEPAD: i32 = 0x401;
    const SOURCE_JOYSTICK: i32 = 0x0100_0010;

    fn real() -> GetEvent {
        static REAL: OnceLock<GetEvent> = OnceLock::new();
        *REAL.get_or_init(|| {
            const LIBRARY: &CStr = c"libandroid.so";
            const NAME: &CStr = c"AInputQueue_getEvent";
            // SAFETY: a system library that's loaded already, and a function
            // it has had, in this form, since Android 2.3.
            unsafe {
                let f = dlsym(dlopen(LIBRARY.as_ptr(), RTLD_NOW), NAME.as_ptr());
                assert!(!f.is_null(), "no AInputQueue_getEvent");
                std::mem::transmute::<*mut c_void, GetEvent>(f)
            }
        })
    }

    /// # Safety
    /// As the NDK's: a valid queue, and room for the event.
    #[unsafe(no_mangle)]
    unsafe extern "C" fn AInputQueue_getEvent(queue: *mut c_void, event: *mut *mut c_void) -> i32 {
        loop {
            // SAFETY: passed on as they came.
            let r = unsafe { real()(queue, event) };
            // SAFETY: there's an event if it says so, ours until it's finished.
            if r < 0 || !unsafe { ours(*event) } {
                return r;
            }
            // SAFETY: the same event, which nobody else has seen.
            unsafe { AInputQueue_finishEvent(queue, *event, 1) };
        }
    }

    /// Whether it was a controller's (and has been dealt with).
    unsafe fn ours(e: *const c_void) -> bool {
        // SAFETY: a valid event, from the caller.
        unsafe {
            let (kind, source, id) = (AInputEvent_getType(e), AInputEvent_getSource(e), AInputEvent_getDeviceId(e));
            if kind == TYPE_MOTION && source & SOURCE_JOYSTICK == SOURCE_JOYSTICK {
                let at = |axis| AMotionEvent_getAxisValue(e, axis, 0);
                let axes = Axes {
                    left: (at(0), at(1)),
                    right: (at(11), at(14)),
                    // Some have them as a brake and an accelerator.
                    triggers: (at(17).max(at(23)), at(18).max(at(22))),
                    hat: (at(15), at(16)),
                };
                find(id);
                hub().moved(id, axes);
                return true; // Whether it's used or not: they aren't touches.
            }
            if kind == TYPE_KEY && source & SOURCE_GAMEPAD == SOURCE_GAMEPAD {
                find(id);
                return hub().key(id, AKeyEvent_getKeyCode(e), AKeyEvent_getAction(e) == 0);
            }
        }
        false
    }

    /// Android usually says when one is connected, but not always first.
    fn find(id: i32) {
        let known = hub().connected.contains_key(&id);
        if !known {
            look();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn becomes_an_xbox_controller() {
        let mut h = Hub { out: Some(Arc::default()), ..Default::default() };
        h.sync("7\t1\n9\t0\n");
        assert_eq!((h.connected[&7].slot, h.connected[&9].slot), (0, 1));
        assert!(h.key(7, 96, true) && h.key(7, 19, true) && h.key(7, 104, true));
        assert!(!h.key(7, 24, true), "volume is Android's");
        assert!(!h.key(5, 96, true), "not a controller");
        h.moved(7, Axes { left: (1.0, 1.0), right: (0.0, -1.0), triggers: (0.5, 0.0), hat: (-1.0, 0.0) });
        let p = h.connected[&7].pad();
        assert_eq!(p.buttons, Pad::A | Pad::UP | Pad::LEFT);
        assert_eq!((p.left_trigger, p.right_trigger), (128, 0), "how far it's pulled, not that it is");
        assert_eq!((p.left, p.right), ((32767, -32767), (0, 32767)));
        // One whose triggers are only buttons.
        h.key(9, 105, true);
        assert_eq!(h.connected[&9].pad().right_trigger, 255);
        h.let_go();
        assert_eq!((h.connected[&7].pad(), h.connected[&9].pad()), (Pad::default(), Pad::default()));
        // The first is gone; its place goes to the next one.
        h.sync("9\t0\n");
        h.sync("9\t0\n12\t1\n");
        assert_eq!((h.connected[&9].slot, h.connected[&12].slot), (1, 0));
    }

    #[test]
    fn nobody_watching_leaves_buttons_to_android() {
        let mut h = Hub::default();
        h.sync("7\t1\n");
        assert!(!h.key(7, 97, true));
    }
}
