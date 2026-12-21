//! Linux: works the same on X11 and every Wayland compositor (GNOME, KDE,
//! Sway, Hyprland...) because it sits below the display server.
//! Needs read access to /dev/input/event* and write access to /dev/uinput:
//! add the user to the `input` group and install `packaging/linux/70-odins-mirror-uinput.rules`
//! (`packaging/linux/install.sh` does both).

use anyhow::{Context, Result};
use evdev::uinput::VirtualDevice;
use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSet, Device, EventType, InputEvent as EvEvent, KeyCode,
    RelativeAxisCode, SynchronizationCode, UinputAbsSetup,
};
use om_proto::{InputEvent, MouseButton};

use super::{ActivityFn, Injector, Lines, ScreenMap};
use crate::shortcuts::HID_LSHIFT;
use crate::{keymap, HostActivity};

/// Name prefix of our virtual devices; the monitor skips devices with it.
const VDEV_PREFIX: &str = "Odins Mirror virtual";
const ABS_MAX: i32 = 65535;

// ---------------------------------------------------------------- monitor

fn is_pointer(dev: &Device) -> bool {
    let rel = dev
        .supported_relative_axes()
        .is_some_and(|a| a.contains(RelativeAxisCode::REL_X));
    let abs = dev
        .supported_absolute_axes()
        .is_some_and(|a| a.contains(AbsoluteAxisCode::ABS_X));
    let btn = dev.supported_keys().is_some_and(|k| {
        k.contains(KeyCode::BTN_LEFT) || k.contains(KeyCode::BTN_TOUCH)
    });
    (rel || abs) && btn
}

fn is_keyboard(dev: &Device) -> bool {
    dev.supported_keys().is_some_and(|k| k.contains(KeyCode::KEY_A) && k.contains(KeyCode::KEY_ENTER))
}

pub fn spawn_host_monitor(cb: ActivityFn) -> Result<Vec<std::thread::JoinHandle<()>>> {
    let mut threads = Vec::new();
    for (path, mut dev) in evdev::enumerate() {
        let name = dev.name().unwrap_or_default().to_string();
        if name.starts_with(VDEV_PREFIX) {
            continue;
        }
        let pointer = is_pointer(&dev);
        let keyboard = is_keyboard(&dev);
        if !pointer && !keyboard {
            continue;
        }
        tracing::info!("watching host input device {} ({name})", path.display());
        let cb = cb.clone();
        threads.push(std::thread::Builder::new().name(format!("om-evdev-{name}")).spawn(move || {
            let mut last_abs: [Option<i32>; 2] = [None, None];
            loop {
                let events = match dev.fetch_events() {
                    Ok(e) => e,
                    Err(e) => {
                        tracing::warn!("input device {name} stopped: {e}");
                        return;
                    }
                };
                for ev in events {
                    let act = match ev.event_type() {
                        EventType::RELATIVE => match RelativeAxisCode(ev.code()) {
                            RelativeAxisCode::REL_X => Some(HostActivity::Motion { dx: ev.value() as f64, dy: 0.0 }),
                            RelativeAxisCode::REL_Y => Some(HostActivity::Motion { dx: 0.0, dy: ev.value() as f64 }),
                            RelativeAxisCode::REL_WHEEL | RelativeAxisCode::REL_HWHEEL => Some(HostActivity::Scroll),
                            _ => None,
                        },
                        EventType::ABSOLUTE => {
                            let axis = match AbsoluteAxisCode(ev.code()) {
                                AbsoluteAxisCode::ABS_X => 0,
                                AbsoluteAxisCode::ABS_Y => 1,
                                _ => continue,
                            };
                            let prev = last_abs[axis].replace(ev.value());
                            prev.map(|p| {
                                // Touchpad units aren't pixels; close enough for "is the user moving".
                                let d = (ev.value() - p) as f64 / 4.0;
                                if axis == 0 {
                                    HostActivity::Motion { dx: d, dy: 0.0 }
                                } else {
                                    HostActivity::Motion { dx: 0.0, dy: d }
                                }
                            })
                        }
                        EventType::KEY if ev.value() == 1 => {
                            let code = KeyCode(ev.code());
                            if code == KeyCode::BTN_TOUCH {
                                // New finger on the pad: forget old position.
                                last_abs = [None, None];
                                None
                            } else if (0x100..0x160).contains(&code.0) {
                                Some(HostActivity::Button)
                            } else {
                                Some(HostActivity::Key)
                            }
                        }
                        _ => None,
                    };
                    if let Some(a) = act {
                        cb(a);
                    }
                }
            }
        })?);
    }
    if threads.is_empty() {
        anyhow::bail!(
            "no readable input devices in /dev/input; add your user to the `input` group (then log out/in)"
        );
    }
    Ok(threads)
}

// ---------------------------------------------------------------- injector

struct LinuxInjector {
    /// Absolute pointer (tablet-like) for MouseMoveAbs.
    abs: VirtualDevice,
    /// Relative mouse + keyboard for everything else.
    rel: VirtualDevice,
    lines: Lines,
}

pub fn create_injector() -> Result<Box<dyn Injector>> {
    let mut buttons = AttributeSet::<KeyCode>::new();
    for b in [KeyCode::BTN_LEFT, KeyCode::BTN_RIGHT, KeyCode::BTN_MIDDLE, KeyCode::BTN_SIDE, KeyCode::BTN_EXTRA] {
        buttons.insert(b);
    }
    let mut keys = buttons.clone();
    for code in keymap::all_evdev_codes() {
        keys.insert(KeyCode(code));
    }
    let mut rel_axes = AttributeSet::<RelativeAxisCode>::new();
    for a in [RelativeAxisCode::REL_X, RelativeAxisCode::REL_Y, RelativeAxisCode::REL_WHEEL, RelativeAxisCode::REL_HWHEEL] {
        rel_axes.insert(a);
    }

    let info = AbsInfo::new(0, 0, ABS_MAX, 0, 0, 1);
    let abs = VirtualDevice::builder()
        .context("open /dev/uinput (need write access; see packaging/linux)")?
        .name(&format!("{VDEV_PREFIX} pointer"))
        .with_keys(&buttons)?
        .with_absolute_axis(&UinputAbsSetup::new(AbsoluteAxisCode::ABS_X, info))?
        .with_absolute_axis(&UinputAbsSetup::new(AbsoluteAxisCode::ABS_Y, info))?
        .build()?;
    let rel = VirtualDevice::builder()?
        .name(&format!("{VDEV_PREFIX} keyboard+mouse"))
        .with_keys(&keys)?
        .with_relative_axes(&rel_axes)?
        .build()?;
    Ok(Box::new(LinuxInjector { abs, rel, lines: Lines::default() }))
}

fn syn() -> EvEvent {
    EvEvent::new(EventType::SYNCHRONIZATION.0, SynchronizationCode::SYN_REPORT.0, 0)
}

fn button_code(b: MouseButton) -> KeyCode {
    match b {
        MouseButton::Left => KeyCode::BTN_LEFT,
        MouseButton::Right => KeyCode::BTN_RIGHT,
        MouseButton::Middle => KeyCode::BTN_MIDDLE,
        MouseButton::Back => KeyCode::BTN_SIDE,
        MouseButton::Forward => KeyCode::BTN_EXTRA,
    }
}

impl Injector for LinuxInjector {
    fn inject(&mut self, ev: &InputEvent, map: &ScreenMap) -> Result<()> {
        match *ev {
            InputEvent::MouseMoveAbs { x, y } => {
                // The absolute device spans the whole desktop bounding box.
                let (gx, gy) = map.to_global(x, y);
                let d = map.desktop;
                let ax = (((gx - d.x) / (d.w - 1.0).max(1.0)) * ABS_MAX as f64).round() as i32;
                let ay = (((gy - d.y) / (d.h - 1.0).max(1.0)) * ABS_MAX as f64).round() as i32;
                self.abs.emit(&[
                    EvEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_X.0, ax),
                    EvEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_Y.0, ay),
                    syn(),
                ])?;
            }
            InputEvent::MouseMoveRel { dx, dy } => {
                self.rel.emit(&[
                    EvEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_X.0, dx),
                    EvEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_Y.0, dy),
                    syn(),
                ])?;
            }
            InputEvent::MouseButton { button, pressed } => {
                self.rel.emit(&[
                    EvEvent::new(EventType::KEY.0, button_code(button).0, pressed as i32),
                    syn(),
                ])?;
            }
            InputEvent::Scroll { dx, dy } => {
                let (dx, dy) = self.lines.add(dx, dy);
                let mut evs = Vec::new();
                if dy != 0 {
                    evs.push(EvEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_WHEEL.0, dy));
                }
                if dx != 0 {
                    evs.push(EvEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_HWHEEL.0, dx));
                }
                if !evs.is_empty() {
                    evs.push(syn());
                    self.rel.emit(&evs)?;
                }
            }
            InputEvent::Text(c) => {
                // uinput only has keys: the ones that type it on a US layout.
                let Some((key, shift)) = keymap::char_to_hid(c) else {
                    tracing::debug!("no key types {c:?}");
                    return Ok(());
                };
                let mut keys = vec![(key.0, true), (key.0, false)];
                if shift {
                    keys.insert(0, (HID_LSHIFT, true));
                    keys.push((HID_LSHIFT, false));
                }
                for (k, pressed) in keys {
                    if let Some(code) = keymap::hid_to_evdev(k) {
                        self.rel.emit(&[EvEvent::new(EventType::KEY.0, code, pressed as i32), syn()])?;
                    }
                }
            }
            InputEvent::Key { key, pressed } => {
                let Some(code) = keymap::hid_to_evdev(key.0) else {
                    tracing::debug!("no evdev code for HID {:#x}", key.0);
                    return Ok(());
                };
                self.rel.emit(&[EvEvent::new(EventType::KEY.0, code, pressed as i32), syn()])?;
            }
        }
        Ok(())
    }
}
