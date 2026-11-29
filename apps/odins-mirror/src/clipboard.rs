//! Clipboard sharing between a host and its viewers.
//!
//! Each process (the app while sharing, each viewer window) runs one
//! [`Clipboard`]: a thread that notices copies on this computer and puts
//! what the other side copied on this computer's clipboard.
//!
//! - A copy here becomes a [`Local`]: its text, plus the image and the list
//!   of files (folders included). Its [`ClipOffer`] goes to the other side
//!   over the control stream: text in full, the image and files only listed.
//! - The other side's offer goes on the clipboard as an OLE data object
//!   (Windows). Text is there at once. The image and files are fetched over
//!   the connection (one QUIC stream each, see [`serve`] and [`QuicFetch`])
//!   only when something pastes them. Files are "virtual files", so pasting
//!   in Explorer streams them across with Explorer's own progress window.
//! - Content we put on the clipboard carries a marker format, so it isn't
//!   offered back to where it came from.
//!
//! Which way it goes is the host's choice ([`Policy`]); the host also
//! refuses fetches the policy doesn't allow. Other systems: not yet.

use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use om_net::quinn::{Connection, RecvStream, SendStream};
use om_proto::{ClipItem, ClipOffer, ClipReply, ClipRequest};
use tokio::sync::watch;

/// What was copied on this computer, for the other side to fetch from.
#[derive(Debug)]
pub struct Local {
    pub offer: ClipOffer,
    /// DIB bytes, if an image was copied.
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

/// Answer the other side's fetches (streams it opens) from what was copied
/// here, as far as `policy` allows. Runs until the connection closes.
pub async fn serve(conn: Connection, local: watch::Receiver<Option<Arc<Local>>>, policy: watch::Receiver<Policy>) {
    while let Ok((send, recv)) = conn.accept_bi().await {
        let (local, policy) = (local.borrow().clone(), *policy.borrow());
        tokio::spawn(async move {
            if let Err(e) = serve_one(send, recv, local, policy).await {
                tracing::debug!("clipboard fetch: {e:#}");
            }
        });
    }
}

async fn serve_one(mut send: SendStream, mut recv: RecvStream, local: Option<Arc<Local>>, policy: Policy) -> Result<()> {
    let req: ClipRequest = om_net::read_msg(&mut recv).await?.context("empty request")?;
    let refuse = |reason: &str| ClipReply::Refused { reason: reason.into() };
    let reply = match (&local, policy.may_serve(req.item)) {
        (_, false) => Err(refuse("the host doesn't share that")),
        (Some(l), true) if l.offer.serial == req.serial => Ok(l.clone()),
        _ => Err(refuse("something else was copied since")),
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
    fn modified(m: &std::fs::Metadata) -> u64 {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            m.last_write_time()
        }
        #[cfg(not(windows))]
        {
            let _ = m;
            0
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

#[cfg(not(windows))]
pub use stub::Clipboard;

#[cfg(not(windows))]
mod stub {
    use super::*;

    /// Not on this system yet.
    pub struct Clipboard {
        pub local: watch::Receiver<Option<Arc<Local>>>,
    }

    impl Clipboard {
        pub fn start() -> Option<Arc<Clipboard>> {
            let _ = list_files;
            None
        }
        pub fn set_remote(&self, _owner: u64, _offer: ClipOffer, _fetch: Arc<dyn Fetch>) {}
        pub fn clear_remote(&self, _owner: u64) {}
    }
}

#[cfg(windows)]
pub use win::Clipboard;

#[cfg(windows)]
mod win {
    use std::cell::RefCell;
    use std::mem::ManuallyDrop;
    use std::sync::{mpsc, Mutex};

    use windows::core::{implement, w, Ref, BOOL, HRESULT, PCWSTR};
    use windows::Win32::Foundation::{
        DATA_S_SAMEFORMATETC, DV_E_FORMATETC, E_FAIL, E_NOTIMPL, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, OLE_E_ADVISENOTSUPPORTED, S_FALSE, S_OK,
        STG_E_ACCESSDENIED, STG_E_INVALIDFUNCTION, WPARAM,
    };
    use windows::Win32::System::Com::{
        IAdviseSink, IDataObject, IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, ISequentialStream_Impl, IStream, IStream_Impl, DATADIR_GET,
        DVASPECT_CONTENT, FORMATETC, LOCKTYPE, STATFLAG, STATSTG, STGC, STGMEDIUM, STGMEDIUM_0, STGTY_STREAM, STREAM_SEEK, STREAM_SEEK_CUR,
        STREAM_SEEK_END, STREAM_SEEK_SET, TYMED_HGLOBAL, TYMED_ISTREAM,
    };
    use windows::Win32::System::DataExchange::{
        AddClipboardFormatListener, CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::System::Ole::{OleInitialize, OleIsCurrentClipboard, OleSetClipboard, ReleaseStgMedium, CF_DIB, CF_HDROP, CF_UNICODETEXT, DROPEFFECT_COPY};
    use windows::Win32::UI::Shell::{
        DragQueryFileW, SHCreateStdEnumFmtEtc, CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, CFSTR_PREFERREDDROPEFFECT, FD_ATTRIBUTES, FD_FILESIZE,
        FD_PROGRESSUI, FD_UNICODE, FD_WRITESTIME, FILEDESCRIPTORW, HDROP,
    };
    use windows::Win32::UI::WindowsAndMessaging::*;

    use super::*;

    const WM_CMD: u32 = WM_APP + 1;
    /// Largest image handed over (in memory).
    const MAX_IN_MEMORY: u64 = 256 << 20;

    enum Cmd {
        SetRemote { owner: u64, offer: ClipOffer, fetch: Arc<dyn Fetch> },
        ClearRemote { owner: u64 },
    }

    /// The clipboard thread (see the module docs).
    pub struct Clipboard {
        tx: Mutex<mpsc::Sender<Cmd>>,
        hwnd: isize,
        /// The latest copy made on this computer.
        pub local: watch::Receiver<Option<Arc<Local>>>,
    }

    impl Clipboard {
        pub fn start() -> Option<Arc<Clipboard>> {
            let (tx, rx) = mpsc::channel();
            let (local_tx, local) = watch::channel(None);
            let (hwnd_tx, hwnd_rx) = mpsc::channel();
            std::thread::Builder::new()
                .name("om-clipboard".into())
                .spawn(move || unsafe { run(rx, local_tx, hwnd_tx) })
                .ok()?;
            let hwnd = hwnd_rx.recv().ok()??;
            Some(Arc::new(Clipboard { tx: Mutex::new(tx), hwnd, local }))
        }

        fn send(&self, c: Cmd) {
            let _ = self.tx.lock().unwrap().send(c);
            unsafe {
                let _ = PostMessageW(Some(HWND(self.hwnd as *mut _)), WM_CMD, WPARAM(0), LPARAM(0));
            }
        }

        /// Put what the other side (`owner`: a connection) copied on this
        /// computer's clipboard.
        pub fn set_remote(&self, owner: u64, offer: ClipOffer, fetch: Arc<dyn Fetch>) {
            self.send(Cmd::SetRemote { owner, offer, fetch });
        }

        /// `owner` went away: take its content off the clipboard if it's still there.
        pub fn clear_remote(&self, owner: u64) {
            self.send(Cmd::ClearRemote { owner });
        }
    }

    struct Formats {
        /// Marks content we put there.
        marker: u16,
        descriptor: u16,
        contents: u16,
        effect: u16,
    }

    struct State {
        rx: mpsc::Receiver<Cmd>,
        local: Arc<watch::Sender<Option<Arc<Local>>>>,
        cf: Arc<Formats>,
        current: Option<(u64, IDataObject)>,
        serial: u64,
        /// Tries at reading a copy while another program has the clipboard open.
        retries: u32,
    }

    const RETRY_TIMER: usize = 1;

    thread_local! {
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    }

    fn cf(name: PCWSTR) -> u16 {
        unsafe { RegisterClipboardFormatW(name) as u16 }
    }

    unsafe fn run(rx: mpsc::Receiver<Cmd>, local: watch::Sender<Option<Arc<Local>>>, hwnd_tx: mpsc::Sender<Option<isize>>) {
        if let Err(e) = OleInitialize(None) {
            tracing::warn!("clipboard: OLE: {e}");
            let _ = hwnd_tx.send(None);
            return;
        }
        let instance = GetModuleHandleW(None).unwrap_or_default();
        let class = w!("OdinsMirrorClipboard");
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: instance.into(), lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc);
        let hwnd = match CreateWindowExW(WINDOW_EX_STYLE(0), class, w!(""), WINDOW_STYLE(0), 0, 0, 0, 0, Some(HWND_MESSAGE), None, Some(instance.into()), None) {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!("clipboard: window: {e}");
                let _ = hwnd_tx.send(None);
                return;
            }
        };
        let formats = Formats {
            marker: cf(w!("Odin's Mirror remote clipboard")),
            descriptor: cf(CFSTR_FILEDESCRIPTORW),
            contents: cf(CFSTR_FILECONTENTS),
            effect: cf(CFSTR_PREFERREDDROPEFFECT),
        };
        let mut seed = [0u8; 8];
        let _ = getrandom::fill(&mut seed);
        STATE.with_borrow_mut(|s| {
            *s = Some(State { rx, local: Arc::new(local), cf: Arc::new(formats), current: None, serial: u64::from_le_bytes(seed) >> 16, retries: 0 })
        });
        if let Err(e) = AddClipboardFormatListener(hwnd) {
            tracing::warn!("clipboard: can't watch for copies: {e}");
        }
        let _ = hwnd_tx.send(Some(hwnd.0 as isize));
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_CLIPBOARDUPDATE => {
                // Read it a moment later: the program that copied may still
                // be working with the clipboard, and quick changes coalesce.
                STATE.with_borrow_mut(|s| {
                    if let Some(s) = s {
                        s.retries = 0;
                    }
                });
                SetTimer(Some(hwnd), RETRY_TIMER, 100, None);
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == RETRY_TIMER => {
                let _ = KillTimer(Some(hwnd), RETRY_TIMER);
                on_copy(hwnd);
                LRESULT(0)
            }
            WM_CMD => {
                on_commands();
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    // ------------------------------------------------------------ copies here

    /// Something was copied on this computer: read it, then list any files
    /// on a worker thread (a big folder takes a while) and publish it.
    unsafe fn on_copy(hwnd: HWND) {
        let Some((cf, local, serial)) = STATE.with_borrow_mut(|s| {
            s.as_mut().map(|s| {
                s.serial += 1;
                (s.cf.clone(), s.local.clone(), s.serial)
            })
        }) else {
            return;
        };
        // Ours (from the other side): don't send it back.
        if IsClipboardFormatAvailable(cf.marker as u32).is_ok() {
            return;
        }
        let Some((text, image, tops)) = read_clipboard(hwnd) else {
            // Another program has it open: try again shortly (for ~5 s).
            let again = STATE.with_borrow_mut(|s| {
                s.as_mut().is_some_and(|s| {
                    s.retries += 1;
                    s.retries <= 25
                })
            });
            if again {
                SetTimer(Some(hwnd), RETRY_TIMER, 200, None);
            } else {
                tracing::debug!("clipboard: still busy; skipped a copy");
            }
            return;
        };
        if text.is_none() && image.is_none() && tops.is_empty() {
            return;
        }
        std::thread::spawn(move || {
            let (files, paths) = list_files(&tops);
            let offer = ClipOffer { serial, text, image: image.as_ref().map(|b| b.len() as u64), files };
            tracing::debug!(
                "clipboard: copied here: text {}, image {}, {} files",
                offer.text.as_ref().map_or(0, |t| t.len()),
                offer.image.unwrap_or(0),
                offer.files.len()
            );
            local.send_replace(Some(Arc::new(Local { offer, image, paths })));
        });
    }

    unsafe fn global_bytes(h: HANDLE) -> Option<Vec<u8>> {
        let g = HGLOBAL(h.0);
        let size = GlobalSize(g);
        let p = GlobalLock(g) as *const u8;
        if p.is_null() {
            return None;
        }
        let v = std::slice::from_raw_parts(p, size).to_vec();
        let _ = GlobalUnlock(g);
        Some(v)
    }

    type Copied = (Option<String>, Option<Vec<u8>>, Vec<PathBuf>);

    unsafe fn read_clipboard(hwnd: HWND) -> Option<Copied> {
        // Another program may have it open for a moment.
        let mut opened = false;
        for _ in 0..5 {
            if OpenClipboard(Some(hwnd)).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if !opened {
            return None;
        }
        let text = GetClipboardData(CF_UNICODETEXT.0 as u32).ok().and_then(|h| global_bytes(h)).map(|b| {
            let units: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&u| u != 0).collect();
            String::from_utf16_lossy(&units)
        });
        let text = text.filter(|t| !t.is_empty() && t.len() <= om_proto::MAX_CLIP_TEXT);
        let image = GetClipboardData(CF_DIB.0 as u32).ok().and_then(|h| global_bytes(h)).filter(|b| !b.is_empty());
        let mut tops = Vec::new();
        if let Ok(h) = GetClipboardData(CF_HDROP.0 as u32) {
            let drop = HDROP(h.0);
            let n = DragQueryFileW(drop, u32::MAX, None);
            for i in 0..n {
                let len = DragQueryFileW(drop, i, None) as usize;
                let mut buf = vec![0u16; len + 1];
                let got = DragQueryFileW(drop, i, Some(&mut buf)) as usize;
                tops.push(PathBuf::from(String::from_utf16_lossy(&buf[..got])));
            }
        }
        let _ = CloseClipboard();
        Some((text, image, tops))
    }

    // ------------------------------------------------------------ the other side's copies

    unsafe fn on_commands() {
        loop {
            let Some((cmd, cf, current)) = STATE.with_borrow_mut(|s| {
                let s = s.as_mut()?;
                let cmd = s.rx.try_recv().ok()?;
                Some((cmd, s.cf.clone(), s.current.clone()))
            }) else {
                return;
            };
            match cmd {
                Cmd::SetRemote { owner, offer, fetch } => {
                    tracing::debug!("clipboard: from the other side: {} files, image {:?}", offer.files.len(), offer.image);
                    let obj: IDataObject = Remote::new(offer, fetch, cf).into();
                    if set_clipboard(Some(&obj)) {
                        STATE.with_borrow_mut(|s| {
                            if let Some(s) = s {
                                s.current = Some((owner, obj));
                            }
                        });
                    }
                }
                Cmd::ClearRemote { owner } => {
                    if let Some((o, obj)) = current {
                        if o == owner {
                            if OleIsCurrentClipboard(&obj).is_ok() {
                                set_clipboard(None);
                            }
                            STATE.with_borrow_mut(|s| {
                                if let Some(s) = s {
                                    s.current = None;
                                }
                            });
                        }
                    }
                }
            }
        }
    }

    unsafe fn set_clipboard(obj: Option<&IDataObject>) -> bool {
        let mut last = None;
        for _ in 0..10 {
            match OleSetClipboard(obj) {
                Ok(()) => return true,
                Err(e) => last = Some(e),
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        tracing::warn!("clipboard: can't set it: {last:?}");
        false
    }

    /// For logs: a clipboard format's name.
    fn format_name(cf: u16) -> String {
        let mut buf = [0u16; 128];
        let n = unsafe { windows::Win32::System::DataExchange::GetClipboardFormatNameW(cf as u32, &mut buf) };
        if n > 0 {
            String::from_utf16_lossy(&buf[..n as usize])
        } else {
            format!("#{cf}")
        }
    }

    fn fmt(cf: u16, tymed: i32) -> FORMATETC {
        FORMATETC { cfFormat: cf, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: tymed as u32 }
    }

    unsafe fn hglobal(bytes: &[u8]) -> windows::core::Result<STGMEDIUM> {
        let g = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))?;
        let p = GlobalLock(g) as *mut u8;
        if p.is_null() {
            return Err(E_FAIL.into());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        let _ = GlobalUnlock(g);
        Ok(STGMEDIUM { tymed: TYMED_HGLOBAL.0 as u32, u: STGMEDIUM_0 { hGlobal: g }, pUnkForRelease: ManuallyDrop::new(None) })
    }

    /// The other side's copy, as Windows programs see it.
    #[implement(IDataObject)]
    struct Remote {
        offer: ClipOffer,
        fetch: Arc<dyn Fetch>,
        cf: Arc<Formats>,
        formats: Vec<FORMATETC>,
        /// Descriptor index -> `offer.files` index (paths too long for
        /// Windows' 260-character descriptors are left out).
        listed: Vec<usize>,
        image: Mutex<Option<Vec<u8>>>,
    }

    impl Remote {
        fn new(offer: ClipOffer, fetch: Arc<dyn Fetch>, cf: Arc<Formats>) -> Self {
            let mut formats = vec![fmt(cf.marker, TYMED_HGLOBAL.0)];
            if offer.text.is_some() {
                formats.push(fmt(CF_UNICODETEXT.0, TYMED_HGLOBAL.0));
            }
            if offer.image.is_some() {
                formats.push(fmt(CF_DIB.0, TYMED_HGLOBAL.0));
            }
            let listed: Vec<usize> = offer.files.iter().enumerate().filter(|(_, f)| f.path.encode_utf16().count() < 260).map(|(i, _)| i).collect();
            if !listed.is_empty() {
                formats.push(fmt(cf.descriptor, TYMED_HGLOBAL.0));
                // One entry per file: when another program asks, OLE only
                // passes on requests that match a listed format exactly,
                // lindex (which file) included. Streams only, so it isn't
                // also put on the Win32 clipboard, which has no lindex.
                for (lindex, &i) in listed.iter().enumerate() {
                    if !offer.files[i].dir {
                        formats.push(FORMATETC { lindex: lindex as i32, ..fmt(cf.contents, TYMED_ISTREAM.0) });
                    }
                }
                formats.push(fmt(cf.effect, TYMED_HGLOBAL.0));
            }
            Remote { offer, fetch, cf, formats, listed, image: Mutex::new(None) }
        }

        fn supports(&self, f: &FORMATETC) -> bool {
            self.formats.iter().any(|o| o.cfFormat == f.cfFormat && o.tymed & f.tymed != 0 && (o.cfFormat != self.cf.contents || o.lindex == f.lindex))
        }

        fn descriptors(&self) -> Vec<u8> {
            let mut out = (self.listed.len() as u32).to_le_bytes().to_vec();
            for &i in &self.listed {
                let f = &self.offer.files[i];
                let mut d = FILEDESCRIPTORW {
                    dwFlags: (FD_ATTRIBUTES.0 | FD_FILESIZE.0 | FD_PROGRESSUI.0 | FD_UNICODE.0 | if f.modified != 0 { FD_WRITESTIME.0 } else { 0 }) as u32,
                    dwFileAttributes: if f.dir { 0x10 } else { 0x80 }, // DIRECTORY / NORMAL
                    nFileSizeHigh: (f.size >> 32) as u32,
                    nFileSizeLow: f.size as u32,
                    ..Default::default()
                };
                d.ftLastWriteTime.dwLowDateTime = f.modified as u32;
                d.ftLastWriteTime.dwHighDateTime = (f.modified >> 32) as u32;
                for (j, u) in f.path.replace('/', "\\").encode_utf16().take(259).enumerate() {
                    d.cFileName[j] = u;
                }
                let bytes = unsafe { std::slice::from_raw_parts(&d as *const _ as *const u8, std::mem::size_of::<FILEDESCRIPTORW>()) };
                out.extend_from_slice(bytes);
            }
            out
        }

        fn read_all(&self, item: ClipItem, cap: u64) -> windows::core::Result<Vec<u8>> {
            let (len, mut r) = self.fetch.open(self.offer.serial, item).map_err(|e| {
                tracing::warn!("clipboard: fetch: {e:#}");
                windows::core::Error::from(E_FAIL)
            })?;
            if len > cap {
                return Err(E_FAIL.into());
            }
            let mut v = Vec::with_capacity(len as usize);
            r.read_to_end(&mut v).map_err(|e| {
                tracing::warn!("clipboard: fetch: {e}");
                windows::core::Error::from(E_FAIL)
            })?;
            Ok(v)
        }
    }


    impl Remote {
        fn get_data(&self, f: &FORMATETC) -> windows::core::Result<STGMEDIUM> {
            if !self.supports(f) {
                return Err(DV_E_FORMATETC.into());
            }
            unsafe {
                if f.cfFormat == self.cf.marker {
                    hglobal(&1u32.to_le_bytes())
                } else if f.cfFormat == CF_UNICODETEXT.0 {
                    let text = self.offer.text.as_deref().unwrap_or("");
                    let bytes: Vec<u8> = text.encode_utf16().chain(Some(0)).flat_map(|u| u.to_le_bytes()).collect();
                    hglobal(&bytes)
                } else if f.cfFormat == CF_DIB.0 {
                    let mut cached = self.image.lock().unwrap();
                    if cached.is_none() {
                        *cached = Some(self.read_all(ClipItem::Image, MAX_IN_MEMORY)?);
                    }
                    hglobal(cached.as_ref().unwrap())
                } else if f.cfFormat == self.cf.descriptor {
                    hglobal(&self.descriptors())
                } else if f.cfFormat == self.cf.effect {
                    hglobal(&DROPEFFECT_COPY.0.to_le_bytes())
                } else if f.cfFormat == self.cf.contents {
                    let Some(&i) = usize::try_from(f.lindex).ok().and_then(|l| self.listed.get(l)) else {
                        return Err(DV_E_FORMATETC.into());
                    };
                    let file = &self.offer.files[i];
                    if file.dir {
                        return Err(DV_E_FORMATETC.into());
                    }
                    // A stream (`supports` checked it was asked for): read
                    // as it arrives, with the paster's progress window.
                    let (len, r) = self.fetch.open(self.offer.serial, ClipItem::File(i as u32)).map_err(|e| {
                        tracing::warn!("clipboard: fetch {}: {e:#}", file.path);
                        windows::core::Error::from(E_FAIL)
                    })?;
                    tracing::info!("clipboard: receiving {} ({len} bytes)", file.path);
                    let stream: IStream = NetStream { reader: Mutex::new(r), size: len, pos: Mutex::new(0) }.into();
                    Ok(STGMEDIUM {
                        tymed: TYMED_ISTREAM.0 as u32,
                        u: STGMEDIUM_0 { pstm: ManuallyDrop::new(Some(stream)) },
                        pUnkForRelease: ManuallyDrop::new(None),
                    })
                } else {
                    Err(DV_E_FORMATETC.into())
                }
            }
        }
    }

    impl IDataObject_Impl for Remote_Impl {
        fn GetData(&self, pformatetcin: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
            let f = unsafe { &*pformatetcin };
            let r = self.get_data(f);
            if let Err(e) = &r {
                if f.cfFormat == self.cf.contents || f.cfFormat == CF_DIB.0 {
                    tracing::debug!("clipboard: {} (file {}) refused: {e}", format_name(f.cfFormat), f.lindex);
                }
            }
            r
        }

        fn GetDataHere(&self, _pformatetc: *const FORMATETC, _pmedium: *mut STGMEDIUM) -> windows::core::Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
            let f = unsafe { &*pformatetc };
            if self.supports(f) {
                S_OK
            } else {
                DV_E_FORMATETC
            }
        }

        fn GetCanonicalFormatEtc(&self, _pformatectin: *const FORMATETC, pformatetcout: *mut FORMATETC) -> HRESULT {
            if !pformatetcout.is_null() {
                unsafe { (*pformatetcout).ptd = std::ptr::null_mut() };
            }
            DATA_S_SAMEFORMATETC
        }

        fn SetData(&self, _pformatetc: *const FORMATETC, pmedium: *const STGMEDIUM, frelease: BOOL) -> windows::core::Result<()> {
            // Explorer reports back ("Performed DropEffect", ...); nothing to do.
            if frelease.as_bool() && !pmedium.is_null() {
                unsafe { ReleaseStgMedium(pmedium as *mut _) };
            }
            Ok(())
        }

        fn EnumFormatEtc(&self, dwdirection: u32) -> windows::core::Result<IEnumFORMATETC> {
            if dwdirection == DATADIR_GET.0 as u32 {
                unsafe { SHCreateStdEnumFmtEtc(&self.formats) }
            } else {
                Err(E_NOTIMPL.into())
            }
        }

        fn DAdvise(&self, _pformatetc: *const FORMATETC, _advf: u32, _padvsink: Ref<IAdviseSink>) -> windows::core::Result<u32> {
            Err(OLE_E_ADVISENOTSUPPORTED.into())
        }

        fn DUnadvise(&self, _dwconnection: u32) -> windows::core::Result<()> {
            Err(OLE_E_ADVISENOTSUPPORTED.into())
        }

        fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
            Err(OLE_E_ADVISENOTSUPPORTED.into())
        }
    }

    /// A file arriving over the connection, read by whoever pasted it.
    #[implement(IStream)]
    struct NetStream {
        reader: Mutex<Box<dyn Read + Send>>,
        size: u64,
        pos: Mutex<u64>,
    }

    impl ISequentialStream_Impl for NetStream_Impl {
        fn Read(&self, pv: *mut core::ffi::c_void, cb: u32, pcbread: *mut u32) -> HRESULT {
            let buf = unsafe { std::slice::from_raw_parts_mut(pv as *mut u8, cb as usize) };
            let mut r = self.reader.lock().unwrap();
            let mut n = 0usize;
            while n < buf.len() {
                match r.read(&mut buf[n..]) {
                    Ok(0) => break,
                    Ok(k) => n += k,
                    Err(e) => {
                        tracing::warn!("clipboard: file transfer: {e}");
                        return E_FAIL;
                    }
                }
            }
            *self.pos.lock().unwrap() += n as u64;
            if !pcbread.is_null() {
                unsafe { *pcbread = n as u32 };
            }
            if n < cb as usize {
                S_FALSE
            } else {
                S_OK
            }
        }

        fn Write(&self, _pv: *const core::ffi::c_void, _cb: u32, _pcbwritten: *mut u32) -> HRESULT {
            STG_E_ACCESSDENIED
        }
    }

    impl IStream_Impl for NetStream_Impl {
        fn Seek(&self, dlibmove: i64, dworigin: STREAM_SEEK, plibnewposition: *mut u64) -> windows::core::Result<()> {
            // Only "where am I": it streams forwards.
            let pos = *self.pos.lock().unwrap() as i64;
            let target = match dworigin {
                STREAM_SEEK_SET => dlibmove,
                STREAM_SEEK_CUR => pos + dlibmove,
                STREAM_SEEK_END => self.size as i64 + dlibmove,
                _ => return Err(STG_E_INVALIDFUNCTION.into()),
            };
            if target != pos {
                return Err(STG_E_INVALIDFUNCTION.into());
            }
            if !plibnewposition.is_null() {
                unsafe { *plibnewposition = pos as u64 };
            }
            Ok(())
        }

        fn SetSize(&self, _libnewsize: u64) -> windows::core::Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn CopyTo(&self, _pstm: Ref<IStream>, _cb: u64, _pcbread: *mut u64, _pcbwritten: *mut u64) -> windows::core::Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn Commit(&self, _grfcommitflags: &STGC) -> windows::core::Result<()> {
            Ok(())
        }

        fn Revert(&self) -> windows::core::Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn LockRegion(&self, _liboffset: u64, _cb: u64, _dwlocktype: &LOCKTYPE) -> windows::core::Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn UnlockRegion(&self, _liboffset: u64, _cb: u64, _dwlocktype: u32) -> windows::core::Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn Stat(&self, pstatstg: *mut STATSTG, _grfstatflag: &STATFLAG) -> windows::core::Result<()> {
            if pstatstg.is_null() {
                return Err(E_FAIL.into());
            }
            unsafe { *pstatstg = STATSTG { r#type: STGTY_STREAM.0 as u32, cbSize: self.size, ..Default::default() } };
            Ok(())
        }

        fn Clone(&self) -> windows::core::Result<IStream> {
            Err(E_NOTIMPL.into())
        }
    }
}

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
