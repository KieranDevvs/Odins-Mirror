//! Linux and macOS: the clipboard through `arboard` (X11, Wayland with the
//! data-control protocol, macOS pasteboard).
//!
//! There's no portable "something was copied" notification, so the clipboard
//! is checked twice a second. Text and images from the other side go on the
//! clipboard (the image is fetched first: there's no paste-time fetching
//! here). Files from the other side aren't put on the clipboard: they're
//! saved from the app (`crate::transfers`). Files copied here (in the file
//! manager) are offered like on Windows.
//!
//! Also compiled into Windows test builds, so it's type-checked there.

// In Windows test builds it's only compiled, not used.
#![cfg_attr(windows, allow(dead_code))]

use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::mpsc;

use super::*;

/// How often the clipboard is checked for copies.
const POLL: Duration = Duration::from_millis(500);
/// Largest image fetched (it's fetched as soon as it's offered).
const MAX_IMAGE: u64 = 256 << 20;

enum Cmd {
    SetRemote { owner: u64, offer: ClipOffer, fetch: Arc<dyn Fetch> },
    ClearRemote { owner: u64 },
}

/// The clipboard thread (see the module docs).
pub struct Clipboard {
    tx: Mutex<mpsc::Sender<Cmd>>,
    /// The latest copy made on this computer.
    pub local: watch::Receiver<Option<Arc<Local>>>,
}

impl Clipboard {
    pub fn start() -> Option<Arc<Clipboard>> {
        let cb = match arboard::Clipboard::new() {
            Ok(cb) => cb,
            Err(e) => {
                tracing::warn!("clipboard unavailable: {e}");
                return None;
            }
        };
        let (tx, rx) = mpsc::channel();
        let (local_tx, local) = watch::channel(None);
        std::thread::Builder::new().name("om-clipboard".into()).spawn(move || run(cb, rx, local_tx)).ok()?;
        Some(Arc::new(Clipboard { tx: Mutex::new(tx), local }))
    }

    /// Put what the other side (`owner`: a connection) copied on this
    /// computer's clipboard (its text or image; files are saved from the app).
    pub fn set_remote(&self, owner: u64, offer: ClipOffer, fetch: Arc<dyn Fetch>) {
        let _ = self.tx.lock().unwrap().send(Cmd::SetRemote { owner, offer, fetch });
    }

    /// `owner` went away: take its content off the clipboard if it's still there.
    pub fn clear_remote(&self, owner: u64) {
        let _ = self.tx.lock().unwrap().send(Cmd::ClearRemote { owner });
    }
}

/// What's on the clipboard now.
struct Snapshot {
    text: Option<String>,
    image: Option<arboard::ImageData<'static>>,
    files: Vec<PathBuf>,
}

impl Snapshot {
    fn read(cb: &mut arboard::Clipboard) -> Snapshot {
        let files = cb.get().file_list().unwrap_or_default();
        // A file copy usually also has the paths as text: the files are the copy.
        let (text, image) = if files.is_empty() {
            (cb.get_text().ok().filter(|t| !t.is_empty()), cb.get_image().ok())
        } else {
            (None, None)
        };
        Snapshot { text, image, files }
    }

    fn is_empty(&self) -> bool {
        self.text.is_none() && self.image.is_none() && self.files.is_empty()
    }

    /// Cheap to compare: tells copies apart.
    fn fingerprint(&self) -> u64 {
        let mut h = DefaultHasher::new();
        self.text.hash(&mut h);
        if let Some(i) = &self.image {
            (i.width, i.height).hash(&mut h);
            i.bytes.hash(&mut h);
        }
        self.files.hash(&mut h);
        h.finish()
    }
}

fn fetch_image(fetch: &dyn Fetch, serial: u64) -> Result<Vec<u8>> {
    let (len, mut r) = fetch.open(serial, ClipItem::Image)?;
    if len > MAX_IMAGE {
        bail!("the image is too big ({len} bytes)");
    }
    let mut png = Vec::with_capacity(len as usize);
    r.read_to_end(&mut png)?;
    Ok(png)
}

/// Put the other side's text or image here. Returns whether anything was set.
fn set_remote(cb: &mut arboard::Clipboard, offer: &ClipOffer, fetch: &dyn Fetch) -> bool {
    if let Some(text) = &offer.text {
        return cb.set_text(text.clone()).map_err(|e| tracing::warn!("clipboard: can't set text: {e}")).is_ok();
    }
    if offer.image.is_some() {
        let img = fetch_image(fetch, offer.serial).and_then(|png| decode_png(&png).context("not a PNG"));
        return match img {
            Ok((width, height, rgba)) => cb
                .set_image(arboard::ImageData { width: width as usize, height: height as usize, bytes: Cow::Owned(rgba) })
                .map_err(|e| tracing::warn!("clipboard: can't set the image: {e}"))
                .is_ok(),
            Err(e) => {
                tracing::warn!("clipboard: fetch the image: {e:#}");
                false
            }
        };
    }
    false
}

fn run(mut cb: arboard::Clipboard, rx: mpsc::Receiver<Cmd>, local: watch::Sender<Option<Arc<Local>>>) {
    let mut seed = [0u8; 8];
    let _ = getrandom::fill(&mut seed);
    let mut serial = u64::from_le_bytes(seed) >> 16;
    // Whatever's there already was copied before we started: not offered.
    let mut last_seen = Snapshot::read(&mut cb).fingerprint();
    // What we put there for the other side (not offered back), and whose it is.
    let mut ours: Option<(u64, u64)> = None;
    loop {
        match rx.recv_timeout(POLL) {
            Ok(Cmd::SetRemote { owner, offer, fetch }) => {
                if set_remote(&mut cb, &offer, &*fetch) {
                    last_seen = Snapshot::read(&mut cb).fingerprint();
                    ours = Some((owner, last_seen));
                }
            }
            Ok(Cmd::ClearRemote { owner }) => {
                if let Some((o, fp)) = ours {
                    if o == owner {
                        if Snapshot::read(&mut cb).fingerprint() == fp {
                            let _ = cb.clear();
                        }
                        ours = None;
                        last_seen = Snapshot::read(&mut cb).fingerprint();
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        let snap = Snapshot::read(&mut cb);
        let fp = snap.fingerprint();
        if fp == last_seen {
            continue;
        }
        last_seen = fp;
        if snap.is_empty() || ours.is_some_and(|(_, f)| f == fp) {
            continue;
        }
        serial += 1;
        let local = local.clone();
        let serial_now = serial;
        std::thread::spawn(move || {
            let image = snap.image.and_then(|i| encode_png(i.width as u32, i.height as u32, &i.bytes));
            let text = snap.text.filter(|t| t.len() <= om_proto::MAX_CLIP_TEXT);
            let (files, paths) = list_files(&snap.files);
            let offer = ClipOffer { serial: serial_now, text, image: image.as_ref().map(|b| b.len() as u64), files };
            tracing::debug!(
                "clipboard: copied here: text {}, image {}, {} files",
                offer.text.as_ref().map_or(0, |t| t.len()),
                offer.image.unwrap_or(0),
                offer.files.len()
            );
            local.send_replace(Some(Arc::new(Local { offer, image, paths })));
        });
    }
}
