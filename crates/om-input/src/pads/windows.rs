use om_proto::{ControllerState, Pad};
use vigem_client::{Client, Error, TargetId, XButtons, XGamepad, Xbox360Wired};

use super::{Rumble, VirtualPad};

struct VigemPad(Xbox360Wired<Client>);

fn why(e: Error) -> ControllerState {
    match e {
        Error::BusNotFound | Error::BusVersionMismatch => ControllerState::NoDriver,
        e => {
            tracing::warn!("virtual controller: {e:?}");
            ControllerState::Failed
        }
    }
}

pub fn available() -> ControllerState {
    Client::connect().map_or_else(why, |_| ControllerState::Ready)
}

pub fn plug(mut rumble: Rumble) -> Result<Box<dyn VirtualPad>, ControllerState> {
    let mut pad = Xbox360Wired::new(Client::connect().map_err(why)?, TargetId::XBOX360_WIRED);
    pad.plugin().map_err(why)?;
    pad.wait_ready().map_err(why)?;
    match pad.request_notification() {
        // The thread ends when the controller is unplugged.
        Ok(r) => drop(r.spawn_thread(move |_, n| rumble(n.large_motor, n.small_motor))),
        Err(e) => tracing::warn!("no vibration for a virtual controller: {e:?}"),
    }
    Ok(Box::new(VigemPad(pad)))
}

impl VirtualPad for VigemPad {
    fn set(&mut self, p: &Pad) -> anyhow::Result<()> {
        let g = XGamepad {
            buttons: XButtons { raw: p.buttons },
            left_trigger: p.left_trigger,
            right_trigger: p.right_trigger,
            thumb_lx: p.left.0,
            thumb_ly: p.left.1,
            thumb_rx: p.right.0,
            thumb_ry: p.right.1,
        };
        self.0.update(&g).map_err(|e| anyhow::anyhow!("{e:?}"))
    }
}

/// Really plugs one in, so only where the driver is and nobody is playing:
/// the Check workflow. Read back the way games do.
#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use windows::Win32::UI::Input::XboxController::*;

    use super::*;

    #[test]
    #[ignore = "needs ViGEmBus, and every game on this computer would see it"]
    fn games_see_it() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut pad = plug(Box::new(move |s, w| drop(tx.send((s, w))))).unwrap();
        let want = Pad { buttons: Pad::A | Pad::LEFT, left_trigger: 9, right_trigger: 255, left: (-32768, 32767), right: (1234, -4321) };
        let since = Instant::now();
        let index = 'seen: loop {
            pad.set(&want).unwrap();
            for i in 0..4 {
                let mut s = XINPUT_STATE::default();
                if unsafe { XInputGetState(i, &mut s) } == 0 {
                    let g = s.Gamepad;
                    if g.wButtons.0 == want.buttons {
                        assert_eq!((g.bLeftTrigger, g.bRightTrigger), (9, 255));
                        assert_eq!((g.sThumbLX, g.sThumbLY, g.sThumbRX, g.sThumbRY), (-32768, 32767, 1234, -4321));
                        break 'seen i;
                    }
                }
            }
            assert!(since.elapsed() < Duration::from_secs(20), "no game would see it");
            std::thread::sleep(Duration::from_millis(50));
        };
        // Vibration comes back (some zeros may come first).
        let v = XINPUT_VIBRATION { wLeftMotorSpeed: 0xFFFF, wRightMotorSpeed: 0x8000 };
        unsafe { XInputSetState(index, &v) };
        while rx.recv_timeout(Duration::from_secs(5)).expect("no vibration") != (0xFF, 0x80) {}
        drop(pad);
        std::thread::sleep(Duration::from_secs(2));
        assert_ne!(unsafe { XInputGetState(index, &mut XINPUT_STATE::default()) }, 0, "still plugged in");
    }
}
