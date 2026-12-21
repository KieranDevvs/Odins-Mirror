//! macOS: needs the Accessibility permission (System Settings > Privacy &
//! Security > Accessibility) for both the event tap and event posting.

use anyhow::{anyhow, Result};
use core_foundation::runloop::{kCFRunLoopCommonModes, CFRunLoop};
use core_graphics::event::{
    CGEvent, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventType,
    CGKeyCode, CGMouseButton, EventField, ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint;
use om_proto::{InputEvent, MouseButton};

use super::{ActivityFn, Injector, Lines, ScreenMap};
use crate::{keymap, HostActivity, INJECTED_MARKER};

// ---------------------------------------------------------------- monitor

pub fn spawn_host_monitor(cb: ActivityFn) -> Result<Vec<std::thread::JoinHandle<()>>> {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();
    let t = std::thread::Builder::new().name("om-input-tap".into()).spawn(move || {
        let events = vec![
            CGEventType::MouseMoved,
            CGEventType::LeftMouseDragged,
            CGEventType::RightMouseDragged,
            CGEventType::OtherMouseDragged,
            CGEventType::LeftMouseDown,
            CGEventType::RightMouseDown,
            CGEventType::OtherMouseDown,
            CGEventType::ScrollWheel,
            CGEventType::KeyDown,
        ];
        let tap = CGEventTap::new(
            CGEventTapLocation::Session,
            CGEventTapPlacement::HeadInsertEventTap,
            CGEventTapOptions::ListenOnly,
            events,
            move |_proxy, ty, event| {
                let tag = event.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA);
                if tag == INJECTED_MARKER as i64 {
                    return None;
                }
                let act = match ty {
                    CGEventType::MouseMoved
                    | CGEventType::LeftMouseDragged
                    | CGEventType::RightMouseDragged
                    | CGEventType::OtherMouseDragged => Some(HostActivity::Motion {
                        dx: event.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_X) as f64,
                        dy: event.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y) as f64,
                    }),
                    CGEventType::LeftMouseDown
                    | CGEventType::RightMouseDown
                    | CGEventType::OtherMouseDown => Some(HostActivity::Button),
                    CGEventType::ScrollWheel => Some(HostActivity::Scroll),
                    CGEventType::KeyDown => Some(HostActivity::Key),
                    _ => None,
                };
                if let Some(a) = act {
                    cb(a);
                }
                None
            },
        );
        let tap = match tap {
            Ok(t) => t,
            Err(()) => {
                let _ = ready_tx.send(Err(anyhow!(
                    "CGEventTap creation failed: grant Accessibility permission to this app"
                )));
                return;
            }
        };
        let source = match tap.mach_port.create_runloop_source(0) {
            Ok(s) => s,
            Err(()) => {
                let _ = ready_tx.send(Err(anyhow!("failed to create run loop source for event tap")));
                return;
            }
        };
        unsafe { CFRunLoop::get_current().add_source(&source, kCFRunLoopCommonModes) };
        tap.enable();
        let _ = ready_tx.send(Ok(()));
        CFRunLoop::run_current();
    })?;
    ready_rx.recv()??;
    Ok(vec![t])
}

// ---------------------------------------------------------------- injector

struct MacInjector {
    source: CGEventSource,
    held: [bool; 3],
    pos: CGPoint,
    lines: Lines,
}

pub fn create_injector() -> Result<Box<dyn Injector>> {
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|_| anyhow!("CGEventSourceCreate failed"))?;
    let pos = CGEvent::new(source.clone()).map(|e| e.location()).unwrap_or(CGPoint::new(0.0, 0.0));
    Ok(Box::new(MacInjector { source, held: [false; 3], pos, lines: Lines::default() }))
}

fn button_index(b: MouseButton) -> (usize, CGMouseButton) {
    match b {
        MouseButton::Left => (0, CGMouseButton::Left),
        MouseButton::Right => (1, CGMouseButton::Right),
        _ => (2, CGMouseButton::Center),
    }
}

impl MacInjector {
    fn post(&self, ev: CGEvent) {
        ev.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, INJECTED_MARKER as i64);
        ev.post(CGEventTapLocation::HID);
    }

    fn mouse(&self, ty: CGEventType, at: CGPoint, button: CGMouseButton) -> Result<CGEvent> {
        CGEvent::new_mouse_event(self.source.clone(), ty, at, button)
            .map_err(|_| anyhow!("CGEventCreateMouseEvent failed"))
    }

    /// Moves while a button is held must be "dragged" events or apps ignore them.
    fn move_type(&self) -> (CGEventType, CGMouseButton) {
        if self.held[0] {
            (CGEventType::LeftMouseDragged, CGMouseButton::Left)
        } else if self.held[1] {
            (CGEventType::RightMouseDragged, CGMouseButton::Right)
        } else if self.held[2] {
            (CGEventType::OtherMouseDragged, CGMouseButton::Center)
        } else {
            (CGEventType::MouseMoved, CGMouseButton::Left)
        }
    }
}

impl Injector for MacInjector {
    fn inject(&mut self, ev: &InputEvent, map: &ScreenMap) -> Result<()> {
        match *ev {
            InputEvent::MouseMoveAbs { x, y } => {
                let (gx, gy) = map.to_global(x, y);
                self.pos = CGPoint::new(gx, gy);
                let (ty, b) = self.move_type();
                let e = self.mouse(ty, self.pos, b)?;
                self.post(e);
            }
            InputEvent::MouseMoveRel { dx, dy } => {
                let cur = CGEvent::new(self.source.clone()).map(|e| e.location()).unwrap_or(self.pos);
                self.pos = CGPoint::new(cur.x + dx as f64, cur.y + dy as f64);
                let (ty, b) = self.move_type();
                let e = self.mouse(ty, self.pos, b)?;
                // Games read the raw deltas, not the position.
                e.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_X, dx as i64);
                e.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y, dy as i64);
                self.post(e);
            }
            InputEvent::MouseButton { button, pressed } => {
                let (i, cgb) = button_index(button);
                self.held[i] = pressed;
                let ty = match (i, pressed) {
                    (0, true) => CGEventType::LeftMouseDown,
                    (0, false) => CGEventType::LeftMouseUp,
                    (1, true) => CGEventType::RightMouseDown,
                    (1, false) => CGEventType::RightMouseUp,
                    (_, true) => CGEventType::OtherMouseDown,
                    (_, false) => CGEventType::OtherMouseUp,
                };
                let e = self.mouse(ty, self.pos, cgb)?;
                if i == 2 {
                    let n = match button {
                        MouseButton::Back => 3,
                        MouseButton::Forward => 4,
                        _ => 2,
                    };
                    e.set_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER, n);
                }
                self.post(e);
            }
            InputEvent::Scroll { dx, dy } => {
                let (dx, dy) = self.lines.add(dx, dy);
                if (dx, dy) == (0, 0) {
                    return Ok(());
                }
                let e = CGEvent::new_scroll_event(
                    self.source.clone(),
                    ScrollEventUnit::LINE,
                    2,
                    dy,
                    dx,
                    0,
                )
                .map_err(|_| anyhow!("CGEventCreateScrollWheelEvent failed"))?;
                self.post(e);
            }
            InputEvent::Text(c) => {
                for pressed in [true, false] {
                    let e = CGEvent::new_keyboard_event(self.source.clone(), 0, pressed)
                        .map_err(|_| anyhow!("CGEventCreateKeyboardEvent failed"))?;
                    e.set_string(c.encode_utf8(&mut [0; 4]));
                    self.post(e);
                }
            }
            InputEvent::Key { key, pressed } => {
                let Some(code) = keymap::hid_to_macos(key.0) else {
                    tracing::debug!("no macOS keycode for HID {:#x}", key.0);
                    return Ok(());
                };
                let e = CGEvent::new_keyboard_event(self.source.clone(), code as CGKeyCode, pressed)
                    .map_err(|_| anyhow!("CGEventCreateKeyboardEvent failed"))?;
                self.post(e);
            }
        }
        Ok(())
    }
}
