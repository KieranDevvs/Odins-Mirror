//! Devices this PC trusts: they connect and send commands (sleep, turn off…)
//! without anyone here being asked.
//!
//! The rules, all enforced here or in `HostState`, never by the device:
//! - A device is its certificate's fingerprint, which it proved it holds the
//!   key to in the TLS handshake (`om_net::peer_fingerprint`). Names, addresses
//!   and anything else it says about itself don't count.
//! - Only `grant` adds one, and only `HostState::trust` calls it: from a click
//!   at this PC, refused while any viewer has the keyboard or mouse. No
//!   message can. There's nothing to forge: devices hold no token or password.
//! - `revoke` works at once: open connections are watching (see `watch`), and
//!   every command checks again before it runs.
//! - If in doubt, nobody is trusted: a damaged list is an empty list, trust
//!   that can't be saved isn't given, and a revocation that can't be saved
//!   removes the whole list from disk, so it can't come back on restart.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrustedDevice {
    /// SHA-256 of its certificate, as `om_net::fingerprint` writes it.
    pub fingerprint: String,
    /// The name shown when it was trusted. The device can't change it.
    pub name: String,
    /// Unix seconds.
    pub added: u64,
    #[serde(default)]
    pub last_seen: Option<u64>,
}

#[derive(Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    device: Vec<TrustedDevice>,
}

pub struct TrustStore {
    path: PathBuf,
    list: Mutex<Vec<TrustedDevice>>,
    changed: watch::Sender<u64>,
    /// When each device was last revoked, as counted by `changed`.
    revoked: Mutex<HashMap<String, u64>>,
    /// Something the person at this PC should know (a damaged list…).
    problem: Mutex<Option<String>>,
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Exactly what `om_net::fingerprint` produces: 32 upper-case hex bytes, colons between.
fn well_formed(fp: &str) -> bool {
    fp.len() == 95
        && fp.bytes().enumerate().all(|(i, b)| match i % 3 {
            2 => b == b':',
            _ => b.is_ascii_digit() || (b'A'..=b'F').contains(&b),
        })
}

impl TrustStore {
    pub fn load(path: &Path) -> Self {
        let (list, problem) = match std::fs::read_to_string(path) {
            Ok(s) => match toml::from_str::<File>(&s) {
                Ok(f) if f.device.iter().all(|d| well_formed(&d.fingerprint)) => (f.device, None),
                _ => {
                    tracing::error!("{} is damaged: trusting nobody", path.display());
                    // Kept for a look, out of the way of the next save.
                    let _ = std::fs::rename(path, path.with_extension("toml.damaged"));
                    (Vec::new(), Some("The list of trusted devices was damaged, so nobody is trusted. Pair your devices again."))
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Vec::new(), None),
            Err(e) => {
                tracing::error!("read {}: {e}: trusting nobody", path.display());
                (Vec::new(), Some("The list of trusted devices couldn't be read, so nobody is trusted."))
            }
        };
        Self {
            path: path.to_path_buf(),
            list: Mutex::new(list),
            changed: watch::channel(0).0,
            revoked: Mutex::default(),
            problem: Mutex::new(problem.map(str::to_string)),
        }
    }

    pub fn list(&self) -> Vec<TrustedDevice> {
        self.list.lock().unwrap().clone()
    }

    pub fn problem(&self) -> Option<String> {
        self.problem.lock().unwrap().clone()
    }

    /// The trusted device with this (proven) fingerprint, if it is one.
    pub fn find(&self, fingerprint: Option<&str>) -> Option<TrustedDevice> {
        let fp = fingerprint?;
        self.list.lock().unwrap().iter().find(|d| d.fingerprint == fp).cloned()
    }

    /// Changes with every grant and revocation.
    pub fn watch(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// Was this device revoked after `watch` counted `since`? (Even if it was
    /// trusted again afterwards: that takes a new connection.)
    pub fn revoked_since(&self, fingerprint: &str, since: u64) -> bool {
        self.revoked.lock().unwrap().get(fingerprint).is_some_and(|n| *n > since)
    }

    /// Trust a device. Saved first: trust that can't be saved isn't given.
    pub fn grant(&self, fingerprint: &str, name: &str) -> Result<()> {
        if !well_formed(fingerprint) {
            bail!("that device has no valid key");
        }
        let mut list = self.list.lock().unwrap();
        let mut new = list.clone();
        new.retain(|d| d.fingerprint != fingerprint);
        new.push(TrustedDevice { fingerprint: fingerprint.into(), name: name.into(), added: now(), last_seen: None });
        self.save(&new).context("the trusted devices couldn't be saved")?;
        *list = new;
        drop(list);
        *self.problem.lock().unwrap() = None;
        tracing::warn!("now trusting '{name}' ({fingerprint})");
        self.changed.send_modify(|n| *n += 1);
        Ok(())
    }

    /// Stop trusting a device, at once.
    pub fn revoke(&self, fingerprint: &str) {
        let mut list = self.list.lock().unwrap();
        list.retain(|d| d.fingerprint != fingerprint);
        // In force from here on, whatever happens to the file.
        self.changed.send_modify(|n| {
            *n += 1;
            self.revoked.lock().unwrap().insert(fingerprint.into(), *n);
        });
        tracing::warn!("no longer trusting {fingerprint}");
        if let Err(e) = self.save(&list) {
            tracing::error!("save the trusted devices: {e:#}");
            let gone = match std::fs::remove_file(&self.path) {
                Ok(()) => true,
                Err(e) => e.kind() == std::io::ErrorKind::NotFound,
            };
            *self.problem.lock().unwrap() = Some(if gone {
                "The list couldn't be saved. Other devices will need pairing again after a restart.".into()
            } else {
                format!("The device is blocked for now, but {} couldn't be changed: delete it, or the device is trusted again after a restart.", self.path.display())
            });
        }
    }

    /// Note that a trusted device was here.
    pub fn seen(&self, fingerprint: &str) {
        let mut list = self.list.lock().unwrap();
        if let Some(d) = list.iter_mut().find(|d| d.fingerprint == fingerprint) {
            // A phone checks every few seconds while it's open.
            if d.last_seen.is_some_and(|t| now().saturating_sub(t) < 60) {
                return;
            }
            d.last_seen = Some(now());
            if let Err(e) = self.save(&list) {
                tracing::debug!("save the trusted devices: {e:#}");
            }
        }
    }

    /// Whole or not at all: a crash halfway leaves the old list.
    fn save(&self, list: &[TrustedDevice]) -> Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("toml.new");
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(toml::to_string_pretty(&File { device: list.to_vec() })?.as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fp(n: u8) -> String {
        vec![format!("{n:02X}"); 32].join(":")
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("om-trust-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("trusted.toml")
    }

    #[test]
    fn granted_until_revoked_across_restarts() {
        let path = temp("life");
        let s = TrustStore::load(&path);
        assert!(s.find(Some(&fp(1))).is_none() && s.find(None).is_none(), "nobody is trusted to begin with");
        s.grant(&fp(1), "Phone").unwrap();
        s.grant(&fp(2), "Tablet").unwrap();
        let s = TrustStore::load(&path);
        assert_eq!(s.find(Some(&fp(1))).unwrap().name, "Phone");
        let mut w = s.watch();
        w.borrow_and_update();
        s.revoke(&fp(1));
        assert!(w.has_changed().unwrap(), "open connections are told");
        assert!(s.find(Some(&fp(1))).is_none());
        let s = TrustStore::load(&path);
        assert!(s.find(Some(&fp(1))).is_none(), "still revoked after a restart");
        assert!(s.find(Some(&fp(2))).is_some(), "the other device isn't affected");
    }

    #[test]
    fn no_revocation_is_missed_by_someone_slow_to_look() {
        let s = TrustStore::load(&temp("late"));
        s.grant(&fp(1), "Phone").unwrap();
        let w = s.watch();
        let since = *w.borrow();
        // All of this before the connection's guard gets to run.
        s.revoke(&fp(1));
        s.grant(&fp(1), "Phone").unwrap();
        assert!(w.has_changed().unwrap());
        assert!(s.revoked_since(&fp(1), since));
        assert!(!s.revoked_since(&fp(2), since), "other devices stay connected");
        assert!(!s.revoked_since(&fp(1), *s.watch().borrow()), "a new connection is fine");
    }

    #[test]
    fn a_damaged_list_trusts_nobody() {
        for bad in [
            "not toml [".to_string(),
            "[[device]]\nfingerprint = \"\"\nname = \"x\"\nadded = 1\n".to_string(),
            format!("[[device]]\nfingerprint = \"{}\"\nname = \"x\"\nadded = 1\n", fp(0xAB).to_lowercase()),
        ] {
            let path = temp("damaged");
            std::fs::write(&path, bad).unwrap();
            let s = TrustStore::load(&path);
            assert!(s.list().is_empty() && s.problem().is_some());
            assert!(s.find(Some("")).is_none());
        }
    }

    #[test]
    fn trust_that_cannot_be_saved_is_not_given() {
        // A folder where the file should be.
        let path = temp("unsaved");
        std::fs::create_dir_all(path.join("x")).unwrap();
        let s = TrustStore::load(&path);
        assert!(s.grant(&fp(1), "Phone").is_err());
        assert!(s.find(Some(&fp(1))).is_none());
        assert!(s.grant("nonsense", "Phone").is_err());
    }
}
