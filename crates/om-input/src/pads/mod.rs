//! Controllers that aren't there: a viewer's own controller, plugged into this
//! computer as an Xbox 360 one, which every game knows.
//!
//! | OS      | how                                                        |
//! |---------|------------------------------------------------------------|
//! | Windows | ViGEmBus, a driver its user installs (games' own API has no other way in) |
//! | Linux   | uinput, like the virtual mouse (no vibration)              |
//! | macOS   | not possible without a driver signed for it by Apple       |

use om_proto::{ControllerState, Pad};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as os;
#[cfg(windows)]
use windows as os;

/// Unplugged when dropped.
pub trait VirtualPad: Send {
    fn set(&mut self, pad: &Pad) -> anyhow::Result<()>;
}

/// Told how hard to shake: the strong (left) motor and the weak one, 0..=255.
pub type Rumble = Box<dyn FnMut(u8, u8) + Send>;

/// Where a game gets it from, in its user's words.
pub const DRIVER: &str = "ViGEmBus";
pub const DRIVER_PAGE: &str = "https://github.com/nefarius/ViGEmBus/releases/latest";

/// Plug one in. May take a moment.
#[cfg(any(windows, target_os = "linux"))]
pub fn plug(rumble: Rumble) -> Result<Box<dyn VirtualPad>, ControllerState> {
    os::plug(rumble)
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn plug(_: Rumble) -> Result<Box<dyn VirtualPad>, ControllerState> {
    Err(ControllerState::Unsupported)
}

/// Whether [`plug`] would work, without plugging anything in.
pub fn available() -> ControllerState {
    #[cfg(any(windows, target_os = "linux"))]
    return os::available();
    #[cfg(not(any(windows, target_os = "linux")))]
    ControllerState::Unsupported
}
