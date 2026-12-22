//! What's copied on this phone and what others copy to it, and files sent from
//! it. Android shows apps the clipboard only while they're in front, so copies
//! here go to the computer being viewed, and a phone that's being viewed only
//! takes copies. Files are chosen by hand (`send`): phones rarely copy them.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use om_clip::transfers::{Place, Saver, Saving};
use om_clip::{Fetch, Local};
use om_proto::{ClipOffer, MAX_CLIP_TEXT};
use tokio::sync::watch;

use crate::phone::{self, Do};

/// How often to look for something newly copied.
const LOOK: Duration = Duration::from_millis(700);
/// How long to say that files were offered.
const SAID: Duration = Duration::from_secs(8);

/// The latest copy made here.
static COPIES: LazyLock<watch::Sender<Option<Arc<Local>>>> = LazyLock::new(|| watch::channel(None).0);
static SENDING: Mutex<Sending> = Mutex::new(Sending::No);

/// What's on the clipboard now was copied before anyone was being viewed.
static SKIP: AtomicBool = AtomicBool::new(true);

/// Another computer is opened: only what's copied from now on is for it.
pub fn begin() {
    SKIP.store(true, Ordering::Relaxed);
}

/// Files being sent by hand.
#[derive(Debug, Clone, PartialEq)]
pub enum Sending {
    No,
    /// They're being chosen, with the app out of sight.
    Choosing(Instant),
    /// Android is handing them over.
    Reading,
    /// This many are the other side's to take.
    Offered(usize, Instant),
    Failed(String, Instant),
}

pub fn sending() -> Sending {
    let mut s = SENDING.lock().unwrap();
    if let Sending::Offered(_, t) | Sending::Failed(_, t) = &*s {
        if t.elapsed() > SAID {
            *s = Sending::No;
        }
    }
    s.clone()
}

/// The app is only out of sight to choose files (up to a few minutes).
pub fn choosing() -> bool {
    matches!(sending(), Sending::Choosing(t) if t.elapsed() < Duration::from_secs(300))
}

/// Choose files to offer the other side.
pub fn send() {
    *SENDING.lock().unwrap() = Sending::Choosing(Instant::now());
    phone::call(Do::Pick);
}

/// From Android: 0 nothing was chosen, 1 they're being read, 2 here they are
/// (a path a line), 3 that didn't work.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn picked(stage: i32, what: &str) {
    let now = match stage {
        1 => Sending::Reading,
        2 => {
            let tops: Vec<PathBuf> = what.lines().map(PathBuf::from).collect();
            let (files, paths) = om_clip::list_files(&tops);
            let n = files.len();
            offer(ClipOffer { files, ..Default::default() }, None, paths);
            Sending::Offered(n, Instant::now())
        }
        3 => Sending::Failed(what.to_string(), Instant::now()),
        _ => Sending::No,
    };
    *SENDING.lock().unwrap() = now;
}

fn offer(offer: ClipOffer, image: Option<Vec<u8>>, paths: Vec<PathBuf>) {
    // Fetches name the copy they want: never the same number twice.
    let serial = om_host::clock_us();
    COPIES.send_replace(Some(Arc::new(Local { offer: ClipOffer { serial, ..offer }, image, paths })));
}

/// What's copied from now on.
pub fn copies() -> watch::Receiver<Option<Arc<Local>>> {
    COPIES.send_replace(None);
    COPIES.subscribe()
}

/// Nobody can fetch what was sent any more.
pub fn let_go() {
    std::thread::spawn(|| {
        let cache = phone::call(Do::Cache);
        if cache.is_empty() || choosing() || sending() == Sending::Reading {
            return;
        }
        for e in std::fs::read_dir(&cache).into_iter().flatten().flatten() {
            if e.file_name().to_string_lossy().starts_with("sent") {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    });
}

/// Look for new copies while `wanted`; ends with the future.
pub async fn look(wanted: impl Fn() -> bool) {
    loop {
        tokio::time::sleep(LOOK).await;
        if wanted() {
            let _ = tokio::task::spawn_blocking(|| copied(&phone::call(Do::Copied { skip: SKIP.swap(false, Ordering::Relaxed) }))).await;
        }
    }
}

fn copied(answer: &str) {
    match answer.split_once('\n') {
        Some(("text", text)) if !text.is_empty() && text.len() <= MAX_CLIP_TEXT => {
            offer(ClipOffer { text: Some(text.into()), ..Default::default() }, None, Vec::new());
        }
        Some(("image", path)) => match std::fs::read(path) {
            Ok(png) => offer(ClipOffer { image: Some(png.len() as u64), ..Default::default() }, Some(png), Vec::new()),
            Err(e) => tracing::warn!("the copied picture: {e}"),
        },
        _ => {}
    }
}

/// Put the other side's text or picture on this phone's clipboard. On a thread
/// of its own: a picture is fetched first.
pub fn put(o: ClipOffer, fetch: Arc<dyn Fetch>) {
    std::thread::spawn(move || {
        if let Some(text) = o.text.filter(|t| t.len() <= MAX_CLIP_TEXT) {
            phone::call(Do::Copy { text: &text, ours: false });
        } else if o.image.is_some() {
            if let Err(e) = picture(&*fetch, o.serial) {
                tracing::warn!("the picture copied there: {e:#}");
            }
        }
    });
}

fn picture(fetch: &dyn Fetch, serial: u64) -> Result<()> {
    let png = om_clip::fetch_image(fetch, serial)?;
    let cache = phone::call(Do::Cache);
    if cache.is_empty() {
        return Ok(());
    }
    let dir = Path::new(&cache).join("copied");
    std::fs::create_dir_all(&dir)?;
    // Only the latest is on the clipboard.
    for old in std::fs::read_dir(&dir)?.flatten() {
        let _ = std::fs::remove_file(old.path());
    }
    let path = dir.join(format!("{serial}.png"));
    std::fs::write(&path, png)?;
    phone::call(Do::CopyImage(&path.to_string_lossy()));
    Ok(())
}

pub fn can_save() -> bool {
    static CAN: LazyLock<bool> = LazyLock::new(|| !phone::call(Do::CanSave).is_empty());
    *CAN
}

/// The phone's Downloads, which only Android can put files in.
pub const DOWNLOADS: Saver = Saver {
    place: || Ok(Box::new(Downloads)),
    show: |_| {
        phone::call(Do::ShowDownloads);
    },
};

struct Downloads;

impl Place for Downloads {
    /// Android itself finds each file a free name.
    fn free(&self, name: &str) -> String {
        name.into()
    }

    /// Folders come with the files in them.
    fn folder(&self, _: &[&str]) -> Result<()> {
        Ok(())
    }

    fn create(&self, path: &[&str]) -> Result<Box<dyn Saving>> {
        let answer = phone::call(Do::Create(&path.join("/")));
        let (fd, name) = answer.split_once('\n').context("Android didn't make the file")?;
        Ok(Box::new(Download { file: Some(open(fd.parse()?)?), name: name.into() }))
    }

    fn at(&self, path: &[&str]) -> PathBuf {
        path.iter().fold(PathBuf::from("Downloads"), |p, part| p.join(part))
    }
}

#[cfg(unix)]
fn open(fd: i32) -> Result<std::fs::File> {
    use std::os::fd::FromRawFd;
    // SAFETY: Android opened it for us and let go of it (`detachFd`).
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

#[cfg(not(unix))]
fn open(_: i32) -> Result<std::fs::File> {
    anyhow::bail!("only on a phone")
}

struct Download {
    /// None once it's been kept.
    file: Option<std::fs::File>,
    name: String,
}

impl Write for Download {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.file.as_mut().map_or(Ok(0), |f| f.write(b))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.as_mut().map_or(Ok(()), |f| f.flush())
    }
}

impl Saving for Download {
    fn keep(mut self: Box<Self>) -> Result<()> {
        self.flush()?;
        self.file = None;
        anyhow::ensure!(!phone::call(Do::Keep(&self.name)).is_empty(), "Android didn't keep the file");
        Ok(())
    }
}

impl Drop for Download {
    fn drop(&mut self) {
        if self.file.take().is_some() {
            phone::call(Do::Discard(&self.name));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_copied_is_offered() {
        let mut c = copies();
        c.borrow_and_update();
        copied("");
        copied("text\n");
        assert!(!c.has_changed().unwrap());
        copied("text\nfirst\nsecond");
        let first = c.borrow_and_update().clone().unwrap();
        assert_eq!(first.offer.text.as_deref(), Some("first\nsecond"));

        let f = std::env::temp_dir().join(format!("om-picked-{}.txt", std::process::id()));
        std::fs::write(&f, b"12345").unwrap();
        picked(2, &f.to_string_lossy());
        let files = c.borrow_and_update().clone().unwrap();
        assert_eq!((files.offer.files.len(), files.offer.files[0].size), (1, 5));
        assert_ne!(files.offer.serial, first.offer.serial);
        assert!(matches!(sending(), Sending::Offered(1, _)));
        let _ = std::fs::remove_file(&f);
    }
}
