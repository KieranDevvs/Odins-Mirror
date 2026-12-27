//! GPU presenter: uploads NV12 planes, converts YUV->RGB and scales in a
//! shader (bilinear, letterboxed). D3D12/Vulkan/Metal via wgpu.
//!
//! TODO: import the decoder's GPU texture directly (D3D11 shared handle /
//! VAAPI dmabuf / IOSurface) instead of uploading planes from CPU memory.

use std::sync::Arc;

use anyhow::{Context, Result};
use om_video::{ColorMatrix, DecodedFrame};
use winit::window::Window;

const SHADER: &str = r#"
struct U {
    scale: vec2<f32>,
    srgb_out: f32,
    _pad: f32,
    m0: vec4<f32>,
    m1: vec4<f32>,
    m2: vec4<f32>,
    off: vec4<f32>,
};
@group(0) @binding(0) var tex_y: texture_2d<f32>;
@group(0) @binding(1) var tex_uv: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;
@group(0) @binding(3) var<uniform> u: U;

struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) i: u32) -> VOut {
    var corners = array<vec2<f32>, 4>(vec2(-1.0, -1.0), vec2(1.0, -1.0), vec2(-1.0, 1.0), vec2(1.0, 1.0));
    let p = corners[i];
    var o: VOut;
    o.pos = vec4(p * u.scale, 0.0, 1.0);
    o.uv = vec2((p.x + 1.0) * 0.5, (1.0 - p.y) * 0.5);
    return o;
}

@fragment
fn fs(i: VOut) -> @location(0) vec4<f32> {
    let yuv = vec3(textureSample(tex_y, samp, i.uv).r, textureSample(tex_uv, samp, i.uv).rg) - u.off.xyz;
    var rgb = clamp(vec3(dot(u.m0.xyz, yuv), dot(u.m1.xyz, yuv), dot(u.m2.xyz, yuv)), vec3(0.0), vec3(1.0));
    if (u.srgb_out > 0.5) {
        // Surface will sRGB-encode on write; hand it linear values.
        rgb = pow(rgb, vec3(2.2));
    }
    return vec4(rgb, 1.0);
}
"#;

struct Planes {
    /// Our own textures, written from CPU frames (None for GPU frames).
    cpu: Option<(wgpu::Texture, wgpu::Texture)>,
    bind: wgpu::BindGroup,
    width: u32,
    height: u32,
    matrix: ColorMatrix,
    full_range: bool,
}

pub struct Renderer {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    uniforms: wgpu::Buffer,
    planes: Option<Planes>,
    reconfigure: bool,
    overlay: Overlay,
    /// Windows/DX12: decoded frames can be shown straight from the decoder's
    /// shared textures (no copy through CPU memory).
    gpu_frames: bool,
    /// Shared textures opened so far: id -> (texture, bind group).
    shared: std::collections::HashMap<u64, (wgpu::Texture, wgpu::BindGroup)>,
    present_modes: Vec<wgpu::PresentMode>,
    /// Drawn by the processor, for want of a graphics card.
    software: bool,
}

/// Immediate when tearing is allowed: a new frame replaces the old one on
/// screen straight away, even mid-refresh (lowest latency; a horizontal seam
/// can show in fast motion). Otherwise Mailbox: the newest frame is shown at
/// the next refresh, never queued. Fifo is the guaranteed fallback.
fn pick_present_mode(modes: &[wgpu::PresentMode], allow_tearing: bool) -> wgpu::PresentMode {
    use wgpu::PresentMode::*;
    let order: &[wgpu::PresentMode] = if allow_tearing { &[Immediate, Mailbox, Fifo] } else { &[Mailbox, Fifo] };
    order.iter().copied().find(|m| modes.contains(m)).unwrap_or(Fifo)
}

impl Renderer {
    pub fn new(window: Arc<Window>, allow_tearing: bool) -> Result<Self> {
        // Windows: DX12 first, so decoded D3D11 textures can be shown without
        // leaving the GPU. Any backend otherwise.
        let try_backend = |backends: Option<wgpu::Backends>| {
            let mut desc = wgpu::InstanceDescriptor::new_with_display_handle(Box::new(window.clone()));
            if let Some(b) = backends {
                desc.backends = b;
            }
            let instance = wgpu::Instance::new(desc);
            let surface = instance.create_surface(window.clone()).ok()?;
            let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
                ..Default::default()
            }))
            .ok()?;
            Some((surface, adapter))
        };
        let preferred = if cfg!(windows) { try_backend(Some(wgpu::Backends::DX12)) } else { None };
        let (surface, adapter) = preferred.or_else(|| try_backend(None)).context("no GPU adapter")?;
        let info = adapter.get_info();
        tracing::info!("renderer: {} ({:?})", info.name, info.backend);
        let gpu_frames = cfg!(windows)
            && info.backend == wgpu::Backend::Dx12
            && adapter.features().contains(wgpu::Features::TEXTURE_FORMAT_NV12);
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("odins-mirror"),
            required_features: if gpu_frames { wgpu::Features::TEXTURE_FORMAT_NV12 } else { wgpu::Features::empty() },
            required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
            ..Default::default()
        }))
        .context("request device")?;
        crate::gpu::watch(&adapter, &device);

        let caps = surface.get_capabilities(&adapter);
        let format = caps.formats.iter().copied().find(|f| !f.is_srgb()).unwrap_or(caps.formats[0]);
        let present_modes = caps.present_modes.clone();
        let present_mode = pick_present_mode(&present_modes, allow_tearing);
        let size = window.inner_size();
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode,
            color_space: wgpu::SurfaceColorSpace::Auto,
            desired_maximum_frame_latency: 1,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
        };
        surface.configure(&device, &config);
        tracing::info!("surface: {format:?}, {present_mode:?}");

        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("yuv"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("yuv"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleStrip, ..Default::default() },
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("uniforms"),
            size: 80,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let overlay = Overlay {
            egui: egui_wgpu::Renderer::new(&device, format, egui_wgpu::RendererOptions::default()),
            prims: Vec::new(),
            screen: egui_wgpu::ScreenDescriptor { size_in_pixels: [1, 1], pixels_per_point: 1.0 },
            free: Vec::new(),
        };
        Ok(Self {
            window,
            surface,
            device,
            queue,
            config,
            pipeline,
            sampler,
            uniforms,
            planes: None,
            reconfigure: false,
            overlay,
            gpu_frames,
            shared: std::collections::HashMap::new(),
            present_modes,
            software: info.device_type == wgpu::DeviceType::Cpu,
        })
    }

    pub fn software(&self) -> bool {
        self.software
    }

    /// Whether this display path can tear at all (Immediate presentation).
    pub fn tearing_supported(&self) -> bool {
        self.present_modes.contains(&wgpu::PresentMode::Immediate)
    }

    pub fn tearing(&self) -> bool {
        self.config.present_mode == wgpu::PresentMode::Immediate
    }

    /// Switch between showing each frame the moment it's ready (may tear) and
    /// waiting for the screen's next refresh (Mailbox).
    pub fn set_tearing(&mut self, on: bool) {
        let mode = pick_present_mode(&self.present_modes, on);
        if mode != self.config.present_mode {
            self.config.present_mode = mode;
            self.surface.configure(&self.device, &self.config);
            tracing::info!("present mode {mode:?}");
        }
    }

    /// Whether decoded frames may stay on the GPU (see `DecodedFrame::gpu`).
    pub fn supports_gpu_frames(&self) -> bool {
        self.gpu_frames
    }

    fn bind_planes(&self, y: &wgpu::TextureView, uv: &wgpu::TextureView) -> wgpu::BindGroup {
        self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("planes"),
            layout: &self.pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(y) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(uv) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                wgpu::BindGroupEntry { binding: 3, resource: self.uniforms.as_entire_binding() },
            ],
        })
    }

    /// Show a frame the decoder left on the GPU: open its shared NV12 texture
    /// (once) and sample the luma and chroma planes directly.
    #[cfg(windows)]
    fn show_gpu_frame(&mut self, f: &DecodedFrame, g: om_video::GpuFrame) -> Result<()> {
        if !self.shared.contains_key(&g.id) {
            use windows::Win32::Foundation::HANDLE;
            use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
            let size = wgpu::Extent3d { width: g.width, height: g.height, depth_or_array_layers: 1 };
            let hal_tex = unsafe {
                let hal = self.device.as_hal::<wgpu::hal::api::Dx12>().context("renderer isn't on DX12")?;
                let mut res: Option<ID3D12Resource> = None;
                hal.raw_device().OpenSharedHandle(HANDLE(g.handle as *mut _), &mut res).context("open the decoder's texture")?;
                let res = res.context("open the decoder's texture")?;
                wgpu::hal::dx12::Device::texture_from_raw(res, wgpu::TextureFormat::NV12, wgpu::TextureDimension::D2, size, 1, 1)
            };
            let tex = unsafe {
                self.device.create_texture_from_hal::<wgpu::hal::api::Dx12>(
                    hal_tex,
                    &wgpu::TextureDescriptor {
                        label: Some("decoded"),
                        size,
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: wgpu::TextureFormat::NV12,
                        usage: wgpu::TextureUsages::TEXTURE_BINDING,
                        view_formats: &[],
                    },
                    // Opened from a shared handle, it's in D3D12's common state, which
                    // promotes to shader-read on use (and decays back after), so wgpu
                    // can treat it as already readable and never needs a barrier.
                    wgpu::TextureUses::RESOURCE,
                )
            };
            let plane = |format, aspect| {
                tex.create_view(&wgpu::TextureViewDescriptor { format: Some(format), aspect, ..Default::default() })
            };
            let y = plane(wgpu::TextureFormat::R8Unorm, wgpu::TextureAspect::Plane0);
            let uv = plane(wgpu::TextureFormat::Rg8Unorm, wgpu::TextureAspect::Plane1);
            let bind = self.bind_planes(&y, &uv);
            // The decoder replaces its textures on a resolution change.
            if self.shared.len() >= 6 {
                self.shared.clear();
            }
            self.shared.insert(g.id, (tex, bind));
        }
        let bind = self.shared[&g.id].1.clone();
        self.planes = Some(Planes { cpu: None, bind, width: f.width, height: f.height, matrix: f.matrix, full_range: f.full_range });
        Ok(())
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
    }

    /// Show a decoded frame. `Err` only for a GPU frame that couldn't be opened
    /// (the caller then asks the decoder for CPU frames).
    pub fn upload(&mut self, f: &DecodedFrame) -> Result<()> {
        #[cfg(windows)]
        if let Some(g) = f.gpu {
            return self.show_gpu_frame(f, g).inspect_err(|_| self.gpu_frames = false);
        }
        let (cw, ch) = f.chroma_size();
        let fresh = !matches!(&self.planes, Some(p) if p.cpu.is_some() && p.width == f.width && p.height == f.height);
        if fresh {
            let tex = |label, w, h, format| {
                self.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                })
            };
            let y = tex("luma", f.width, f.height, wgpu::TextureFormat::R8Unorm);
            let uv = tex("chroma", cw, ch, wgpu::TextureFormat::Rg8Unorm);
            let yv = y.create_view(&Default::default());
            let uvv = uv.create_view(&Default::default());
            let bind = self.bind_planes(&yv, &uvv);
            self.planes = Some(Planes {
                cpu: Some((y, uv)),
                bind,
                width: f.width,
                height: f.height,
                matrix: f.matrix,
                full_range: f.full_range,
            });
        }
        let p = self.planes.as_mut().unwrap();
        p.matrix = f.matrix;
        p.full_range = f.full_range;
        let write = |tex: &wgpu::Texture, data: &[u8], stride: usize, w: u32, h: u32| {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                data,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(stride as u32), rows_per_image: Some(h) },
                wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            );
        };
        let (y, uv) = p.cpu.as_ref().unwrap();
        write(y, &f.y, f.y_stride, f.width, f.height);
        write(uv, &f.uv, f.uv_stride, cw, ch);
        Ok(())
    }

    /// Letterboxed placement of the stream inside the window, in pixels: (x, y, w, h).
    pub fn viewport(&self, stream_w: u32, stream_h: u32) -> (f64, f64, f64, f64) {
        letterbox(self.config.width, self.config.height, stream_w, stream_h)
    }

    pub fn render(&mut self) -> Result<()> {
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(f) => f,
            wgpu::CurrentSurfaceTexture::Suboptimal(f) => {
                self.reconfigure = true;
                f
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => return Ok(()),
            other => {
                tracing::debug!("surface lost/outdated ({other:?}); reconfiguring");
                self.surface.configure(&self.device, &self.config);
                return Ok(());
            }
        };
        let view = frame.texture.create_view(&Default::default());
        let mut enc = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("present"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color { r: 0.02, g: 0.02, b: 0.03, a: 1.0 }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if let Some(p) = &self.planes {
                let (_, _, dw, dh) = letterbox(self.config.width, self.config.height, p.width, p.height);
                let u = uniforms(
                    (dw / self.config.width as f64) as f32,
                    (dh / self.config.height as f64) as f32,
                    self.config.format.is_srgb(),
                    p.matrix,
                    p.full_range,
                );
                self.queue.write_buffer(&self.uniforms, 0, &u);
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &p.bind, &[]);
                pass.draw(0..4, 0..1);
            }
        }
        let mut extra = Vec::new();
        if !self.overlay.prims.is_empty() {
            let o = &mut self.overlay;
            extra = o.egui.update_buffers(&self.device, &self.queue, &mut enc, &o.prims, &o.screen);
            let mut pass = enc
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("overlay"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        resolve_target: None,
                        depth_slice: None,
                        ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                })
                .forget_lifetime();
            o.egui.render(&mut pass, &o.prims, &o.screen);
        }
        self.queue.submit(extra.into_iter().chain([enc.finish()]));
        for id in self.overlay.free.drain(..) {
            self.overlay.egui.free_texture(&id);
        }
        self.window.pre_present_notify();
        self.queue.present(frame);
        if std::mem::take(&mut self.reconfigure) {
            self.surface.configure(&self.device, &self.config);
        }
        Ok(())
    }
}

/// Cached egui output: re-drawn on every video frame, rebuilt only when the
/// overlay's content changes.
struct Overlay {
    egui: egui_wgpu::Renderer,
    prims: Vec<egui::ClippedPrimitive>,
    screen: egui_wgpu::ScreenDescriptor,
    free: Vec<egui::TextureId>,
}

impl Renderer {
    /// Replace the cached overlay with freshly built egui output.
    pub fn set_overlay(&mut self, ctx: &egui::Context, mut out: egui::FullOutput) {
        let o = &mut self.overlay;
        for (id, deltas) in &out.textures_delta.set {
            for delta in deltas {
                o.egui.update_texture(&self.device, &self.queue, *id, delta);
            }
        }
        o.free.extend(out.textures_delta.free.iter().copied());
        // All applied (egui checks, in debug builds).
        out.textures_delta.clear();
        o.prims = ctx.tessellate(out.shapes, out.pixels_per_point);
        o.screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [self.config.width, self.config.height],
            pixels_per_point: out.pixels_per_point,
        };
    }

    pub fn clear_overlay(&mut self) {
        self.overlay.prims.clear();
    }
}

pub fn letterbox(ww: u32, wh: u32, fw: u32, fh: u32) -> (f64, f64, f64, f64) {
    let (ww, wh, fw, fh) = (ww as f64, wh as f64, fw.max(1) as f64, fh.max(1) as f64);
    let s = (ww / fw).min(wh / fh);
    let (dw, dh) = (fw * s, fh * s);
    ((ww - dw) / 2.0, (wh - dh) / 2.0, dw, dh)
}

/// Uniform block: scale, sRGB flag, 3x3 YCbCr->RGB matrix (range folded in), offsets.
fn uniforms(sx: f32, sy: f32, srgb_out: bool, m: ColorMatrix, full: bool) -> [u8; 80] {
    let (kr_v, kg_u, kg_v, kb_u) = match m {
        ColorMatrix::Bt601 => (1.402, 0.344136, 0.714136, 1.772),
        ColorMatrix::Bt709 => (1.5748, 0.187324, 0.468124, 1.8556),
    };
    let (ys, cs, yo) = if full { (1.0, 1.0, 0.0) } else { (255.0 / 219.0, 255.0 / 224.0, 16.0 / 255.0) };
    let vals: [f32; 20] = [
        sx, sy, if srgb_out { 1.0 } else { 0.0 }, 0.0,
        ys, 0.0, kr_v * cs, 0.0,
        ys, -kg_u * cs, -kg_v * cs, 0.0,
        ys, kb_u * cs, 0.0, 0.0,
        yo, 128.0 / 255.0, 128.0 / 255.0, 0.0,
    ];
    let mut out = [0u8; 80];
    for (i, v) in vals.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(u: &[u8; 80], y: f32, cb: f32, cr: f32) -> [f32; 3] {
        let f: Vec<f32> = u.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect();
        let v = [y - f[16], cb - f[17], cr - f[18]];
        let row = |r: usize| f[r] * v[0] + f[r + 1] * v[1] + f[r + 2] * v[2];
        [row(4), row(8), row(12)]
    }

    #[test]
    fn limited_range_white_and_black() {
        let u = uniforms(1.0, 1.0, false, ColorMatrix::Bt709, false);
        let w = apply(&u, 235.0 / 255.0, 0.5019608, 0.5019608);
        let b = apply(&u, 16.0 / 255.0, 0.5019608, 0.5019608);
        for c in 0..3 {
            assert!((w[c] - 1.0).abs() < 1e-3, "white {w:?}");
            assert!(b[c].abs() < 1e-3, "black {b:?}");
        }
    }

    #[test]
    fn bt601_red() {
        // Pure red in BT.601 limited: Y=81, Cb=90, Cr=240.
        let u = uniforms(1.0, 1.0, false, ColorMatrix::Bt601, false);
        let r = apply(&u, 81.0 / 255.0, 90.0 / 255.0, 240.0 / 255.0);
        assert!((r[0] - 1.0).abs() < 0.01 && r[1].abs() < 0.01 && r[2].abs() < 0.01, "{r:?}");
    }

    #[test]
    fn letterbox_wide_window() {
        let (x, y, w, h) = letterbox(2000, 1000, 1920, 1080);
        assert!((h - 1000.0).abs() < 1e-9 && (w - 1777.777).abs() < 0.01 && y == 0.0 && x > 0.0);
    }
}
