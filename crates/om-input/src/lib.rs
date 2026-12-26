//! Input handling on the host:
//! - [`arbiter`]: decides whether remote input may be injected. The host's own
//!   physical mouse always wins: while the host user moves their mouse, remote
//!   mouse input is dropped until they've been idle for a cooldown.
//! - [`platform`]: per-OS hooks that watch the host's *physical* input (ignoring
//!   events we injected ourselves) and inject remote input.
//! - [`keymap`]: HID usage <-> native scancode tables.

pub mod arbiter;
pub mod keymap;
pub mod owed;
pub mod pads;
// Phones press keys through Android itself, in their own app.
#[cfg(not(target_os = "android"))]
pub mod platform;
pub mod shortcuts;

pub use arbiter::{ArbiterConfig, Decision, HostActivity, InputArbiter, LockChange};
pub use owed::{desktop_showing, key_down};
#[cfg(windows)]
pub use platform::raw_input;
#[cfg(not(target_os = "android"))]
pub use platform::{create_injector, init_process, spawn_host_monitor, Injector, MonitorHandle};

/// Tag stamped on every event we inject, so the host monitor can tell our own
/// synthetic input apart from the host user's physical input.
/// ("ODIN" in ASCII.)
pub const INJECTED_MARKER: usize = 0x4F44_494E;

/// Rectangle in the OS's global desktop coordinate space
/// (physical pixels on Windows/Linux, points on macOS).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// Where the streamed monitor sits, used to turn normalised client coordinates
/// into OS coordinates.
#[derive(Debug, Clone, Copy)]
pub struct ScreenMap {
    /// The monitor being streamed.
    pub monitor: Rect,
    /// Bounding box of all monitors (needed by absolute-pointer devices on Linux).
    pub desktop: Rect,
}

impl ScreenMap {
    /// Normalised (0..1) monitor coordinates -> global desktop coordinates.
    pub fn to_global(&self, nx: f32, ny: f32) -> (f64, f64) {
        let nx = (nx as f64).clamp(0.0, 1.0);
        let ny = (ny as f64).clamp(0.0, 1.0);
        (self.monitor.x + nx * (self.monitor.w - 1.0), self.monitor.y + ny * (self.monitor.h - 1.0))
    }
}
