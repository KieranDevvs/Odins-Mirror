//! A made-up computer for testing (`ODINS_MIRROR_TEST_SCREEN=1` on a host):
//! two monitors showing a drawn desktop instead of the real one. Clicks leave
//! marks on it, so a viewer can be seen to work. Something always moves on it,
//! unless the setting is `still`: then it changes only when clicked. (The host doesn't touch the
//! real mouse and keyboard then either.)

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::capture::{Captured, Capturer, Frame, MonitorInfo, PixelFormat};

pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("ODINS_MIRROR_TEST_SCREEN").is_some())
}

pub fn monitors() -> Vec<MonitorInfo> {
    let m = |index, x, width, height| MonitorInfo {
        index,
        name: format!("Test screen {}", index + 1),
        primary: index == 0,
        x,
        y: 0,
        width,
        height,
        scale: 1.0,
    };
    vec![m(0, 0, 1920, 1080), m(1, 1920, 1280, 1024)]
}

fn still() -> bool {
    std::env::var("ODINS_MIRROR_TEST_SCREEN").is_ok_and(|v| v == "still")
}

/// Desktop position and colour of each click so far.
static MARKS: Mutex<Vec<(i32, i32, [u8; 3])>> = Mutex::new(Vec::new());

/// Leave a mark where something was clicked.
pub fn mark(x: i32, y: i32, rgb: [u8; 3]) {
    let mut m = MARKS.lock().unwrap();
    if m.len() >= 50 {
        m.remove(0);
    }
    m.push((x, y, rgb));
}

pub struct TestCapturer {
    at: (i32, i32),
    desktop: Vec<u8>,
    frame: Frame,
    start: Instant,
    every: Duration,
    next: Instant,
    still: bool,
    /// Marks on the last frame; None before the first.
    shown: Option<usize>,
}

fn rect(px: &mut [u8], (w, h): (usize, usize), x: i32, y: i32, rw: i32, rh: i32, c: [u8; 3]) {
    let (x0, x1) = (x.clamp(0, w as i32) as usize, (x + rw).clamp(0, w as i32) as usize);
    for row in y.clamp(0, h as i32) as usize..(y + rh).clamp(0, h as i32) as usize {
        for p in px[(row * w + x0) * 4..(row * w + x1) * 4].chunks_exact_mut(4) {
            p.copy_from_slice(&[c[0], c[1], c[2], 255]);
        }
    }
}

/// A plain desktop: a hilly wallpaper, a window with some "text", a taskbar.
fn draw(w: usize, h: usize, second: bool) -> Vec<u8> {
    let mut px = vec![255u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let (u, v) = (x as f32 / w as f32, y as f32 / h as f32);
            let hill = |base: f32, tall: f32, f: f32, p: f32| v > base + tall * (u * f + p).sin();
            let c = if hill(0.78, 0.06, 5.0, 1.0) {
                [24.0, 52.0, 62.0]
            } else if hill(0.62, 0.08, 7.0, 3.0) {
                [40.0, 82.0, 92.0]
            } else {
                let glow = (1.0 - ((u - 0.7).powi(2) * 1.6 + (v - 0.35).powi(2) * 3.0).sqrt()).max(0.0);
                [52.0 + 150.0 * glow, 74.0 + 90.0 * glow, 112.0 + 40.0 * glow]
            };
            let i = (y * w + x) * 4;
            let c = if second { [c[2], c[0], c[1]] } else { c };
            px[i..i + 3].copy_from_slice(&c.map(|v| v as u8));
        }
    }
    let size = (w, h);
    let (x, y, ww, wh) = (w as i32 / 9, h as i32 / 8, w as i32 * 5 / 11, h as i32 * 3 / 5);
    rect(&mut px, size, x - 2, y - 2, ww + 4, wh + 4, [16, 18, 22]);
    rect(&mut px, size, x, y, ww, wh, [240, 241, 244]);
    rect(&mut px, size, x, y, ww, 44, [44, 48, 58]);
    rect(&mut px, size, x + ww - 40, y + 14, 16, 16, [214, 92, 86]);
    rect(&mut px, size, x + 24, y + 76, ww / 3, 24, [60, 66, 80]);
    for i in 0..(wh - 170) / 34 {
        let long = [88, 80, 92, 64, 84, 45][i as usize % 6];
        rect(&mut px, size, x + 24, y + 130 + i * 34, (ww - 48) * long / 100, 12, [172, 177, 188]);
    }
    rect(&mut px, size, 0, h as i32 - 48, w as i32, 48, [22, 25, 31]);
    for i in 0..5 {
        let c = [[92, 150, 214], [214, 150, 80], [120, 186, 120], [190, 110, 170], [200, 200, 205]][i as usize];
        rect(&mut px, size, w as i32 / 2 - 130 + i * 54, h as i32 - 38, 28, 28, c);
    }
    px
}

impl TestCapturer {
    pub fn new(m: &MonitorInfo, fps: u32) -> Self {
        let desktop = draw(m.width as usize, m.height as usize, m.index == 1);
        let frame = Frame {
            width: m.width,
            height: m.height,
            stride: m.width as usize * 4,
            format: PixelFormat::Rgba,
            data: desktop.clone(),
        };
        let every = Duration::from_secs(1) / fps.max(1);
        Self { at: (m.x, m.y), desktop, frame, start: Instant::now(), every, next: Instant::now(), still: still(), shown: None }
    }
}

impl Capturer for TestCapturer {
    fn name(&self) -> &'static str {
        "test screen"
    }

    fn capture(&mut self) -> Result<Captured<'_>> {
        std::thread::sleep(self.next.saturating_duration_since(Instant::now()));
        self.next = Instant::now() + self.every / 2;
        let marks = MARKS.lock().unwrap().clone();
        if self.still && self.shown.replace(marks.len()) == Some(marks.len()) {
            return Ok(Captured::Unchanged);
        }
        self.frame.data.copy_from_slice(&self.desktop);
        let size = (self.frame.width as usize, self.frame.height as usize);
        // Something that always moves: a light crossing the taskbar.
        let x = self.start.elapsed().as_millis() as i32 / 4 % self.frame.width as i32;
        if !self.still {
            rect(&mut self.frame.data, size, x, size.1 as i32 - 4, 60, 4, [120, 200, 140]);
        }
        for &(mx, my, c) in &marks {
            let (x, y) = (mx - self.at.0, my - self.at.1);
            rect(&mut self.frame.data, size, x - 9, y - 9, 18, 18, [16, 18, 22]);
            rect(&mut self.frame.data, size, x - 7, y - 7, 14, 14, c);
        }
        Ok(Captured::New(&self.frame))
    }

    fn last(&self) -> Option<&Frame> {
        Some(&self.frame)
    }
}
