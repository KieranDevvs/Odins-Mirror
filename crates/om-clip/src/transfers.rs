//! Saving files the other side copied, from the app itself.
//!
//! When the other computer copies files (and the clipboard settings allow
//! files), they're offered here as well as on the clipboard: a card in the
//! app window (host) or the viewer window says who copied what, with **Save
//! to Downloads** (`om_ui::transfers` draws it). Saving fetches each file over its own QUIC stream (the
//! same fetches a paste in Explorer makes) with progress and Cancel. On
//! Linux and macOS this is the way to receive files; on Windows it's an
//! alternative to pasting in Explorer.
//!
//! Paths come from the other computer, so each one is checked: no absolute
//! paths, no "..", nothing that could land outside the folder it's saved to.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use om_proto::{ClipFile, ClipItem, ClipOffer};

use crate::Fetch;

#[derive(Clone, Debug, PartialEq)]
pub enum Stage {
    Offered,
    Saving,
    /// Saved; the first thing saved (for "Show in folder").
    Done(PathBuf),
    Failed(String),
    Cancelled,
}

/// Files offered by the other side.
pub struct Incoming {
    pub id: u64,
    /// The connection they came from.
    pub owner: u64,
    /// Who copied them.
    pub from: String,
    serial: u64,
    files: Vec<ClipFile>,
    pub total: u64,
    fetch: Arc<dyn Fetch>,
    stage: Mutex<Stage>,
    pub done: AtomicU64,
    cancel: AtomicBool,
    /// The file being saved now.
    pub current: Mutex<String>,
    pub started: Mutex<Option<Instant>>,
}

impl Incoming {
    pub fn stage(&self) -> Stage {
        self.stage.lock().unwrap().clone()
    }

    /// "3 files and 1 folder, 1.2 GB"
    pub fn summary(&self) -> String {
        let tops: Vec<&ClipFile> = self.files.iter().filter(|f| !f.path.contains('/')).collect();
        let (dirs, files) = (tops.iter().filter(|f| f.dir).count(), tops.iter().filter(|f| !f.dir).count());
        let plural = |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        let what = match (files, dirs) {
            (f, 0) => plural(f, "file", "files"),
            (0, d) => plural(d, "folder", "folders"),
            (f, d) => format!("{} and {}", plural(f, "file", "files"), plural(d, "folder", "folders")),
        };
        format!("{what}, {}", bytes(self.total))
    }

    /// The top-level names, for the card.
    pub fn names(&self) -> Vec<&str> {
        self.files.iter().filter(|f| !f.path.contains('/')).map(|f| f.path.as_str()).collect()
    }
}

/// Where saved files go. Paths are safe, relative parts; the first is one
/// `free` gave.
pub trait Place {
    /// `name`, or one like it that isn't taken.
    fn free(&self, name: &str) -> String;
    fn folder(&self, path: &[&str]) -> Result<()>;
    fn create(&self, path: &[&str]) -> Result<Box<dyn Saving>>;
    /// Where that is, to tell people.
    fn at(&self, path: &[&str]) -> PathBuf;
}

/// A file being saved: gone again if it's dropped before `keep`.
pub trait Saving: Write {
    fn keep(self: Box<Self>) -> Result<()>;
}

/// This app's way of saving and of showing what's saved.
pub struct Saver {
    pub place: fn() -> Result<Box<dyn Place>>,
    pub show: fn(&Path),
}

/// The Downloads folder.
pub const DOWNLOADS: Saver = Saver { place: || Ok(Box::new(Folder(downloads_dir()?))), show: show_in_folder };

struct Folder(PathBuf);

impl Place for Folder {
    fn free(&self, name: &str) -> String {
        unique_name(&self.0, name)
    }

    fn folder(&self, path: &[&str]) -> Result<()> {
        let p = self.at(path);
        std::fs::create_dir_all(&p).with_context(|| format!("create {}", p.display()))
    }

    fn create(&self, path: &[&str]) -> Result<Box<dyn Saving>> {
        let path = self.at(path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        let partial = path.with_file_name(format!("{}.part", path.file_name().unwrap_or_default().to_string_lossy()));
        let out = std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(&partial)?);
        Ok(Box::new(Partial { out: Some(out), partial, path }))
    }

    fn at(&self, path: &[&str]) -> PathBuf {
        path.iter().fold(self.0.clone(), |p, part| p.join(part))
    }
}

struct Partial {
    /// None once it's been kept.
    out: Option<std::io::BufWriter<std::fs::File>>,
    partial: PathBuf,
    path: PathBuf,
}

impl Write for Partial {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.out.as_mut().map_or(Ok(0), |o| o.write(b))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.out.as_mut().map_or(Ok(()), |o| o.flush())
    }
}

impl Saving for Partial {
    fn keep(mut self: Box<Self>) -> Result<()> {
        self.flush()?;
        // Closed first: Windows renames no open files.
        self.out = None;
        std::fs::rename(&self.partial, &self.path)?;
        Ok(())
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        if self.out.take().is_some() {
            let _ = std::fs::remove_file(&self.partial);
        }
    }
}

/// Files offered by the other side(s), newest last.
pub struct Transfers {
    saver: Saver,
    list: Mutex<Vec<Arc<Incoming>>>,
    next: AtomicU64,
    /// Wakes the window showing the cards.
    notify: Box<dyn Fn() + Send + Sync>,
}

impl Transfers {
    pub fn new(saver: Saver, notify: impl Fn() + Send + Sync + 'static) -> Arc<Transfers> {
        Arc::new(Transfers { saver, list: Mutex::new(Vec::new()), next: AtomicU64::new(1), notify: Box::new(notify) })
    }

    /// `owner` copied something: offer its files (if any), replacing that
    /// side's earlier offer that nobody started saving.
    pub fn offer(&self, owner: u64, from: &str, offer: &ClipOffer, fetch: Arc<dyn Fetch>) {
        let mut list = self.list.lock().unwrap();
        list.retain(|i| !(i.owner == owner && i.stage() == Stage::Offered));
        if !offer.files.is_empty() {
            list.push(Arc::new(Incoming {
                id: self.next.fetch_add(1, Ordering::Relaxed),
                owner,
                from: from.to_string(),
                serial: offer.serial,
                total: offer.files.iter().filter(|f| !f.dir).map(|f| f.size).sum(),
                files: offer.files.clone(),
                fetch,
                stage: Mutex::new(Stage::Offered),
                done: AtomicU64::new(0),
                cancel: AtomicBool::new(false),
                current: Mutex::new(String::new()),
                started: Mutex::new(None),
            }));
        }
        drop(list);
        (self.notify)();
    }

    /// `owner` disconnected: its offers can't be fetched any more.
    pub fn owner_gone(&self, owner: u64) {
        self.list.lock().unwrap().retain(|i| !(i.owner == owner && i.stage() == Stage::Offered));
        (self.notify)();
    }

    pub fn list(&self) -> Vec<Arc<Incoming>> {
        self.list.lock().unwrap().clone()
    }

    pub fn is_empty(&self) -> bool {
        self.list.lock().unwrap().is_empty()
    }

    /// Something is being saved (progress to keep drawing).
    pub fn busy(&self) -> bool {
        self.list.lock().unwrap().iter().any(|i| i.stage() == Stage::Saving)
    }

    fn get(&self, id: u64) -> Option<Arc<Incoming>> {
        self.list.lock().unwrap().iter().find(|i| i.id == id).cloned()
    }

    /// Save offer `id` to the Downloads folder, on a thread of its own.
    pub fn save(self: &Arc<Self>, id: u64) {
        let Some(item) = self.get(id) else { return };
        *item.stage.lock().unwrap() = Stage::Saving;
        *item.started.lock().unwrap() = Some(Instant::now());
        item.cancel.store(false, Ordering::Relaxed);
        item.done.store(0, Ordering::Relaxed);
        let me = self.clone();
        std::thread::spawn(move || {
            let stage = match (me.saver.place)().and_then(|place| save_all(&item, &*place, &*me.notify)) {
                Ok(first) => {
                    tracing::info!("saved files from {} to {}", item.from, first.display());
                    Stage::Done(first)
                }
                Err(_) if item.cancel.load(Ordering::Relaxed) => Stage::Cancelled,
                Err(e) => {
                    tracing::warn!("saving files from {}: {e:#}", item.from);
                    Stage::Failed(format!("{e:#}"))
                }
            };
            *item.stage.lock().unwrap() = stage;
            (me.notify)();
        });
        (self.notify)();
    }

    pub fn show(&self, saved: &Path) {
        (self.saver.show)(saved);
    }

    pub fn cancel(&self, id: u64) {
        if let Some(i) = self.get(id) {
            i.cancel.store(true, Ordering::Relaxed);
        }
    }

    pub fn dismiss(&self, id: u64) {
        self.list.lock().unwrap().retain(|i| !(i.id == id && i.stage() != Stage::Saving));
        (self.notify)();
    }
}

/// `path` from the other side as safe parts to join under a folder: no
/// absolute paths, drive letters, "..", or characters that change meaning.
fn safe_parts(path: &str) -> Option<Vec<&str>> {
    let parts: Vec<&str> = path.split('/').collect();
    let ok = |p: &&str| {
        !p.is_empty()
            && *p != "."
            && *p != ".."
            && !p.ends_with('.')
            && !p.ends_with(' ')
            && !p.chars().any(|c| c.is_control() || matches!(c, '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    };
    (!parts.is_empty() && parts.iter().all(ok)).then_some(parts)
}

/// `name` in `dir`, or "name (2).ext" and so on if that's taken.
fn unique_name(dir: &Path, name: &str) -> String {
    if !dir.join(name).exists() {
        return name.to_string();
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    (2..)
        .map(|n| format!("{stem} ({n}){ext}"))
        .find(|n| !dir.join(n).exists())
        .unwrap()
}

/// Save every file and folder of `item`. Returns where the first thing went.
fn save_all(item: &Incoming, place: &dyn Place, notify: &dyn Fn()) -> Result<PathBuf> {
    // Each top-level name gets a free one (never overwrite).
    let mut tops: HashMap<String, String> = HashMap::new();
    let mut first = None;
    let mut last_notify = Instant::now();
    let mut buf = vec![0u8; 1 << 20];
    for (i, f) in item.files.iter().enumerate() {
        if item.cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        let Some(mut parts) = safe_parts(&f.path) else {
            tracing::warn!("skipped an unsafe path from the other device: {:?}", f.path);
            continue;
        };
        let top = tops.entry(parts[0].to_string()).or_insert_with(|| place.free(parts[0])).clone();
        parts[0] = &top;
        first.get_or_insert_with(|| place.at(&parts));
        if f.dir {
            place.folder(&parts)?;
            continue;
        }
        *item.current.lock().unwrap() = f.path.clone();
        let (len, mut r) = item.fetch.open(item.serial, ClipItem::File(i as u32)).with_context(|| format!("fetch {}", f.path))?;
        let mut save = || -> Result<()> {
            let mut out = place.create(&parts)?;
            let mut got = 0u64;
            while got < len {
                if item.cancel.load(Ordering::Relaxed) {
                    bail!("cancelled");
                }
                let n = r.read(&mut buf)?;
                if n == 0 {
                    bail!("the transfer ended early");
                }
                out.write_all(&buf[..n])?;
                got += n as u64;
                item.done.fetch_add(n as u64, Ordering::Relaxed);
                if last_notify.elapsed().as_millis() >= 100 {
                    notify();
                    last_notify = Instant::now();
                }
            }
            out.keep()
        };
        save().with_context(|| format!("save {}", f.path))?;
    }
    first.context("nothing could be saved")
}

/// The Downloads folder (created if missing). `ODINS_MIRROR_DOWNLOADS_DIR`
/// replaces it (testing).
pub fn downloads_dir() -> Result<PathBuf> {
    if let Some(d) = std::env::var_os("ODINS_MIRROR_DOWNLOADS_DIR") {
        std::fs::create_dir_all(&d)?;
        return Ok(PathBuf::from(d));
    }
    #[cfg(windows)]
    let dir = unsafe {
        use windows::Win32::System::Com::CoTaskMemFree;
        use windows::Win32::UI::Shell::{SHGetKnownFolderPath, FOLDERID_Downloads, KF_FLAG_DEFAULT};
        let p = SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DEFAULT, None)?;
        let s = p.to_string();
        CoTaskMemFree(Some(p.0 as *const _));
        PathBuf::from(s?)
    };
    #[cfg(not(windows))]
    let dir = {
        let home = PathBuf::from(std::env::var_os("HOME").context("no home folder")?);
        // Linux: the desktop's own Downloads folder (XDG user dirs), if set.
        let xdg = std::fs::read_to_string(home.join(".config/user-dirs.dirs")).ok().and_then(|s| {
            s.lines().find_map(|l| l.strip_prefix("XDG_DOWNLOAD_DIR=")).map(|v| {
                let v = v.trim().trim_matches('"');
                PathBuf::from(v.replacen("$HOME", &home.to_string_lossy(), 1))
            })
        });
        xdg.unwrap_or_else(|| home.join("Downloads"))
    };
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Open the file manager at `path`, selected where the system allows.
pub fn show_in_folder(path: &Path) {
    #[cfg(windows)]
    let r = {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", path.display())).spawn()
    };
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg("-R").arg(path).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let r = std::process::Command::new("xdg-open").arg(path.parent().unwrap_or(path)).spawn();
    if let Err(e) = r {
        tracing::warn!("open the folder: {e}");
    }
}

/// "1.2 GB"
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} {}", if n == 1 { "byte" } else { "bytes" })
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// "1 min 20 s"
pub fn duration(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs} s"),
        60..=3599 => format!("{} min {} s", secs / 60, secs % 60),
        _ => format!("{} h {} min", secs / 3600, secs % 3600 / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsafe_paths_are_refused() {
        assert_eq!(safe_parts("photos/a.jpg"), Some(vec!["photos", "a.jpg"]));
        for bad in ["../evil", "a/../../b", "/etc/passwd", "C:/x", "a\\b", "", "a//b", "trailing.", "con:"] {
            assert_eq!(safe_parts(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn names_never_overwrite() {
        let dir = std::env::temp_dir().join(format!("om-transfer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(unique_name(&dir, "a.txt"), "a.txt");
        std::fs::write(dir.join("a.txt"), b"").unwrap();
        std::fs::write(dir.join("a (2).txt"), b"").unwrap();
        assert_eq!(unique_name(&dir, "a.txt"), "a (3).txt");
        std::fs::create_dir(dir.join("photos")).unwrap();
        assert_eq!(unique_name(&dir, "photos"), "photos (2)");
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct Given(&'static [u8], u64);

    impl Fetch for Given {
        fn open(&self, _: u64, _: ClipItem) -> Result<(u64, Box<dyn Read + Send>)> {
            Ok((self.1, Box::new(self.0)))
        }
    }

    /// Save one file "pics/a.jpg", said to be `len` long but really `data`.
    fn saved(dir: &Path, data: &'static [u8], len: u64) -> Stage {
        let file = |path: &str, dir| ClipFile { path: path.into(), dir, size: len, modified: 0 };
        let t = Transfers::new(DOWNLOADS, || {});
        t.offer(1, "a friend", &ClipOffer { serial: 1, files: vec![file("pics", true), file("pics/a.jpg", false)], ..Default::default() }, Arc::new(Given(data, len)));
        let item = t.list()[0].clone();
        let r = save_all(&item, &Folder(dir.to_path_buf()), &|| {});
        r.map_or_else(|e| Stage::Failed(format!("{e:#}")), Stage::Done)
    }

    #[test]
    fn a_half_saved_file_is_taken_away() {
        let dir = std::env::temp_dir().join(format!("om-saving-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(saved(&dir, b"12345", 5), Stage::Done(dir.join("pics")));
        assert_eq!(std::fs::read(dir.join("pics/a.jpg")).unwrap(), b"12345");
        // The next goes beside it, and leaves nothing behind when it's cut short.
        assert!(matches!(saved(&dir, b"123", 5), Stage::Failed(_)));
        assert_eq!(std::fs::read_dir(dir.join("pics (2)")).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(dir.join("pics")).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sizes_read_well() {
        assert_eq!(bytes(1), "1 byte");
        assert_eq!(bytes(1_200_000_000), "1.2 GB");
        assert_eq!(duration(80), "1 min 20 s");
    }
}
