use anyhow::{Context, Result};
use evdev::uinput::VirtualDevice;
use evdev::{AbsInfo, AbsoluteAxisCode as Axis, AttributeSet, BusType, EventType, InputEvent, InputId, KeyCode, UinputAbsSetup};
use om_proto::{ControllerState, Pad};

use super::{Rumble, VirtualPad};

/// As the kernel's own driver for this controller has them.
const BUTTONS: [(u16, KeyCode); 11] = [
    (Pad::A, KeyCode::BTN_SOUTH),
    (Pad::B, KeyCode::BTN_EAST),
    (Pad::X, KeyCode::BTN_NORTH),
    (Pad::Y, KeyCode::BTN_WEST),
    (Pad::LB, KeyCode::BTN_TL),
    (Pad::RB, KeyCode::BTN_TR),
    (Pad::BACK, KeyCode::BTN_SELECT),
    (Pad::START, KeyCode::BTN_START),
    (Pad::GUIDE, KeyCode::BTN_MODE),
    (Pad::LEFT_STICK, KeyCode::BTN_THUMBL),
    (Pad::RIGHT_STICK, KeyCode::BTN_THUMBR),
];

struct UinputPad(VirtualDevice);

pub fn available() -> ControllerState {
    match std::fs::OpenOptions::new().write(true).open("/dev/uinput") {
        Ok(_) => ControllerState::Ready,
        Err(_) => ControllerState::Failed,
    }
}

fn build() -> Result<VirtualDevice> {
    let mut keys = AttributeSet::<KeyCode>::new();
    BUTTONS.iter().for_each(|(_, k)| keys.insert(*k));
    let stick = AbsInfo::new(0, -32768, 32767, 16, 128, 0);
    let trigger = AbsInfo::new(0, 0, 255, 0, 0, 0);
    let hat = AbsInfo::new(0, -1, 1, 0, 0, 0);
    let mut b = VirtualDevice::builder()
        .context("open /dev/uinput (need write access; see packaging/linux)")?
        .name("Microsoft X-Box 360 pad")
        // What games recognise it by.
        .input_id(InputId::new(BusType::BUS_USB, 0x045E, 0x028E, 0x0114))
        .with_keys(&keys)?;
    for (a, info) in [
        (Axis::ABS_X, stick),
        (Axis::ABS_Y, stick),
        (Axis::ABS_RX, stick),
        (Axis::ABS_RY, stick),
        (Axis::ABS_Z, trigger),
        (Axis::ABS_RZ, trigger),
        (Axis::ABS_HAT0X, hat),
        (Axis::ABS_HAT0Y, hat),
    ] {
        b = b.with_absolute_axis(&UinputAbsSetup::new(a, info))?;
    }
    Ok(b.build()?)
}

pub fn plug(_: Rumble) -> Result<Box<dyn VirtualPad>, ControllerState> {
    build().map(|d| Box::new(UinputPad(d)) as Box<dyn VirtualPad>).map_err(|e| {
        tracing::warn!("virtual controller: {e:#}");
        ControllerState::Failed
    })
}

impl VirtualPad for UinputPad {
    fn set(&mut self, p: &Pad) -> Result<()> {
        let on = |b: u16| (p.buttons & b != 0) as i32;
        let mut evs: Vec<InputEvent> = BUTTONS.iter().map(|(b, k)| InputEvent::new(EventType::KEY.0, k.0, on(*b))).collect();
        // Down is positive here. (`!v` is `-v - 1`, which never overflows.)
        for (a, v) in [
            (Axis::ABS_X, p.left.0 as i32),
            (Axis::ABS_Y, !p.left.1 as i32),
            (Axis::ABS_RX, p.right.0 as i32),
            (Axis::ABS_RY, !p.right.1 as i32),
            (Axis::ABS_Z, p.left_trigger as i32),
            (Axis::ABS_RZ, p.right_trigger as i32),
            (Axis::ABS_HAT0X, on(Pad::RIGHT) - on(Pad::LEFT)),
            (Axis::ABS_HAT0Y, on(Pad::DOWN) - on(Pad::UP)),
        ] {
            evs.push(InputEvent::new(EventType::ABSOLUTE.0, a.0, v));
        }
        // (`emit` ends it with a sync; the kernel drops what hasn't changed.)
        self.0.emit(&evs)?;
        Ok(())
    }
}

/// Really plugs one in: for the Check workflow.
#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    #[ignore = "needs /dev/uinput, and every game on this computer would see it"]
    fn games_see_it() {
        let mut pad = plug(Box::new(|_, _| {})).unwrap();
        std::thread::sleep(Duration::from_secs(1));
        let (_, seen) = evdev::enumerate().find(|(_, d)| d.name() == Some("Microsoft X-Box 360 pad")).expect("not there");
        pad.set(&Pad { buttons: Pad::A | Pad::LEFT, left_trigger: 9, right_trigger: 255, left: (-32768, 32767), right: (1234, 0) }).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(seen.get_key_state().unwrap().contains(KeyCode::BTN_SOUTH));
        let abs = seen.get_abs_state().unwrap();
        let at = |a: Axis| abs[a.0 as usize].value;
        assert_eq!((at(Axis::ABS_X), at(Axis::ABS_Y), at(Axis::ABS_RX)), (-32768, -32768, 1234));
        assert_eq!((at(Axis::ABS_Z), at(Axis::ABS_RZ), at(Axis::ABS_HAT0X)), (9, 255, -1));
    }
}
