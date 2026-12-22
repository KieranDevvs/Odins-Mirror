//! Clipboard sharing between a host and its viewers.
//!
//! Each process (the app while sharing, each viewer window) runs one
//! [`Clipboard`]: a thread that notices copies on this computer and puts
//! what the other side copied on this computer's clipboard.
//!
//! - A copy here becomes a [`Local`]: its text, plus the image (PNG) and the
//!   list of files (folders included). Its [`ClipOffer`] goes to the other
//!   side over the control stream: text in full, the image and files only
//!   listed. They're fetched over the connection (one QUIC stream each, see
//!   `om_clip`, shared with the phone app) when wanted.
//! - Windows (`win`): the other side's offer goes on the clipboard as an OLE
//!   data object. The image is fetched when something pastes it; files are
//!   "virtual files", so pasting in Explorer streams them across with
//!   Explorer's own progress window.
//! - Linux and macOS (`portable`): text and images go on the clipboard
//!   (the image is fetched straight away: there's no paste-time fetching).
//! - Everywhere, offered files can also be saved from the app itself
//!   (`om_clip::transfers`), with its own progress.
//! - What we put on the clipboard isn't offered back to where it came from.
//!
//! Which way it goes is the host's choice ([`Policy`]); the host also
//! refuses fetches the policy doesn't allow.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub use om_clip::{serve, Fetch, Local, Policy, QuicFetch};
use om_clip::list_files;
use om_proto::ClipOffer;
use tokio::sync::watch;

/// RGBA pixels as PNG (the image format on the wire).
fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    use image::ImageEncoder;
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new_with_quality(&mut out, image::codecs::png::CompressionType::Fast, image::codecs::png::FilterType::Adaptive)
        .write_image(rgba, width, height, image::ExtendedColorType::Rgba8)
        .ok()?;
    Some(out)
}

/// PNG to (width, height, RGBA pixels).
fn decode_png(png: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let img = image::load_from_memory_with_format(png, image::ImageFormat::Png).ok()?.into_rgba8();
    Some((img.width(), img.height(), img.into_raw()))
}

mod folder;

#[cfg(windows)]
mod win;
#[cfg(windows)]
use win::Clipboard as System;

// Also built in Windows tests, so it's type-checked here.
#[cfg(any(not(windows), test))]
mod portable;
#[cfg(not(windows))]
use portable::Clipboard as System;

/// This computer's clipboard, or a test's stand-in.
pub struct Clipboard {
    to: To,
    /// The latest copy made here.
    pub local: watch::Receiver<Option<Arc<Local>>>,
}

enum To {
    System(Arc<System>),
    Folder(PathBuf),
}

impl Clipboard {
    pub fn start() -> Option<Arc<Self>> {
        if let Some(dir) = folder::chosen() {
            let local = folder::watch(&dir);
            return Some(Arc::new(Self { to: To::Folder(dir), local }));
        }
        let s = System::start()?;
        let local = s.local.clone();
        Some(Arc::new(Self { to: To::System(s), local }))
    }

    /// Put what `owner`'s side copied on it.
    pub fn set_remote(&self, owner: u64, offer: ClipOffer, fetch: Arc<dyn Fetch>) {
        match &self.to {
            To::System(s) => s.set_remote(owner, offer, fetch),
            To::Folder(dir) => folder::paste(dir, offer, fetch),
        }
    }

    /// `owner` went away: take its content off if it's still there.
    pub fn clear_remote(&self, owner: u64) {
        if let To::System(s) = &self.to {
            s.clear_remote(owner);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_round_trip() {
        let rgba: Vec<u8> = (0..4 * 3 * 2).map(|i| (i * 7) as u8).collect();
        let png = encode_png(3, 2, &rgba).unwrap();
        assert_eq!(decode_png(&png), Some((3, 2, rgba)));
    }
}
