//! The host's mouse pointer, for viewers to draw themselves (Windows).
//!
//! A pointer drawn into the video trails the viewer's hand by the whole round
//! trip (input to the host, capture, encode, network, decode, display). So the
//! host sends its pointer's image and state instead, the viewer shows that
//! image as its own cursor, which moves the instant the mouse does, and the
//! video leaves the pointer out. (It's drawn in again while the host's own
//! user has the mouse, so viewers can watch them.)
//!
//! A hidden pointer means a game or app has taken the mouse: viewers switch
//! to relative mouse (game mode) on their own.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::Thread;

use om_proto::CursorShape;
use tokio::sync::watch;

/// The pointer right now, in desktop coordinates (physical pixels).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CursorNow {
    pub visible: bool,
    /// `CursorShape::id` (0: none yet).
    pub shape: u64,
    pub x: i32,
    pub y: i32,
}

pub struct CursorWatch {
    now: watch::Receiver<CursorNow>,
    shapes: Mutex<HashMap<u64, Arc<CursorShape>>>,
    /// Looks at the pointer, and rests while nobody follows it.
    watcher: OnceLock<Thread>,
}

impl CursorWatch {
    fn new(now: watch::Receiver<CursorNow>, shapes: HashMap<u64, Arc<CursorShape>>) -> Self {
        Self { now, shapes: Mutex::new(shapes), watcher: OnceLock::new() }
    }

    /// The pointer from now on, for as long as this is kept.
    pub fn follow(&self) -> watch::Receiver<CursorNow> {
        let now = self.now.clone();
        // After the clone, so the watcher finds someone here.
        if let Some(t) = self.watcher.get() {
            t.unpark();
        }
        now
    }

    pub fn shape(&self, id: u64) -> Option<Arc<CursorShape>> {
        self.shapes.lock().unwrap().get(&id).cloned()
    }
}

/// Start watching the pointer. `None` where this isn't supported (the video
/// then keeps the pointer, as before).
pub fn spawn() -> Option<Arc<CursorWatch>> {
    if om_video::test_screen::enabled() {
        let shapes = HashMap::from([(super::test_input::SHAPE, om_host::arrow(super::test_input::SHAPE))]);
        return Some(Arc::new(CursorWatch::new(super::test_input::watch_pointer(), shapes)));
    }
    #[cfg(windows)]
    {
        imp::spawn()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Same image, same id.
#[cfg_attr(not(windows), allow(dead_code))]
fn shape_id(s: &CursorShape) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (s.width, s.height, s.hot_x, s.hot_y, &s.rgba).hash(&mut h);
    h.finish().max(1)
}

/// Monochrome cursors can invert what's under them, which an RGBA image
/// can't: draw those pixels white with a soft dark edge, so they show on any
/// background (the text I-beam is one of these).
#[cfg_attr(not(windows), allow(dead_code))]
fn outline_inverted(rgba: &mut [u8], w: usize, h: usize, inverted: &[bool]) {
    let src = rgba.to_vec();
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            if src[i * 4 + 3] != 0 {
                continue;
            }
            let near = (y.saturating_sub(1)..(y + 2).min(h)).any(|ny| (x.saturating_sub(1)..(x + 2).min(w)).any(|nx| inverted[ny * w + nx]));
            if near {
                rgba[i * 4..i * 4 + 4].copy_from_slice(&[0, 0, 0, 160]);
            }
        }
    }
}

/// RGBA from the colour and mask planes of a cursor (both top-down, 4 bytes
/// a pixel as GDI returns them: B, G, R, A). `color` is None for monochrome
/// cursors, whose mask is twice as tall (AND above XOR).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn to_rgba(w: usize, h: usize, color: Option<&[u8]>, mask: &[u8]) -> Vec<u8> {
    let bit = |plane: &[u8], i: usize| plane.get(i * 4..i * 4 + 3).is_some_and(|p| p.iter().any(|&c| c != 0));
    let mut out = vec![0u8; w * h * 4];
    match color {
        Some(c) => {
            let has_alpha = c.chunks_exact(4).any(|p| p[3] != 0);
            for i in 0..w * h {
                let p = &c[i * 4..i * 4 + 4];
                let a = if has_alpha { p[3] } else if bit(mask, i) { 0 } else { 255 };
                out[i * 4..i * 4 + 4].copy_from_slice(&[p[2], p[1], p[0], a]);
            }
        }
        None => {
            let mut inverted = vec![false; w * h];
            for i in 0..w * h {
                let (and, xor) = (bit(mask, i), bit(mask, w * h + i));
                let px = match (and, xor) {
                    (false, false) => [0, 0, 0, 255],
                    (false, true) => [255, 255, 255, 255],
                    (true, false) => [0, 0, 0, 0],
                    (true, true) => {
                        inverted[i] = true;
                        [255, 255, 255, 255]
                    }
                };
                out[i * 4..i * 4 + 4].copy_from_slice(&px);
            }
            if inverted.iter().any(|&b| b) {
                outline_inverted(&mut out, w, h, &inverted);
            }
        }
    }
    out
}

#[cfg(windows)]
mod imp {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Duration;

    use om_proto::CursorShape;
    use tokio::sync::watch;
    use windows::Win32::Graphics::Gdi::{
        DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetCursorInfo, GetIconInfo, CURSORINFO, CURSOR_SHOWING, HCURSOR, HICON, ICONINFO};

    use super::{shape_id, to_rgba, CursorNow, CursorWatch};

    /// How often the pointer is looked at. Only its image and whether it's
    /// shown matter to viewers in a hurry; its position only when they
    /// switch out of game mode.
    const POLL: Duration = Duration::from_millis(8);
    /// Shapes kept for viewers that connect later.
    const MAX_SHAPES: usize = 64;

    pub fn spawn() -> Option<Arc<CursorWatch>> {
        let (tx, rx) = watch::channel(CursorNow::default());
        let watch = Arc::new(CursorWatch::new(rx, HashMap::new()));
        let me = watch.clone();
        let thread = std::thread::Builder::new()
            .name("om-cursor".into())
            .spawn(move || {
                let mut last_handle = HCURSOR::default();
                let mut shape = 0u64;
                loop {
                    // The one receiver is `me`.
                    if tx.receiver_count() <= 1 {
                        // The next viewer starts from this, until the first look:
                        // an old "hidden" would grab its mouse.
                        tx.send_modify(|c| c.visible = true);
                        while tx.receiver_count() <= 1 {
                            std::thread::park();
                        }
                    }
                    std::thread::sleep(POLL);
                    let mut ci = CURSORINFO { cbSize: std::mem::size_of::<CURSORINFO>() as u32, ..Default::default() };
                    // Fails on the secure desktop (UAC, lock screen): keep
                    // what we had rather than tell viewers it's hidden.
                    if unsafe { GetCursorInfo(&mut ci) }.is_err() {
                        continue;
                    }
                    let showing = ci.flags.0 & CURSOR_SHOWING.0 != 0 && !ci.hCursor.is_invalid();
                    // Hidden only counts when something has taken the mouse:
                    // Windows also hides it while you type, and that mustn't
                    // grab the viewer's mouse.
                    let visible = showing || !mouse_taken();
                    if visible && ci.hCursor != last_handle {
                        last_handle = ci.hCursor;
                        match read_shape(ci.hCursor) {
                            Some(s) => {
                                shape = s.id;
                                let mut shapes = me.shapes.lock().unwrap();
                                if shapes.len() >= MAX_SHAPES && !shapes.contains_key(&s.id) {
                                    shapes.clear();
                                }
                                shapes.insert(s.id, Arc::new(s));
                            }
                            None => tracing::debug!("couldn't read the pointer's image"),
                        }
                    }
                    let now = CursorNow { visible, shape, x: ci.ptScreenPos.x, y: ci.ptScreenPos.y };
                    tx.send_if_modified(|c| {
                        let changed = *c != now;
                        *c = now;
                        changed
                    });
                    if tx.is_closed() {
                        return;
                    }
                }
            })
            .ok()?;
        let _ = watch.watcher.set(thread.thread().clone());
        // In case someone followed before it could be woken.
        thread.thread().unpark();
        Some(watch)
    }

    /// A game (or app) has the mouse: the pointer is confined to part of the
    /// desktop, or the window in front fills its monitor (fullscreen).
    fn mouse_taken() -> bool {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
        use windows::Win32::UI::WindowsAndMessaging::{
            GetClipCursor, GetForegroundWindow, GetSystemMetrics, GetWindowRect, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
            SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
        };
        unsafe {
            let mut clip = RECT::default();
            if GetClipCursor(&mut clip).is_ok() {
                let (vx, vy) = (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN));
                let (vw, vh) = (GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN));
                if clip.right - clip.left < vw || clip.bottom - clip.top < vh || clip.left > vx || clip.top > vy {
                    return true;
                }
            }
            let fg = GetForegroundWindow();
            if fg.is_invalid() {
                return false;
            }
            let mut wr = RECT::default();
            if GetWindowRect(fg, &mut wr).is_err() {
                return false;
            }
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            if !GetMonitorInfoW(MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool() {
                return false;
            }
            let m = mi.rcMonitor;
            wr.left <= m.left && wr.top <= m.top && wr.right >= m.right && wr.bottom >= m.bottom
        }
    }

    /// One bitmap as top-down 32-bit pixels: (width, height, bytes).
    unsafe fn bitmap_pixels(bmp: HBITMAP) -> Option<(usize, usize, Vec<u8>)> {
        let mut info = BITMAP::default();
        if unsafe { GetObjectW(bmp.into(), std::mem::size_of::<BITMAP>() as i32, Some(&mut info as *mut _ as *mut _)) } == 0 {
            return None;
        }
        let (w, h) = (info.bmWidth.max(0) as usize, info.bmHeight.max(0) as usize);
        if w == 0 || h == 0 || w > 512 || h > 1024 {
            return None;
        }
        let mut bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut buf = vec![0u8; w * h * 4];
        let dc = unsafe { GetDC(None) };
        let lines = unsafe { GetDIBits(dc, bmp, 0, h as u32, Some(buf.as_mut_ptr().cast()), &mut bi, DIB_RGB_COLORS) };
        unsafe { ReleaseDC(None, dc) };
        (lines == h as i32).then_some((w, h, buf))
    }

    fn read_shape(cursor: HCURSOR) -> Option<CursorShape> {
        let mut ii = ICONINFO::default();
        unsafe { GetIconInfo(HICON(cursor.0), &mut ii) }.ok()?;
        let mask = unsafe { bitmap_pixels(ii.hbmMask) };
        let color = (!ii.hbmColor.is_invalid()).then(|| unsafe { bitmap_pixels(ii.hbmColor) }).flatten();
        unsafe {
            let _ = DeleteObject(ii.hbmMask.into());
            if !ii.hbmColor.is_invalid() {
                let _ = DeleteObject(ii.hbmColor.into());
            }
        }
        let (mw, mh, mask) = mask?;
        let (w, h, rgba) = match &color {
            Some((cw, ch, c)) => (*cw, *ch, to_rgba(*cw, *ch, Some(c), &mask)),
            None => (mw, mh / 2, to_rgba(mw, mh / 2, None, &mask)),
        };
        let mut s = CursorShape { id: 0, width: w as u32, height: h as u32, hot_x: ii.xHotspot, hot_y: ii.yHotspot, rgba };
        s.id = shape_id(&s);
        Some(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monochrome_planes_become_rgba() {
        // 2x1: one black pixel, one inverting pixel. AND row then XOR row.
        let px = |on: bool| if on { [255u8, 255, 255, 0] } else { [0, 0, 0, 0] };
        let mask: Vec<u8> = [px(false), px(true), px(false), px(true)].concat();
        let out = to_rgba(2, 1, None, &mask);
        assert_eq!(&out[0..4], &[0, 0, 0, 255]);
        assert_eq!(&out[4..8], &[255, 255, 255, 255], "inverting pixels show white");
    }

    #[test]
    fn colour_without_alpha_uses_the_mask() {
        let color: Vec<u8> = [[10u8, 20, 30, 0], [40, 50, 60, 0]].concat();
        let mask: Vec<u8> = [[0u8, 0, 0, 0], [255, 255, 255, 0]].concat();
        let out = to_rgba(2, 1, Some(&color), &mask);
        assert_eq!(&out[0..4], &[30, 20, 10, 255]);
        assert_eq!(out[7], 0, "masked out");
    }

    #[test]
    fn same_image_same_id() {
        let s = CursorShape { id: 0, width: 1, height: 1, hot_x: 0, hot_y: 0, rgba: vec![1, 2, 3, 4] };
        assert_eq!(shape_id(&s), shape_id(&s.clone()));
        assert_ne!(shape_id(&s), shape_id(&CursorShape { hot_x: 1, ..s.clone() }));
    }

    #[test]
    fn unused_watch_is_fine() {
        let (_tx, rx) = watch::channel(CursorNow::default());
        let w = CursorWatch::new(rx, HashMap::new());
        assert!(w.shape(5).is_none());
        let _ = Arc::new(w);
    }
}
