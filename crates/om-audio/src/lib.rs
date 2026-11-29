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

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, RwLock};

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
    pub active: AtomicBool,
    /// Apps with audio sessions, refreshed about once a second.
    pub apps: Mutex<Vec<AudioApp>>,
    /// Human-readable engine state for the GUI.
    pub status: Mutex<String>,
}

impl CaptureControl {
    pub fn new(filter: AudioFilter) -> Arc<Self> {
        Arc::new(Self {
            filter: RwLock::new(filter),
            active: AtomicBool::new(false),
            apps: Mutex::new(Vec::new()),
            status: Mutex::new("starting".into()),
        })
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
