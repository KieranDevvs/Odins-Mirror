//! A stand-in clipboard for tests (`ODINS_MIRROR_TEST_CLIPBOARD=<folder>`), so
//! that they leave the real one alone. What's put in its `copy` folder has
//! been copied: `text.txt`, `image.png`, or else files. What the other side
//! copies appears in `paste` as `text.txt` and `image.png`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use om_clip::{fetch_image, list_files, Fetch, Local};
use om_proto::ClipOffer;
use tokio::sync::watch;

pub fn chosen() -> Option<PathBuf> {
    std::env::var_os("ODINS_MIRROR_TEST_CLIPBOARD").map(PathBuf::from)
}

pub fn watch(dir: &Path) -> watch::Receiver<Option<Arc<Local>>> {
    let from = dir.join("copy");
    let _ = std::fs::create_dir_all(&from);
    let (tx, rx) = watch::channel(None);
    std::thread::spawn(move || {
        let (mut serial, mut before) = (0, state(&from));
        while !tx.is_closed() {
            std::thread::sleep(Duration::from_millis(300));
            let now = state(&from);
            if now == before {
                continue;
            }
            before = now;
            serial += 1;
            let tops: Vec<PathBuf> = before.iter().map(|(p, _)| p.clone()).collect();
            let mut l = Local { offer: ClipOffer { serial, ..Default::default() }, image: None, paths: Vec::new() };
            match tops.as_slice() {
                [t] if t.ends_with("text.txt") => l.offer.text = std::fs::read_to_string(t).ok(),
                [i] if i.ends_with("image.png") => {
                    l.image = std::fs::read(i).ok();
                    l.offer.image = l.image.as_ref().map(|i| i.len() as u64);
                }
                _ => (l.offer.files, l.paths) = list_files(&tops),
            }
            tx.send_replace(Some(Arc::new(l)));
        }
    });
    rx
}

fn state(dir: &Path) -> Vec<(PathBuf, Option<SystemTime>)> {
    let all = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let mut all: Vec<_> = all.map(|e| (e.path(), e.metadata().and_then(|m| m.modified()).ok())).collect();
    all.sort();
    all
}

pub fn paste(dir: &Path, offer: ClipOffer, fetch: Arc<dyn Fetch>) {
    let to = dir.join("paste");
    std::thread::spawn(move || {
        let _ = std::fs::create_dir_all(&to);
        if let Some(text) = &offer.text {
            let _ = std::fs::write(to.join("text.txt"), text);
        }
        if offer.image.is_some() {
            match fetch_image(&*fetch, offer.serial) {
                Ok(png) => drop(std::fs::write(to.join("image.png"), png)),
                Err(e) => tracing::warn!("test clipboard: {e:#}"),
            }
        }
    });
}
