//! Saving files the other side copied, from the app itself.
//!
//! When the other computer copies files (and the clipboard settings allow
//! files), they're offered here as well as on the clipboard: a card in the
//! app window (host) or the viewer window says who copied what, with **Save
//! to Downloads**. Saving fetches each file over its own QUIC stream (the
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
use egui::RichText;
use om_proto::{ClipFile, ClipItem, ClipOffer};

use crate::clipboard::Fetch;
use crate::ui_theme::{self as t, BAD, GOOD, MUTED};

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
    total: u64,
    fetch: Arc<dyn Fetch>,
    stage: Mutex<Stage>,
    done: AtomicU64,
    cancel: AtomicBool,
    /// The file being saved now.
    current: Mutex<String>,
    started: Mutex<Option<Instant>>,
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
    fn names(&self) -> Vec<&str> {
        self.files.iter().filter(|f| !f.path.contains('/')).map(|f| f.path.as_str()).collect()
    }
}

/// Files offered by the other side(s), newest last.
pub struct Transfers {
    list: Mutex<Vec<Arc<Incoming>>>,
    next: AtomicU64,
    /// Wakes the window showing the cards.
    notify: Box<dyn Fn() + Send + Sync>,
}

impl Transfers {
    pub fn new(notify: impl Fn() + Send + Sync + 'static) -> Arc<Transfers> {
        Arc::new(Transfers { list: Mutex::new(Vec::new()), next: AtomicU64::new(1), notify: Box::new(notify) })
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
            let stage = match downloads_dir().and_then(|dir| save_all(&item, &dir, &*me.notify)) {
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

/// Save every file and folder of `item` under `dir`. Returns the first
/// thing saved.
fn save_all(item: &Incoming, dir: &Path, notify: &dyn Fn()) -> Result<PathBuf> {
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    // Each top-level name gets a free name in `dir` (never overwrite).
    let mut tops: HashMap<String, String> = HashMap::new();
    let mut first = None;
    let mut last_notify = Instant::now();
    for (i, f) in item.files.iter().enumerate() {
        if item.cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        let Some(parts) = safe_parts(&f.path) else {
            tracing::warn!("skipped an unsafe path from the other computer: {:?}", f.path);
            continue;
        };
        let top = tops.entry(parts[0].to_string()).or_insert_with(|| unique_name(dir, parts[0])).clone();
        let mut path = dir.join(&top);
        for p in &parts[1..] {
            path.push(p);
        }
        first.get_or_insert_with(|| path.clone());
        if f.dir {
            std::fs::create_dir_all(&path).with_context(|| format!("create {}", path.display()))?;
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        *item.current.lock().unwrap() = f.path.clone();
        let (len, mut r) = item.fetch.open(item.serial, ClipItem::File(i as u32)).with_context(|| format!("fetch {}", f.path))?;
        let partial = path.with_file_name(format!("{}.part", path.file_name().unwrap_or_default().to_string_lossy()));
        let result = (|| -> Result<()> {
            let mut out = std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(&partial)?);
            let mut buf = vec![0u8; 1 << 20];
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
            out.flush()?;
            Ok(())
        })();
        if let Err(e) = result {
            let _ = std::fs::remove_file(&partial);
            return Err(e.context(format!("save {}", f.path)));
        }
        std::fs::rename(&partial, &path).with_context(|| format!("save {}", path.display()))?;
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

/// The inside of an offer's card: what was copied, and Save / progress /
/// result. The caller draws the card around it ("Files from <name>").
pub fn show(ui: &mut egui::Ui, transfers: &Arc<Transfers>, item: &Incoming) {
    let id = item.id;
    match item.stage() {
        Stage::Offered => {
            ui.label(format!("{} copied {}.", item.from, item.summary()));
            let names = item.names();
            let mut list = names.iter().take(3).copied().collect::<Vec<_>>().join(", ");
            if names.len() > 3 {
                list.push_str(&format!(" and {} more", names.len() - 3));
            }
            ui.label(RichText::new(list).small().color(MUTED));
            ui.add_space(4.0);
            buttons(ui, |ui| {
                if t::button(ui, "Save to Downloads").clicked() {
                    transfers.save(id);
                }
                if t::button(ui, "Dismiss").clicked() {
                    transfers.dismiss(id);
                }
            });
        }
        Stage::Saving => {
            let done = item.done.load(Ordering::Relaxed);
            let frac = if item.total > 0 { done as f32 / item.total as f32 } else { 0.0 };
            t::progress(ui, frac, ui.available_width());
            let secs = item.started.lock().unwrap().map_or(0.0, |s| s.elapsed().as_secs_f64()).max(0.1);
            let rate = done as f64 / secs;
            let left = if rate > 1.0 { ((item.total.saturating_sub(done)) as f64 / rate) as u64 } else { 0 };
            ui.label(format!("{} of {} - {}/s - {} left", bytes(done), bytes(item.total), bytes(rate as u64), duration(left)));
            ui.label(RichText::new(item.current.lock().unwrap().clone()).small().color(MUTED));
            ui.add_space(4.0);
            buttons(ui, |ui| {
                if t::button(ui, "Cancel").clicked() {
                    transfers.cancel(id);
                }
            });
        }
        Stage::Done(path) => {
            ui.colored_label(GOOD, format!("Saved {} to {}", item.summary(), path.parent().unwrap_or(&path).display()));
            ui.add_space(4.0);
            buttons(ui, |ui| {
                if t::button(ui, "Dismiss").clicked() {
                    transfers.dismiss(id);
                }
                if t::button(ui, "Show in folder").clicked() {
                    show_in_folder(&path);
                }
            });
        }
        Stage::Failed(e) => {
            ui.colored_label(BAD, format!("Couldn't save: {e}"));
            ui.add_space(4.0);
            buttons(ui, |ui| {
                if t::button(ui, "Dismiss").clicked() {
                    transfers.dismiss(id);
                }
                if t::button(ui, "Try again").clicked() {
                    transfers.save(id);
                }
            });
        }
        Stage::Cancelled => {
            ui.label(RichText::new("Cancelled. Files already saved are kept.").color(MUTED));
            ui.add_space(4.0);
            buttons(ui, |ui| {
                if t::button(ui, "Dismiss").clicked() {
                    transfers.dismiss(id);
                }
                if t::button(ui, "Save again").clicked() {
                    transfers.save(id);
                }
            });
        }
    }
}

/// A framed window in a corner of the viewer, over the stream: what the
/// host copied, with Save. Its close button dismisses everything that isn't
/// being saved.
pub fn corner(ctx: &egui::Context, transfers: &Arc<Transfers>, logo: Option<egui::TextureId>) {
    let items = transfers.list();
    if items.is_empty() {
        return;
    }
    let title = match items.as_slice() {
        [one] => format!("Files from {}", one.from),
        many => format!("{} file transfers", many.len()),
    };
    egui::Area::new(egui::Id::unique("odins-mirror-transfers"))
        .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -16.0))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            ui.set_width(400.0);
            let (_, actions) = t::form(ui, &title, logo, t::Controls::CloseOnly, false, |ui| {
                for (n, item) in items.iter().enumerate() {
                    if n > 0 {
                        ui.add_space(6.0);
                        t::separator(ui);
                        ui.add_space(6.0);
                    }
                    if items.len() > 1 {
                        ui.label(RichText::new(format!("From {}", item.from)).strong());
                    }
                    show(ui, transfers, item);
                }
            });
            if actions.close {
                for item in &items {
                    transfers.dismiss(item.id);
                }
            }
        });
}

/// A row of buttons on the right, primary added first (furthest right). One
/// row high: `t::dialog_buttons` fills the height it's given, fine at the
/// bottom of a dialog but not inside a card.
fn buttons(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), 24.0), egui::Layout::right_to_left(egui::Align::Center), add);
}

/// "1 min 20 s"
fn duration(secs: u64) -> String {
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

    #[test]
    fn sizes_read_well() {
        assert_eq!(bytes(1), "1 byte");
        assert_eq!(bytes(1_200_000_000), "1.2 GB");
        assert_eq!(duration(80), "1 min 20 s");
    }
}
