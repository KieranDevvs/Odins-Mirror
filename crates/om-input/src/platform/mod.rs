//! Per-OS input backends.
//!
//! | OS      | Host monitor (physical input)            | Injection                         |
//! |---------|------------------------------------------|-----------------------------------|
//! | Windows | Raw Input (hooks as a fallback)          | SendInput                         |
//! | macOS   | CGEventTap (listen-only)                 | CGEventPost                       |
//! | Linux   | evdev (/dev/input/event*, X11 + Wayland) | uinput virtual devices            |
//!
//! Our own injected events have no device in Raw Input and are tagged with
//! [`crate::INJECTED_MARKER`] (Windows
//! dwExtraInfo, macOS event user-data field) or come from a uinput device with
//! a known name (Linux), so the monitor never mistakes them for the host user.

use anyhow::Result;
use om_proto::InputEvent;

use crate::{HostActivity, Rect};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use self::windows as imp;
/// Windows Raw Input on its own thread (see [`windows::raw`]).
#[cfg(windows)]
pub use self::windows::raw as raw_input;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use self::macos as imp;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use self::linux as imp;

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

/// Process-wide setup that must run before any capture or input code
/// (on Windows: per-monitor DPI awareness so all coordinates are physical pixels).
pub fn init_process() {
    #[cfg(windows)]
    imp::ensure_dpi_aware();
}

/// Scrolling in whole lines, for systems that take nothing finer: parts of a
/// line (touch screens, touchpads) add up instead of being rounded away.
#[cfg_attr(windows, allow(dead_code))]
#[derive(Default)]
struct Lines {
    x: f32,
    y: f32,
}

#[cfg_attr(windows, allow(dead_code))]
impl Lines {
    fn add(&mut self, dx: f32, dy: f32) -> (i32, i32) {
        self.x += dx;
        self.y += dy;
        let whole = (self.x.trunc(), self.y.trunc());
        self.x -= whole.0;
        self.y -= whole.1;
        (whole.0 as i32, whole.1 as i32)
    }
}

pub trait Injector {
    /// map says which monitor the event's normalised coordinates refer to
    /// (each client may be viewing a different monitor).
    fn inject(&mut self, ev: &InputEvent, map: &ScreenMap) -> Result<()>;
}

/// Create the OS injector. Not `Send` on every platform: construct it on the
/// thread that will use it.
pub fn create_injector() -> Result<Box<dyn Injector>> {
    imp::create_injector()
}

/// Keeps the monitor alive; dropping it does not stop the OS hook thread
/// (it lives for the process), but the callback stops being useful once its
/// receiver is gone.
pub struct MonitorHandle {
    _threads: Vec<std::thread::JoinHandle<()>>,
}

/// Start watching the host's physical mouse (and keyboard). `on_activity` is
/// called from a background thread and must be cheap (e.g. send on a channel).
pub fn spawn_host_monitor<F>(on_activity: F) -> Result<MonitorHandle>
where
    F: Fn(HostActivity) + Send + Sync + 'static,
{
    let threads = imp::spawn_host_monitor(std::sync::Arc::new(on_activity))?;
    Ok(MonitorHandle { _threads: threads })
}

pub(crate) type ActivityFn = std::sync::Arc<dyn Fn(HostActivity) + Send + Sync>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_lines_add_up() {
        let mut l = Lines::default();
        assert_eq!(l.add(0.0, 0.4), (0, 0));
        assert_eq!(l.add(0.0, 0.4), (0, 0));
        assert_eq!(l.add(0.0, 0.4), (0, 1));
        assert_eq!(l.add(-2.0, 0.0), (-2, 0));
    }
}
