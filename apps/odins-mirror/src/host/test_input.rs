//! With the test screen (`ODINS_MIRROR_TEST_SCREEN`), viewers' input goes
//! nowhere near the real mouse and keyboard: it's logged, clicks leave marks
//! on the test screen, and the pointer viewers see is a made-up one.

use std::sync::OnceLock;

use om_input::pads::{Rumble, VirtualPad};
use om_input::{Injector, ScreenMap};
use om_proto::{ControllerState, InputEvent, MouseButton, Pad};
use om_video::test_screen;
use tokio::sync::watch;

use super::cursor::CursorNow;

pub const SHAPE: u64 = 1;

fn pointer() -> &'static watch::Sender<CursorNow> {
    static P: OnceLock<watch::Sender<CursorNow>> = OnceLock::new();
    P.get_or_init(|| watch::channel(CursorNow { visible: true, shape: SHAPE, x: 960, y: 540 }).0)
}

pub fn watch_pointer() -> watch::Receiver<CursorNow> {
    pointer().subscribe()
}

pub struct TestInjector;

impl Injector for TestInjector {
    fn inject(&mut self, ev: &InputEvent, map: &ScreenMap) -> anyhow::Result<()> {
        tracing::info!("test input: {ev:?}");
        match *ev {
            InputEvent::MouseMoveAbs { x, y } => {
                let (x, y) = map.to_global(x, y);
                pointer().send_modify(|p| (p.x, p.y) = (x as i32, y as i32));
            }
            InputEvent::MouseMoveRel { dx, dy } => pointer().send_modify(|p| (p.x, p.y) = (p.x + dx, p.y + dy)),
            InputEvent::MouseButton { button, pressed: true } => {
                let p = *pointer().borrow();
                let color = match button {
                    MouseButton::Left => [120, 200, 140],
                    MouseButton::Right => [225, 180, 95],
                    _ => [110, 160, 225],
                };
                test_screen::mark(p.x, p.y, color);
            }
            _ => {}
        }
        Ok(())
    }
}

/// A controller that's only logged. It shakes back as hard as its triggers are
/// pulled. `ODINS_MIRROR_TEST_NO_DRIVER`: there's no driver for it.
struct TestPad(Rumble);

pub fn plug(rumble: Rumble) -> Result<Box<dyn VirtualPad>, ControllerState> {
    match controllers() {
        ControllerState::Ready => Ok(Box::new(TestPad(rumble))),
        why => Err(why),
    }
}

pub fn controllers() -> ControllerState {
    if std::env::var_os("ODINS_MIRROR_TEST_NO_DRIVER").is_some() {
        ControllerState::NoDriver
    } else {
        ControllerState::Ready
    }
}

impl VirtualPad for TestPad {
    fn set(&mut self, p: &Pad) -> anyhow::Result<()> {
        tracing::info!("test controller: {p:?}");
        (self.0)(p.left_trigger, p.right_trigger);
        Ok(())
    }
}

impl Drop for TestPad {
    fn drop(&mut self) {
        tracing::info!("test controller unplugged");
    }
}
