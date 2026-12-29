//! Audio for Odin's Mirror:
//! - [`filter`]: which apps get streamed (exclude list or include list).
//! - host capture of individual apps: WASAPI process loopback (Windows),
//!   PipeWire (Linux), ScreenCaptureKit (macOS).
//! - [`codec`]: Opus, 48 kHz stereo, 10 ms frames.
//! - [`playback`]: client output with a jitter buffer.

pub mod codec;
pub mod filter;
pub mod playback;
// Pure Rust (talks to PipeWire's CLI tools), so it also builds in tests elsewhere.
#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod pipewire;
#[cfg(target_os = "macos")]
mod screencapturekit;
#[cfg(windows)]
mod wasapi;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::Result;

pub use filter::{AudioFilter, FilterMode};

/// A process that currently has an audio session on the host.
#[derive(Debug, Clone)]
pub struct AudioApp {
    pub pid: u32,
    pub name: String,
    /// Producing sound right now (vs. an idle session).
    pub playing: bool,
    /// Included in the stream under the current filter.
    pub captured: bool,
}

/// Shared between the capture engine and whoever configures it (host GUI).
pub struct CaptureControl {
    pub filter: RwLock<AudioFilter>,
    /// Capture only while true (audio enabled and at least one viewer).
    active: AtomicBool,
    /// Apps with audio sessions, refreshed about once a second while capturing
    /// or while someone looks at them (see [`Self::look`]).
    pub apps: Mutex<Vec<AudioApp>>,
    /// Human-readable engine state for the GUI.
    pub status: Mutex<String>,
    needs: Mutex<Needs>,
    changed: Condvar,
}

/// Whether there's any work for the engine.
#[derive(Default)]
struct Needs {
    /// Counts what the engine has to act on, so it can't sleep through one
    /// that comes while it's working.
    changes: u64,
    looked: Option<Instant>,
}

/// The app list is kept fresh for this long after a look at it.
const LOOKING: Duration = Duration::from_secs(3);

impl CaptureControl {
    pub fn new(filter: AudioFilter) -> Arc<Self> {
        Arc::new(Self {
            filter: RwLock::new(filter),
            active: AtomicBool::new(false),
            apps: Mutex::new(Vec::new()),
            status: Mutex::new("starting".into()),
            needs: Mutex::default(),
            changed: Condvar::new(),
        })
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// Start or stop capturing.
    pub fn set_active(&self, active: bool) {
        let mut n = self.needs.lock().unwrap();
        if self.active.swap(active, Ordering::Relaxed) != active {
            n.changes += 1;
            self.changed.notify_all();
        }
    }

    /// Call this for every frame that shows the app list or status.
    pub fn look(&self) {
        let mut n = self.needs.lock().unwrap();
        if n.looked.replace(Instant::now()).is_none_or(|t| t.elapsed() > LOOKING) {
            n.changes += 1;
            self.changed.notify_all();
        }
    }

    /// For the mixer: sleep until there's something to capture.
    fn wait_until_active(&self) {
        let n = self.needs.lock().unwrap();
        drop(self.changed.wait_while(n, |_| !self.is_active()).unwrap());
    }

    /// For the engine: sleep until it's time to look at the apps again. That's
    /// after `every`, or once somebody needs it. `seen`: the changes it has
    /// acted on, 0 to begin with.
    fn rest(&self, every: Duration, seen: &mut u64) {
        let mut n = self.needs.lock().unwrap();
        let needed = self.is_active() || n.looked.is_some_and(|t| t.elapsed() <= LOOKING);
        let unseen = |n: &mut Needs| n.changes == *seen;
        n = if needed { self.changed.wait_timeout_while(n, every, unseen).unwrap().0 } else { self.changed.wait_while(n, unseen).unwrap() };
        *seen = n.changes;
    }
}

/// Heading for the host GUI's app list. macOS can't tell which apps are
/// making sound, so it lists running apps instead.
pub fn app_list_title() -> &'static str {
    if cfg!(target_os = "macos") { "Running apps" } else { "Apps with audio right now" }
}

/// Receives one mixed 10 ms frame (interleaved stereo f32, 48 kHz) at a time.
pub type FrameSink = Box<dyn FnMut(&[f32]) + Send>;

/// Start per-app capture. Frames are delivered while `ctl.active` is set.
pub fn spawn_capture(ctl: Arc<CaptureControl>, sink: FrameSink) -> Result<()> {
    #[cfg(windows)]
    {
        wasapi::check_supported()?;
        wasapi::spawn(ctl, sink)
    }
    #[cfg(target_os = "linux")]
    {
        pipewire::check_supported()?;
        pipewire::spawn(ctl, sink)
    }
    #[cfg(target_os = "macos")]
    {
        screencapturekit::check_supported()?;
        screencapturekit::spawn(ctl, sink)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = (ctl, sink);
        anyhow::bail!("per-app audio capture isn't supported on this OS")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_engine_rests_until_it_is_needed() {
        let ctl = CaptureControl::new(AudioFilter::default());
        let (tx, rounds) = std::sync::mpsc::channel();
        let c = ctl.clone();
        std::thread::spawn(move || {
            let mut seen = 0;
            while tx.send(c.is_active()).is_ok() {
                c.rest(Duration::from_millis(20), &mut seen);
            }
        });
        let soon = Duration::from_secs(5);
        assert_eq!(rounds.recv_timeout(soon), Ok(false), "once at the start");
        assert!(rounds.recv_timeout(Duration::from_millis(200)).is_err(), "then nobody needs it");
        ctl.set_active(true);
        for _ in 0..3 {
            assert_eq!(rounds.recv_timeout(soon), Ok(true), "keeps going while capturing");
        }
        ctl.set_active(false);
        // It has to see that capturing is over, to stop it.
        while rounds.recv_timeout(soon).expect("a last round") {}
        assert!(rounds.recv_timeout(Duration::from_millis(200)).is_err());
        ctl.look();
        assert_eq!(rounds.recv_timeout(soon), Ok(false), "someone wants the list");
    }

    #[test]
    fn a_change_during_a_round_is_not_slept_through() {
        let ctl = CaptureControl::new(AudioFilter::default());
        ctl.set_active(true);
        let mut seen = 0;
        ctl.rest(Duration::from_secs(60), &mut seen);
        // Stopped after the engine looked, before it rests: this must return.
        ctl.set_active(false);
        ctl.rest(Duration::from_secs(60), &mut seen);
        assert_eq!(seen, 2);
    }
}
