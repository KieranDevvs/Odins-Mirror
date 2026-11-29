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
//!   [`serve`] and [`QuicFetch`]) when wanted.
//! - Windows (`win`): the other side's offer goes on the clipboard as an OLE
//!   data object. The image is fetched when something pastes it; files are
//!   "virtual files", so pasting in Explorer streams them across with
//!   Explorer's own progress window.
//! - Linux and macOS (`portable`): text and images go on the clipboard
//!   (the image is fetched straight away: there's no paste-time fetching).
//! - Everywhere, offered files can also be saved from the app itself
//!   (`crate::transfers`), with its own progress.
//! - What we put on the clipboard isn't offered back to where it came from.
//!
//! Which way it goes is the host's choice ([`Policy`]); the host also
//! refuses fetches the policy doesn't allow.

use std::collections::VecDeque;
use std::io::Read;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use om_net::quinn::{Connection, RecvStream, SendStream};
use om_proto::{ClipItem, ClipOffer, ClipReply, ClipRequest};
use tokio::sync::watch;

/// What was copied on this computer, for the other side to fetch from.
#[derive(Debug)]
pub struct Local {
    pub offer: ClipOffer,
    /// PNG bytes, if an image was copied.
    image: Option<Vec<u8>>,
    /// Where each of `offer.files` is on this computer (same order).
    paths: Vec<PathBuf>,
}

/// Which way the clipboard goes on one connection, from this side's view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Policy {
    /// Our copies go to the other side.
    pub send: bool,
    /// The other side's copies come here.
    pub receive: bool,
    /// Files too.
    pub files: bool,
}

impl Policy {
    /// What of `o` may be sent (None: nothing).
    pub fn outgoing(&self, o: &ClipOffer) -> Option<ClipOffer> {
        if !self.send {
            return None;
        }
        self.trim(o.clone())
    }

    /// What of an offer from the other side to put on our clipboard.
    pub fn incoming(&self, o: ClipOffer) -> Option<ClipOffer> {
        if !self.receive {
            return None;
        }
        self.trim(o)
    }

    fn trim(&self, mut o: ClipOffer) -> Option<ClipOffer> {
        if !self.files {
            o.files.clear();
        }
        (!o.is_empty()).then_some(o)
    }

    fn may_serve(&self, item: ClipItem) -> bool {
        self.send && (self.files || !matches!(item, ClipItem::File(_)))
    }
}

/// Fetches the other side's image or files when they're pasted. Blocking:
/// called on the clipboard thread.
pub trait Fetch: Send + Sync {
    /// The item's length and its bytes as they arrive.
    fn open(&self, serial: u64, item: ClipItem) -> Result<(u64, Box<dyn Read + Send>)>;
}

/// [`Fetch`] over the QUIC connection.
pub struct QuicFetch {
    pub conn: Connection,
    pub rt: tokio::runtime::Handle,
}

impl Fetch for QuicFetch {
    fn open(&self, serial: u64, item: ClipItem) -> Result<(u64, Box<dyn Read + Send>)> {
        let conn = self.conn.clone();
        let (len, recv) = self.rt.block_on(async move {
            tokio::time::timeout(Duration::from_secs(20), async move {
                let (mut send, mut recv) = conn.open_bi().await?;
                om_net::write_msg(&mut send, &ClipRequest { serial, item }).await?;
                send.finish()?;
                match om_net::read_msg::<ClipReply>(&mut recv).await?.context("no answer")? {
                    ClipReply::Ok { len } => anyhow::Ok((len, recv)),
                    ClipReply::Refused { reason } => bail!("{reason}"),
                }
            })
            .await
            .context("the other computer didn't answer")?
        })?;
        Ok((len, Box::new(BlockingRecv { rt: self.rt.clone(), recv, left: len })))
    }
}

/// A QUIC stream read from an ordinary thread.
struct BlockingRecv {
    rt: tokio::runtime::Handle,
    recv: RecvStream,
    left: u64,
}

impl Read for BlockingRecv {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.left == 0 || buf.is_empty() {
            return Ok(0);
        }
        let want = buf.len().min(self.left.min(1 << 20) as usize);
        let recv = &mut self.recv;
        let r = self.rt.block_on(async { tokio::time::timeout(Duration::from_secs(30), recv.read(&mut buf[..want])).await });
        match r {
            Ok(Ok(Some(n))) => {
                self.left -= n as u64;
                Ok(n)
            }
            Ok(Ok(None)) => Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "the transfer ended early")),
            Ok(Err(e)) => Err(std::io::Error::other(e)),
            Err(_) => Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "the transfer stalled")),
        }
    }
}

/// How many recent copies stay fetchable: copying something new mustn't
/// break a save of the previous copy that's still going.
const KEEP_COPIES: usize = 8;

/// Answer the other side's fetches (streams it opens) from what was copied
/// here recently, as far as `policy` allows. Runs until the connection closes.
pub async fn serve(conn: Connection, mut local: watch::Receiver<Option<Arc<Local>>>, policy: watch::Receiver<Policy>) {
    let recent: Arc<Mutex<VecDeque<Arc<Local>>>> = Arc::default();
    {
        let recent = recent.clone();
        let remember = move |l: &Option<Arc<Local>>| {
            if let Some(l) = l {
                let mut r = recent.lock().unwrap();
                if !r.iter().any(|x| x.offer.serial == l.offer.serial) {
                    r.push_front(l.clone());
                    r.truncate(KEEP_COPIES);
                }
            }
        };
        remember(&local.borrow_and_update().clone());
        let conn = conn.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = local.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        let l = local.borrow_and_update().clone();
                        remember(&l);
                    }
                    _ = conn.closed() => break,
                }
            }
        });
    }
    while let Ok((send, recv)) = conn.accept_bi().await {
        let (recent, policy) = (recent.clone(), *policy.borrow());
        tokio::spawn(async move {
            if let Err(e) = serve_one(send, recv, recent, policy).await {
                tracing::debug!("clipboard fetch: {e:#}");
            }
        });
    }
}

async fn serve_one(mut send: SendStream, mut recv: RecvStream, recent: Arc<Mutex<VecDeque<Arc<Local>>>>, policy: Policy) -> Result<()> {
    let req: ClipRequest = om_net::read_msg(&mut recv).await?.context("empty request")?;
    let refuse = |reason: &str| ClipReply::Refused { reason: reason.into() };
    let local = recent.lock().unwrap().iter().find(|l| l.offer.serial == req.serial).cloned();
    let reply = match (local, policy.may_serve(req.item)) {
        (_, false) => Err(refuse("the host doesn't share that")),
        (Some(l), true) => Ok(l),
        (None, true) => Err(refuse("that was copied too long ago")),
    };
    let l = match reply {
        Ok(l) => l,
        Err(r) => {
            om_net::write_msg(&mut send, &r).await?;
            send.finish()?;
            return Ok(());
        }
    };
    match req.item {
        ClipItem::Image => {
            let Some(bytes) = &l.image else {
                om_net::write_msg(&mut send, &refuse("no image was copied")).await?;
                send.finish()?;
                return Ok(());
            };
            om_net::write_msg(&mut send, &ClipReply::Ok { len: bytes.len() as u64 }).await?;
            send.write_all(bytes).await?;
        }
        ClipItem::File(i) => {
            let i = i as usize;
            let (Some(path), Some(entry)) = (l.paths.get(i), l.offer.files.get(i)) else {
                om_net::write_msg(&mut send, &refuse("no such file")).await?;
                send.finish()?;
                return Ok(());
            };
            if entry.dir {
                om_net::write_msg(&mut send, &refuse("that's a folder")).await?;
                send.finish()?;
                return Ok(());
            }
            let f = match tokio::fs::File::open(path).await {
                Ok(f) => f,
                Err(e) => {
                    om_net::write_msg(&mut send, &refuse(&format!("can't read {}: {e}", entry.path))).await?;
                    send.finish()?;
                    return Ok(());
                }
            };
            let len = f.metadata().await?.len();
            tracing::info!("clipboard: sending {} ({len} bytes)", entry.path);
            om_net::write_msg(&mut send, &ClipReply::Ok { len }).await?;
            use tokio::io::AsyncReadExt;
            let copied = tokio::io::copy(&mut f.take(len), &mut send).await?;
            if copied != len {
                bail!("{} shrank while sending", entry.path);
            }
        }
    }
    send.finish()?;
    Ok(())
}

/// Files and folders copied here, folders' contents included, as an offer's
/// list and where each is.
fn list_files(tops: &[PathBuf]) -> (Vec<om_proto::ClipFile>, Vec<PathBuf>) {
    /// As a Windows FILETIME (100 ns since 1601), what offers carry.
    fn modified(m: &std::fs::Metadata) -> u64 {
        let Ok(t) = m.modified() else { return 0 };
        match t.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => (d.as_nanos() / 100) as u64 + 116_444_736_000_000_000,
            Err(_) => 0,
        }
    }
    fn walk(path: &std::path::Path, rel: String, out: &mut (Vec<om_proto::ClipFile>, Vec<PathBuf>)) {
        if out.0.len() >= om_proto::MAX_CLIP_FILES {
            return;
        }
        let Ok(m) = std::fs::metadata(path) else { return };
        out.0.push(om_proto::ClipFile { path: rel.clone(), dir: m.is_dir(), size: if m.is_dir() { 0 } else { m.len() }, modified: modified(&m) });
        out.1.push(path.to_path_buf());
        if m.is_dir() {
            let Ok(rd) = std::fs::read_dir(path) else { return };
            let mut children: Vec<_> = rd.flatten().collect();
            children.sort_by_key(|e| e.file_name());
            for c in children {
                walk(&c.path(), format!("{rel}/{}", c.file_name().to_string_lossy()), out);
            }
        }
    }
    let mut out = (Vec::new(), Vec::new());
    for t in tops {
        let name = t.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if !name.is_empty() {
            walk(t, name, &mut out);
        }
    }
    out
}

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

#[cfg(windows)]
mod win;
#[cfg(windows)]
pub use win::Clipboard;

// Also built in Windows tests, so it's type-checked here.
#[cfg(any(not(windows), test))]
mod portable;
#[cfg(not(windows))]
pub use portable::Clipboard;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_trims_offers() {
        let offer = ClipOffer {
            serial: 1,
            text: None,
            image: None,
            files: vec![om_proto::ClipFile { path: "a.txt".into(), dir: false, size: 1, modified: 0 }],
        };
        let all = Policy { send: true, receive: true, files: true };
        assert!(all.outgoing(&offer).is_some());
        let no_files = Policy { files: false, ..all };
        assert!(no_files.outgoing(&offer).is_none(), "files only, files off: nothing to send");
        assert!(Policy { send: false, ..all }.outgoing(&offer).is_none());
        assert!(Policy { receive: false, ..all }.incoming(offer.clone()).is_none());
        assert!(no_files.may_serve(ClipItem::Image) && !no_files.may_serve(ClipItem::File(0)));
    }

    #[test]
    fn png_round_trip() {
        let rgba: Vec<u8> = (0..4 * 3 * 2).map(|i| (i * 7) as u8).collect();
        let png = encode_png(3, 2, &rgba).unwrap();
        assert_eq!(decode_png(&png), Some((3, 2, rgba)));
    }

    #[test]
    fn lists_folders_before_their_contents() {
        let root = std::env::temp_dir().join(format!("om-clip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("pics/sub")).unwrap();
        std::fs::write(root.join("pics/a.jpg"), b"12345").unwrap();
        std::fs::write(root.join("pics/sub/b.jpg"), b"1").unwrap();
        std::fs::write(root.join("note.txt"), b"hi").unwrap();
        let (files, paths) = list_files(&[root.join("pics"), root.join("note.txt")]);
        let names: Vec<_> = files.iter().map(|f| (f.path.as_str(), f.dir, f.size)).collect();
        assert_eq!(names, [("pics", true, 0), ("pics/a.jpg", false, 5), ("pics/sub", true, 0), ("pics/sub/b.jpg", false, 1), ("note.txt", false, 2)]);
        assert_eq!(paths.len(), files.len());
        let _ = std::fs::remove_dir_all(&root);
    }
}
