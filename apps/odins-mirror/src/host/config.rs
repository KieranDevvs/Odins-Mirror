//! Host settings, persisted as TOML in the config directory and edited live
//! from the host GUI.

use std::path::Path;

use anyhow::{Context, Result};
use om_audio::AudioFilter;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct HostConfig {
    pub network: NetworkConfig,
    pub video: VideoConfig,
    pub audio: AudioConfig,
    pub input: InputConfig,
    pub access: AccessConfig,
    pub border: BorderConfig,
    pub clipboard: ClipboardConfig,
}

/// Which way copy and paste works between this PC and viewers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardMode {
    Off,
    /// Both ways.
    #[default]
    Both,
    /// This PC's copies go to viewers.
    ToViewers,
    /// Viewers' copies come to this PC.
    FromViewers,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClipboardConfig {
    pub mode: ClipboardMode,
    /// Copied files too (sent when they're pasted).
    pub files: bool,
}

impl Default for ClipboardConfig {
    fn default() -> Self {
        Self { mode: ClipboardMode::Both, files: true }
    }
}

impl ClipboardConfig {
    /// (this PC's copies go to viewers, viewers' copies come here)
    pub fn directions(&self) -> (bool, bool) {
        match self.mode {
            ClipboardMode::Off => (false, false),
            ClipboardMode::Both => (true, true),
            ClipboardMode::ToViewers => (true, false),
            ClipboardMode::FromViewers => (false, true),
        }
    }
}

/// A coloured frame around screens people are watching (off by default).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BorderConfig {
    pub enabled: bool,
    /// "#rrggbb".
    pub color: String,
    /// Pixels.
    pub thickness: u32,
    /// Percent, 10..=100.
    pub opacity: u32,
}

impl Default for BorderConfig {
    fn default() -> Self {
        Self { enabled: false, color: "#e5484d".into(), thickness: 4, opacity: 100 }
    }
}

impl BorderConfig {
    pub const MAX_THICKNESS: u32 = 24;

    /// "#rrggbb" (or "rrggbb") as RGB; the default red if it isn't one.
    pub fn rgb(&self) -> [u8; 3] {
        parse_hex(&self.color).unwrap_or([0xe5, 0x48, 0x4d])
    }
}

/// "#rrggbb" or "rrggbb" as RGB.
pub fn parse_hex(s: &str) -> Option<[u8; 3]> {
    let h = s.trim().trim_start_matches('#');
    if h.len() != 6 || !h.is_ascii() {
        return None;
    }
    let v = u32::from_str_radix(h, 16).ok()?;
    Some([(v >> 16) as u8, (v >> 8) as u8, v as u8])
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetworkConfig {
    pub port: u16,
    /// Ask the router (UPnP) to forward the port while sharing.
    pub upnp: bool,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self { port: 47800, upnp: true }
    }
}

/// Applied live: bitrate at once, the rest by restarting the streams (viewers
/// stay connected).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoConfig {
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// auto | nvenc | amf | qsv | vaapi | videotoolbox | software
    pub encoder: String,
    /// h264 | h265 | av1
    pub codec: String,
    /// auto | dxgi | xcap
    pub capture: String,
}

impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            fps: 60,
            bitrate_kbps: 20_000,
            encoder: "auto".into(),
            codec: "h264".into(),
            capture: "auto".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    pub enabled: bool,
    pub bitrate_kbps: u32,
    pub filter: AudioFilter,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self { enabled: true, bitrate_kbps: 128, filter: AudioFilter::default() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct InputConfig {
    /// How long the host must leave the mouse alone before remote input resumes.
    pub cooldown_ms: u64,
    /// Also block remote keyboard input while the host is active.
    pub block_keyboard: bool,
    /// Replay viewers' mouse movement evenly spaced, a few ms late (smooths
    /// out an uneven connection for games).
    pub smooth_mouse: bool,
}

impl Default for InputConfig {
    fn default() -> Self {
        Self { cooldown_ms: 500, block_keyboard: false, smooth_mouse: false }
    }
}

/// What viewers may reach beyond ordinary windows. All on by default; the
/// last three need the system helper (Windows; see `helper`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AccessConfig {
    /// Everything below, whatever the individual settings say.
    pub everything: bool,
    /// Windows key, Alt+Tab, Ctrl+Esc, Alt+F4… pressed in the viewer.
    pub system_keys: bool,
    /// Programs running as administrator (Task Manager, installers…).
    pub admin_windows: bool,
    /// UAC prompts and the lock screen (the secure desktop).
    pub secure_desktop: bool,
    /// Ctrl+Alt+Del from the viewer.
    pub ctrl_alt_del: bool,
}

impl Default for AccessConfig {
    fn default() -> Self {
        Self { everything: true, system_keys: true, admin_windows: true, secure_desktop: true, ctrl_alt_del: true }
    }
}

impl AccessConfig {
    /// The settings with `everything` applied.
    pub fn effective(&self) -> Self {
        if self.everything {
            Self::default()
        } else {
            Self { everything: false, ..*self }
        }
    }
}

impl HostConfig {
    pub fn load(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(s) => toml::from_str(&s).unwrap_or_else(|e| {
                tracing::warn!("ignoring invalid {}: {e}", path.display());
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, toml::to_string_pretty(self)?).with_context(|| format!("write {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_roundtrip_and_partial_files() {
        let mut c = HostConfig::default();
        c.audio.filter.mode = om_audio::FilterMode::Include;
        c.audio.filter.apps = vec!["game.exe".into()];
        let s = toml::to_string_pretty(&c).unwrap();
        assert_eq!(toml::from_str::<HostConfig>(&s).unwrap(), c);
        // Older/hand-edited files with missing sections fall back to defaults.
        let partial: HostConfig = toml::from_str("[input]\ncooldown_ms = 900\n").unwrap();
        assert_eq!(partial.input.cooldown_ms, 900);
        assert_eq!(partial.audio, AudioConfig::default());
        assert!(!partial.border.enabled, "the sharing border is off by default");
        assert_eq!(partial.clipboard.directions(), (true, true), "the clipboard is shared both ways by default");
        assert!(partial.clipboard.files);
    }

    #[test]
    fn border_colours() {
        assert_eq!(parse_hex("#E5484D"), Some([0xe5, 0x48, 0x4d]));
        assert_eq!(parse_hex("00ff7f"), Some([0, 0xff, 0x7f]));
        assert_eq!(parse_hex("#fff"), None);
        assert_eq!(BorderConfig { color: "nonsense".into(), ..Default::default() }.rgb(), [0xe5, 0x48, 0x4d]);
    }
}
