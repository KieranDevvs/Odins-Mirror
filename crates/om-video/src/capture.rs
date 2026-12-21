use std::str::FromStr;

use anyhow::{anyhow, Context, Result};

#[cfg(windows)]
#[path = "capture_dxgi.rs"]
mod dxgi;

static CURSOR_IN_VIDEO: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Whether capturers that draw the mouse pointer themselves (DXGI) put it in
/// the picture. Off while viewers draw the host's pointer on their side.
pub fn set_cursor_in_video(on: bool) {
    CURSOR_IN_VIDEO.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn cursor_in_video() -> bool {
    CURSOR_IN_VIDEO.load(std::sync::atomic::Ordering::Relaxed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Rgba,
    /// What Windows produces natively; alpha byte is undefined/ignored.
    Bgra,
}

/// A captured frame, 4 bytes per pixel, rows `stride` bytes apart.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub format: PixelFormat,
    pub data: Vec<u8>,
}

impl Frame {
    pub fn row(&self, y: usize) -> &[u8] {
        &self.data[y * self.stride..y * self.stride + self.width as usize * 4]
    }
}

#[derive(Debug, Clone)]
pub struct MonitorInfo {
    pub index: usize,
    pub name: String,
    pub primary: bool,
    /// Position/size in the OS desktop coordinate space.
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale: f32,
}

pub enum Captured<'a> {
    /// A new image (desktop content or cursor changed).
    New(&'a Frame),
    /// Nothing changed since the last call; the previous frame is still current.
    Unchanged,
}

pub trait Capturer {
    fn name(&self) -> &'static str;
    /// Wait up to roughly one frame interval for the screen to change.
    fn capture(&mut self) -> Result<Captured<'_>>;
    /// The most recent frame, if any (used to re-encode on keyframe requests).
    fn last(&self) -> Option<&Frame>;
    /// When the OS presented the last captured frame, if the API says.
    fn presented_at(&self) -> Option<std::time::Instant> {
        None
    }

    /// Windows: the D3D11 device frames are captured on, so an encoder on the
    /// same GPU can take them as textures (see `set_gpu_output`).
    #[cfg(windows)]
    fn d3d11_device(&self) -> Option<windows::Win32::Graphics::Direct3D11::ID3D11Device> {
        None
    }

    /// Keep frames on the GPU: `last_texture` holds each frame and
    /// `Frame::data` stays empty (only its size is filled in).
    #[cfg(windows)]
    fn set_gpu_output(&mut self, _on: bool) {}

    /// The last frame as a GPU texture (BGRA, cursor included), in GPU mode.
    #[cfg(windows)]
    fn last_texture(&self) -> Option<&windows::Win32::Graphics::Direct3D11::ID3D11Texture2D> {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureKind {
    /// Native API where available (DXGI on Windows), otherwise xcap.
    Auto,
    /// DXGI Desktop Duplication (Windows).
    Dxgi,
    /// Portable screenshot-based capture.
    Xcap,
}

impl FromStr for CaptureKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "dxgi" => Ok(Self::Dxgi),
            "xcap" => Ok(Self::Xcap),
            o => Err(format!("unknown capture backend '{o}'")),
        }
    }
}

pub fn list_monitors() -> Result<Vec<MonitorInfo>> {
    if crate::test_screen::enabled() {
        return Ok(crate::test_screen::monitors());
    }
    let monitors = xcap::Monitor::all().context("enumerate monitors")?;
    monitors
        .iter()
        .enumerate()
        .map(|(index, m)| {
            Ok(MonitorInfo {
                index,
                name: m.name().unwrap_or_default(),
                primary: m.is_primary().unwrap_or(false),
                x: m.x()?,
                y: m.y()?,
                width: m.width()?,
                height: m.height()?,
                scale: m.scale_factor().unwrap_or(1.0),
            })
        })
        .collect()
}

pub fn open_capturer(
    kind: CaptureKind,
    monitor_index: Option<usize>,
    fps: u32,
) -> Result<(Box<dyn Capturer>, MonitorInfo)> {
    let infos = list_monitors()?;
    let info = match monitor_index {
        Some(i) => infos.get(i).cloned().ok_or_else(|| anyhow!("no monitor #{i} ({} found)", infos.len()))?,
        None => infos
            .iter()
            .find(|m| m.primary)
            .or(infos.first())
            .cloned()
            .ok_or_else(|| anyhow!("no monitors found"))?,
    };
    if crate::test_screen::enabled() {
        return Ok((Box::new(crate::test_screen::TestCapturer::new(&info, fps)), info));
    }
    let timeout_ms = (1000 / fps.max(1)).max(1);

    #[cfg(windows)]
    if matches!(kind, CaptureKind::Auto | CaptureKind::Dxgi) {
        match dxgi::DxgiCapturer::new(info.x, info.y, timeout_ms) {
            Ok(c) => return Ok((Box::new(c), info)),
            Err(e) if kind == CaptureKind::Dxgi => return Err(e),
            Err(e) => tracing::warn!("DXGI capture unavailable, falling back to xcap: {e:#}"),
        }
    }
    #[cfg(not(windows))]
    if kind == CaptureKind::Dxgi {
        anyhow::bail!("DXGI capture is Windows-only");
    }
    let _ = timeout_ms;

    let monitor = xcap::Monitor::all()?.into_iter().nth(info.index).ok_or_else(|| anyhow!("monitor vanished"))?;
    Ok((Box::new(XcapCapturer { monitor, frame: None }), info))
}

/// Windows: DXGI Desktop Duplication of the output whose desktop origin is
/// (x, y), on whatever desktop the calling thread is attached to (the system
/// helper uses this on the sign-in / UAC desktop).
#[cfg(windows)]
pub fn open_dxgi_at(x: i32, y: i32, timeout_ms: u32) -> Result<Box<dyn Capturer>> {
    Ok(Box::new(dxgi::DxgiCapturer::new(x, y, timeout_ms)?))
}

/// Windows: copies CPU frames (BGRA) into a GPU texture on a given device,
/// for encoders that take textures (frames from the system helper).
#[cfg(windows)]
#[derive(Default)]
pub struct TextureUpload {
    tex: Option<(windows::Win32::Graphics::Direct3D11::ID3D11Texture2D, u32, u32)>,
}

#[cfg(windows)]
impl TextureUpload {
    pub fn upload(
        &mut self,
        device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
        f: &Frame,
    ) -> Result<&windows::Win32::Graphics::Direct3D11::ID3D11Texture2D> {
        use windows::Win32::Graphics::Direct3D11::*;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
        if f.format != PixelFormat::Bgra {
            anyhow::bail!("expected a BGRA frame");
        }
        unsafe {
            if !matches!(&self.tex, Some((_, w, h)) if *w == f.width && *h == f.height) {
                let d = D3D11_TEXTURE2D_DESC {
                    Width: f.width,
                    Height: f.height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut t = None;
                device.CreateTexture2D(&d, None, Some(&mut t))?;
                self.tex = Some((t.ok_or_else(|| anyhow!("no texture"))?, f.width, f.height));
            }
            let tex = &self.tex.as_ref().unwrap().0;
            let ctx = device.GetImmediateContext()?;
            ctx.UpdateSubresource(tex, 0, None, f.data.as_ptr().cast(), f.stride as u32, 0);
            Ok(tex)
        }
    }
}

/// Portable capturer built on `xcap` (GDI on Windows, CoreGraphics on macOS,
/// X11 / xdg-desktop-portal on Linux). Slow; a fallback only.
struct XcapCapturer {
    monitor: xcap::Monitor,
    frame: Option<Frame>,
}

impl Capturer for XcapCapturer {
    fn name(&self) -> &'static str {
        "xcap (portable)"
    }

    fn capture(&mut self) -> Result<Captured<'_>> {
        let img = self.monitor.capture_image().context("capture monitor")?;
        let (width, height) = img.dimensions();
        self.frame = Some(Frame { width, height, stride: width as usize * 4, format: PixelFormat::Rgba, data: img.into_raw() });
        Ok(Captured::New(self.frame.as_ref().unwrap()))
    }

    fn last(&self) -> Option<&Frame> {
        self.frame.as_ref()
    }
}
