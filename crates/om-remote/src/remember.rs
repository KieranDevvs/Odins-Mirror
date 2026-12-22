//! How you left each computer's viewer (muted, volume, screen...), so it's the
//! same next time. One small file per computer, named by its fingerprint: that
//! stays the same whether it's reached by address or through a friend, and
//! viewers of different computers never write the same file.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// `None` (or false) is "as usual": only what you changed is kept.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Kept {
    pub muted: bool,
    /// 1.0 is as sent.
    pub volume: Option<f32>,
    /// Which of its screens you were watching (0-based).
    pub screen: Option<u32>,
    /// Only where it differs from the app's own setting.
    pub smooth_video: Option<bool>,
    pub allow_tearing: Option<bool>,
    /// The phone's speed readings are up.
    pub readings: bool,
}

impl Kept {
    pub fn volume(&self) -> f32 {
        self.volume.filter(|v| v.is_finite()).unwrap_or(1.0).clamp(0.0, 1.5)
    }
}

#[derive(Debug, Default)]
pub struct Memory {
    /// None: remembering is off, or it isn't known which computer this is.
    path: Option<PathBuf>,
    kept: Kept,
    changed: bool,
}

/// Fingerprints are hex; anything else isn't going near a file name.
fn file(dir: &Path, fingerprint: &str) -> Option<PathBuf> {
    let ok = !fingerprint.is_empty() && fingerprint.len() <= 128 && fingerprint.bytes().all(|b| b.is_ascii_hexdigit() || b == b':');
    ok.then(|| dir.join("viewers").join(format!("{}.toml", fingerprint.replace(':', "").to_ascii_lowercase())))
}

impl Memory {
    /// What's remembered about this computer. `on` false: nothing, and nothing
    /// will be.
    pub fn open(dir: &Path, fingerprint: &str, on: bool) -> Self {
        let path = file(dir, fingerprint).filter(|_| on);
        let kept = path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|s| toml::from_str(&s).ok()).unwrap_or_default();
        Self { path, kept, changed: false }
    }

    pub fn get(&self) -> &Kept {
        &self.kept
    }

    /// Change something; `save` writes it.
    pub fn set(&mut self, change: impl FnOnce(&mut Kept)) {
        let before = self.kept.clone();
        change(&mut self.kept);
        self.changed |= self.kept != before;
    }

    pub fn save(&mut self) {
        if !std::mem::take(&mut self.changed) {
            return;
        }
        let Some(path) = &self.path else { return };
        if let Err(e) = write(path, &self.kept) {
            tracing::warn!("couldn't remember this computer's settings: {e:#}");
        }
    }
}

fn write(path: &Path, kept: &Kept) -> anyhow::Result<()> {
    if *kept == Kept::default() {
        return match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        };
    }
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    // Whole or not at all: the app may close a viewer at any moment.
    let tmp = path.with_extension(format!("{}.new", std::process::id()));
    std::fs::write(&tmp, toml::to_string_pretty(kept)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// The computer was removed from the list.
pub fn forget(dir: &Path, fingerprint: &str) {
    if let Some(p) = file(dir, fingerprint) {
        let _ = std::fs::remove_file(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);
    impl Dir {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!("om-remember-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            Self(d)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn comes_back_for_the_same_computer_only() {
        let d = Dir::new("same");
        let mut m = Memory::open(&d.0, "ab12", true);
        m.set(|k| {
            k.muted = true;
            k.volume = Some(0.4);
            k.screen = Some(1);
        });
        m.save();
        let again = Memory::open(&d.0, "AB:12", true);
        assert_eq!((again.get().muted, again.get().volume(), again.get().screen), (true, 0.4, Some(1)));
        assert_eq!(*Memory::open(&d.0, "cd34", true).get(), Kept::default());
        forget(&d.0, "ab12");
        assert_eq!(*Memory::open(&d.0, "ab12", true).get(), Kept::default());
    }

    #[test]
    fn off_neither_uses_nor_changes_it() {
        let d = Dir::new("off");
        let mut m = Memory::open(&d.0, "ab12", true);
        m.set(|k| k.muted = true);
        m.save();
        let mut off = Memory::open(&d.0, "ab12", false);
        assert!(!off.get().muted);
        off.set(|k| k.volume = Some(0.1));
        off.save();
        assert_eq!(*Memory::open(&d.0, "ab12", true).get(), Kept { muted: true, ..Default::default() });
    }

    #[test]
    fn bad_names_and_files_are_harmless() {
        let d = Dir::new("bad");
        assert_eq!(file(&d.0, "../../evil"), None);
        assert_eq!(file(&d.0, ""), None);
        std::fs::create_dir_all(d.0.join("viewers")).unwrap();
        std::fs::write(d.0.join("viewers/ab12.toml"), "volume = nan\nmuted = true").unwrap();
        assert_eq!(Memory::open(&d.0, "ab12", true).get().volume(), 1.0);
        std::fs::write(d.0.join("viewers/ab12.toml"), "not toml at all").unwrap();
        assert_eq!(*Memory::open(&d.0, "ab12", true).get(), Kept::default());
    }
}
