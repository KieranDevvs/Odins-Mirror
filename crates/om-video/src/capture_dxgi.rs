//! DXGI Desktop Duplication: the OS hands us each new desktop image as a GPU
//! texture as soon as it's composed, at the display's refresh rate.
//!
//! Two modes:
//! - **GPU** (`set_gpu_output`): the image stays a D3D11 texture that the
//!   encoder takes directly. Nothing is read back but the few KB under the
//!   mouse cursor, which is blended on the CPU and written back.
//! - **CPU**: copied to a staging texture and read back into `Frame::data`,
//!   for encoders that need CPU memory.
//!
//! Desktop Duplication does not include the mouse cursor; we composite it
//! ourselves so the client sees the host's pointer (important for the
//! host-priority feature: you can watch the host take over), unless viewers
//! draw it themselves (`set_cursor_in_video(false)`).

use anyhow::{anyhow, bail, Context, Result};
use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;

use super::{Captured, Capturer, Frame, PixelFormat};

pub struct DxgiCapturer {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    output: IDXGIOutput1,
    dup: Option<IDXGIOutputDuplication>,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    timeout_ms: u32,
    /// When the OS presented the frame we last captured.
    presented: Option<std::time::Instant>,
    /// QueryPerformanceCounter ticks per second.
    qpc_freq: i64,
    /// Desktop without cursor.
    desktop: Option<Frame>,
    /// Desktop with cursor composited: what we hand out (in GPU mode, only the
    /// size is filled in).
    out: Option<Frame>,
    pointer: Pointer,
    /// GPU mode: frames stay in `gpu_desktop` (no cursor) and `gpu_out`.
    gpu: bool,
    gpu_desktop: Option<(ID3D11Texture2D, u32, u32)>,
    gpu_out: Option<ID3D11Texture2D>,
    /// Small readback texture for the area under the cursor.
    cursor_staging: Option<(ID3D11Texture2D, u32, u32)>,
    cursor_buf: Frame,
    /// Whether the last frame handed out had the pointer in it.
    drew_pointer: bool,
}

#[derive(Default)]
struct Pointer {
    visible: bool,
    x: i32,
    y: i32,
    shape: Vec<u8>,
    info: DXGI_OUTDUPL_POINTER_SHAPE_INFO,
}

impl DxgiCapturer {
    /// Open the output whose desktop origin is (x, y).
    pub fn new(x: i32, y: i32, timeout_ms: u32) -> Result<Self> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            let mut found = None;
            'outer: for a in 0.. {
                let Ok(adapter) = factory.EnumAdapters1(a) else { break };
                for o in 0.. {
                    let Ok(output) = adapter.EnumOutputs(o) else { break };
                    let desc = output.GetDesc()?;
                    let r = desc.DesktopCoordinates;
                    if r.left == x && r.top == y {
                        found = Some((adapter, output));
                        break 'outer;
                    }
                }
            }
            let (adapter, output) = found.ok_or_else(|| anyhow!("no DXGI output at desktop position ({x}, {y})"))?;

            let mut device = None;
            let mut ctx = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )
            .context("D3D11CreateDevice")?;
            let mut me = Self {
                device: device.unwrap(),
                ctx: ctx.unwrap(),
                output: output.cast()?,
                dup: None,
                staging: None,
                timeout_ms,
                presented: None,
                qpc_freq: {
                    let mut f = 0i64;
                    let _ = windows::Win32::System::Performance::QueryPerformanceFrequency(&mut f);
                    f.max(1)
                },
                desktop: None,
                out: None,
                pointer: Pointer::default(),
                gpu: false,
                gpu_desktop: None,
                gpu_out: None,
                cursor_staging: None,
                cursor_buf: Frame { width: 0, height: 0, stride: 0, format: PixelFormat::Bgra, data: Vec::new() },
                drew_pointer: true,
            };
            me.duplicate()?;
            Ok(me)
        }
    }

    fn duplicate(&mut self) -> Result<()> {
        self.dup = None;
        let dup = unsafe { self.output.DuplicateOutput(&self.device) }.context(
            "DuplicateOutput (fails on the secure desktop / UAC prompt, or if another app holds duplication)",
        )?;
        self.dup = Some(dup);
        Ok(())
    }

    fn read_texture(&mut self, tex: &ID3D11Texture2D) -> Result<()> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
                bail!("unsupported desktop format {:?}", desc.Format);
            }
            let (w, h) = (desc.Width, desc.Height);
            if !matches!(&self.staging, Some((_, sw, sh)) if *sw == w && *sh == h) {
                let sdesc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: desc.Format,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut staging = None;
                self.device.CreateTexture2D(&sdesc, None, Some(&mut staging))?;
                self.staging = Some((staging.unwrap(), w, h));
            }
            let staging = &self.staging.as_ref().unwrap().0;
            self.ctx.CopyResource(staging, tex);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let row = w as usize * 4;
            let frame = self.desktop.get_or_insert_with(|| Frame {
                width: w,
                height: h,
                stride: row,
                format: PixelFormat::Bgra,
                data: Vec::new(),
            });
            frame.width = w;
            frame.height = h;
            frame.stride = row;
            frame.data.resize(row * h as usize, 0);
            let src = mapped.pData as *const u8;
            for y in 0..h as usize {
                std::ptr::copy_nonoverlapping(
                    src.add(y * mapped.RowPitch as usize),
                    frame.data.as_mut_ptr().add(y * row),
                    row,
                );
            }
            self.ctx.Unmap(staging, 0);
        }
        Ok(())
    }

    /// GPU mode: keep a copy of the desktop on the GPU.
    fn copy_to_gpu(&mut self, tex: &ID3D11Texture2D) -> Result<()> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
                bail!("unsupported desktop format {:?}", desc.Format);
            }
            let (w, h) = (desc.Width, desc.Height);
            if !matches!(&self.gpu_desktop, Some((_, gw, gh)) if *gw == w && *gh == h) {
                let d = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let (mut a, mut b) = (None, None);
                self.device.CreateTexture2D(&d, None, Some(&mut a))?;
                self.device.CreateTexture2D(&d, None, Some(&mut b))?;
                self.gpu_desktop = Some((a.unwrap(), w, h));
                self.gpu_out = b;
            }
            self.ctx.CopyResource(&self.gpu_desktop.as_ref().unwrap().0, tex);
            let out = self.out.get_or_insert_with(|| Frame { width: 0, height: 0, stride: 0, format: PixelFormat::Bgra, data: Vec::new() });
            out.width = w;
            out.height = h;
            out.stride = w as usize * 4;
            out.data = Vec::new();
        }
        Ok(())
    }

    /// GPU mode: desktop + cursor into `gpu_out`. Only the rectangle under
    /// the cursor is read back, blended on the CPU (exactly as in CPU mode, for
    /// every cursor type) and written back.
    fn compose_gpu(&mut self) -> Result<()> {
        let (Some((desk, fw, fh)), Some(out)) = (&self.gpu_desktop, &self.gpu_out) else { return Ok(()) };
        let (fw, fh) = (*fw as i32, *fh as i32);
        unsafe {
            self.ctx.CopyResource(out, desk);
            let p = &self.pointer;
            if !p.visible || p.shape.is_empty() || !self.drew_pointer {
                return Ok(());
            }
            let mono = p.info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32;
            let (pw, ph) = (p.info.Width as i32, if mono { p.info.Height as i32 / 2 } else { p.info.Height as i32 });
            let (l, t) = (p.x.max(0), p.y.max(0));
            let (r, b) = ((p.x + pw).min(fw), (p.y + ph).min(fh));
            if r <= l || b <= t {
                return Ok(());
            }
            let (rw, rh) = ((r - l) as u32, (b - t) as u32);
            if !matches!(&self.cursor_staging, Some((_, sw, sh)) if *sw >= rw && *sh >= rh) {
                let d = D3D11_TEXTURE2D_DESC {
                    Width: rw.max(64),
                    Height: rh.max(64),
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut s = None;
                self.device.CreateTexture2D(&d, None, Some(&mut s))?;
                self.cursor_staging = Some((s.unwrap(), rw.max(64), rh.max(64)));
            }
            let staging = &self.cursor_staging.as_ref().unwrap().0;
            let area = D3D11_BOX { left: l as u32, top: t as u32, front: 0, right: r as u32, bottom: b as u32, back: 1 };
            self.ctx.CopySubresourceRegion(staging, 0, 0, 0, 0, desk, 0, Some(&area));
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let buf = &mut self.cursor_buf;
            buf.width = rw;
            buf.height = rh;
            buf.stride = rw as usize * 4;
            buf.data.resize(buf.stride * rh as usize, 0);
            for y in 0..rh as usize {
                std::ptr::copy_nonoverlapping(
                    (mapped.pData as *const u8).add(y * mapped.RowPitch as usize),
                    buf.data.as_mut_ptr().add(y * buf.stride),
                    buf.stride,
                );
            }
            self.ctx.Unmap(staging, 0);
            draw_pointer(buf, p, l, t);
            self.ctx.UpdateSubresource(out, 0, Some(&area), buf.data.as_ptr().cast(), buf.stride as u32, 0);
        }
        Ok(())
    }

    fn update_pointer(&mut self, dup: &IDXGIOutputDuplication, info: &DXGI_OUTDUPL_FRAME_INFO) -> Result<()> {
        if info.LastMouseUpdateTime == 0 {
            return Ok(());
        }
        self.pointer.visible = info.PointerPosition.Visible.as_bool();
        self.pointer.x = info.PointerPosition.Position.x;
        self.pointer.y = info.PointerPosition.Position.y;
        if info.PointerShapeBufferSize > 0 {
            self.pointer.shape.resize(info.PointerShapeBufferSize as usize, 0);
            let mut needed = 0u32;
            unsafe {
                dup.GetFramePointerShape(
                    info.PointerShapeBufferSize,
                    self.pointer.shape.as_mut_ptr().cast(),
                    &mut needed,
                    &mut self.pointer.info,
                )?;
            }
        }
        Ok(())
    }

    fn composite(&mut self) {
        let Some(desk) = &self.desktop else { return };
        let out = self.out.get_or_insert_with(|| Frame {
            width: 0,
            height: 0,
            stride: 0,
            format: PixelFormat::Bgra,
            data: Vec::new(),
        });
        out.width = desk.width;
        out.height = desk.height;
        out.stride = desk.stride;
        out.data.clear();
        out.data.extend_from_slice(&desk.data);
        if self.pointer.visible && !self.pointer.shape.is_empty() && self.drew_pointer {
            draw_pointer(out, &self.pointer, 0, 0);
        }
    }
}

impl Capturer for DxgiCapturer {
    fn name(&self) -> &'static str {
        "DXGI Desktop Duplication"
    }

    fn capture(&mut self) -> Result<Captured<'_>> {
        self.acquire(self.timeout_ms)
    }

    fn presented_at(&self) -> Option<std::time::Instant> {
        self.presented
    }

    fn last(&self) -> Option<&Frame> {
        self.out.as_ref()
    }

    fn d3d11_device(&self) -> Option<ID3D11Device> {
        Some(self.device.clone())
    }

    fn set_gpu_output(&mut self, on: bool) {
        self.gpu = on;
        // Whatever was captured in the other mode doesn't count.
        self.desktop = None;
        self.gpu_desktop = None;
        self.gpu_out = None;
        self.out = None;
    }

    fn last_texture(&self) -> Option<&ID3D11Texture2D> {
        self.gpu_out.as_ref().filter(|_| self.gpu)
    }
}

impl DxgiCapturer {
    /// AcquireNextFrame returns as soon as a frame is presented (or the
    /// timeout passes), with the latest desktop image.
    fn acquire(&mut self, timeout_ms: u32) -> Result<Captured<'_>> {
        if self.dup.is_none() {
            self.duplicate()?;
        }
        let dup = self.dup.clone().unwrap();
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        match unsafe { dup.AcquireNextFrame(timeout_ms, &mut info, &mut resource) } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(Captured::Unchanged),
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                // Mode change, fullscreen-exclusive switch, desktop switch...
                tracing::info!("DXGI access lost; re-creating duplication");
                self.dup = None;
                std::thread::sleep(std::time::Duration::from_millis(50));
                return Ok(Captured::Unchanged);
            }
            Err(e) => return Err(e).context("AcquireNextFrame"),
        }
        // Nothing captured yet: take the desktop image even if nothing new was
        // presented (a still screen, e.g. a UAC prompt, presents nothing).
        let first = if self.gpu { self.gpu_desktop.is_none() } else { self.desktop.is_none() };
        // Pointer in or out of the picture: a change is a new frame, and
        // while it's out, pointer moves alone aren't.
        let draw = super::cursor_in_video();
        let toggled = draw != self.drew_pointer;
        self.drew_pointer = draw;
        let result = (|| {
            let mut changed = toggled;
            if info.LastPresentTime != 0 || (first && resource.is_some()) {
                // How long ago the OS presented it, on the performance counter.
                let mut now = 0i64;
                unsafe {
                    let _ = windows::Win32::System::Performance::QueryPerformanceCounter(&mut now);
                }
                let ago = (now - info.LastPresentTime).max(0) as u128 * 1_000_000 / self.qpc_freq as u128;
                self.presented = std::time::Instant::now().checked_sub(std::time::Duration::from_micros(ago.min(1_000_000) as u64));
                let tex: ID3D11Texture2D = resource.as_ref().ok_or_else(|| anyhow!("no desktop resource"))?.cast()?;
                if self.gpu {
                    self.copy_to_gpu(&tex)?;
                } else {
                    self.read_texture(&tex)?;
                }
                changed = true;
            }
            if info.LastMouseUpdateTime != 0 {
                if info.LastPresentTime == 0 && draw {
                    self.presented = Some(std::time::Instant::now());
                }
                self.update_pointer(&dup, &info)?;
                changed |= draw;
            }
            let have = if self.gpu { self.gpu_desktop.is_some() } else { self.desktop.is_some() };
            anyhow::Ok(changed && have)
        })();
        unsafe {
            let _ = dup.ReleaseFrame();
        }
        if result? {
            if self.gpu {
                self.compose_gpu()?;
            } else {
                self.composite();
            }
            Ok(Captured::New(self.out.as_ref().unwrap()))
        } else {
            Ok(Captured::Unchanged)
        }
    }
}

/// Blend the cursor into `out`, whose top-left is at (`ox`, `oy`) on the desktop.
fn draw_pointer(out: &mut Frame, p: &Pointer, ox: i32, oy: i32) {
    let info = &p.info;
    let (fw, fh) = (out.width as i32, out.height as i32);
    let pitch = info.Pitch as usize;
    let ty = info.Type;
    let (w, h) = (info.Width as i32, info.Height as i32);
    // Monochrome shapes hold an AND mask and an XOR mask stacked vertically.
    let h = if ty == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 { h / 2 } else { h };
    for sy in 0..h {
        let dy = p.y - oy + sy;
        if dy < 0 || dy >= fh {
            continue;
        }
        for sx in 0..w {
            let dx = p.x - ox + sx;
            if dx < 0 || dx >= fw {
                continue;
            }
            let di = dy as usize * out.stride + dx as usize * 4;
            let dst = &mut out.data[di..di + 4];
            if ty == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 {
                let si = sy as usize * pitch + sx as usize * 4;
                let s = &p.shape[si..si + 4];
                let a = s[3] as u32;
                for c in 0..3 {
                    dst[c] = ((s[c] as u32 * a + dst[c] as u32 * (255 - a)) / 255) as u8;
                }
            } else if ty == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 {
                let si = sy as usize * pitch + sx as usize * 4;
                let s = &p.shape[si..si + 4];
                if s[3] == 0 {
                    dst[..3].copy_from_slice(&s[..3]);
                } else {
                    for c in 0..3 {
                        dst[c] ^= s[c];
                    }
                }
            } else {
                let bit = 0x80u8 >> (sx % 8);
                let and = p.shape[sy as usize * pitch + sx as usize / 8] & bit != 0;
                let xor = p.shape[(sy + h) as usize * pitch + sx as usize / 8] & bit != 0;
                for c in 0..3 {
                    let v = if and { dst[c] } else { 0 };
                    dst[c] = if xor { v ^ 0xFF } else { v };
                }
            }
        }
    }
}
