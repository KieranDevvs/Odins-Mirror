//! Hardware video via FFmpeg (libavcodec): one code path for NVENC, AMF,
//! QuickSync, VideoToolbox on the host and D3D11VA / VAAPI / VideoToolbox
//! decoding on the client.

use std::ptr;
use std::sync::Once;

use anyhow::{anyhow, bail, Context, Result};
use ffmpeg_next as ff;
use ff::format::Pixel;
use ff::software::scaling;
use om_proto::{Codec, ColorInfo};

use crate::{ColorMatrix, DecodedFrame, EncodedFrame, EncoderKind, EncoderSettings, Frame, PixelFormat, VideoDecoder, VideoEncoder};

// The D3D11 input pool is only used from the encoder's own thread.
#[cfg(windows)]
unsafe impl Send for D3d11Input {}

fn init() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = ff::init();
        ff::util::log::set_level(ff::util::log::Level::Error);
    });
}

fn encoder_name(kind: EncoderKind, codec: Codec) -> Result<&'static str> {
    use Codec::*;
    use EncoderKind::*;
    Ok(match (kind, codec) {
        (Nvenc, H264) => "h264_nvenc",
        (Nvenc, H265) => "hevc_nvenc",
        (Nvenc, Av1) => "av1_nvenc",
        (Amf, H264) => "h264_amf",
        (Amf, H265) => "hevc_amf",
        (Amf, Av1) => "av1_amf",
        (Qsv, H264) => "h264_qsv",
        (Qsv, H265) => "hevc_qsv",
        (Qsv, Av1) => "av1_qsv",
        (VideoToolbox, H264) => "h264_videotoolbox",
        (VideoToolbox, H265) => "hevc_videotoolbox",
        (Vaapi, _) => bail!("VAAPI encoding needs GPU frame upload; not implemented yet"),
        (k, c) => bail!("{k:?} cannot encode {c:?}"),
    })
}

/// Per-vendor low-latency options. No B-frames, no lookahead, CBR with a small
/// VBV so a frame never waits on later frames.
fn vendor_options(kind: EncoderKind) -> ff::Dictionary<'static> {
    let mut o = ff::Dictionary::new();
    match kind {
        EncoderKind::Nvenc => {
            // p2: measured 4.8 ms a frame at 1440p vs 6.7 ms for p4, same speed as p1
            // with better quality.
            o.set("preset", "p2");
            o.set("tune", "ull");
            o.set("rc", "cbr");
            o.set("zerolatency", "1");
            o.set("delay", "0");
            o.set("rc-lookahead", "0");
            o.set("forced-idr", "1");
        }
        EncoderKind::Amf => {
            o.set("usage", "ultralowlatency");
            o.set("quality", "speed");
            o.set("rc", "cbr");
        }
        EncoderKind::Qsv => {
            o.set("preset", "veryfast");
            o.set("look_ahead", "0");
            o.set("async_depth", "1");
            o.set("forced_idr", "1");
        }
        EncoderKind::VideoToolbox => {
            o.set("realtime", "1");
            o.set("prio_speed", "1");
        }
        _ => {}
    }
    o
}

pub struct FfEncoder {
    enc: ff::encoder::Video,
    name: &'static str,
    codec: Codec,
    width: u32,
    height: u32,
    /// Frame in the encoder's pixel format.
    frame: ff::frame::Video,
    /// Packed source frame + converter, when the encoder can't take RGB directly.
    convert: Option<(ff::frame::Video, scaling::Context)>,
    src_fmt: Pixel,
    color: ColorInfo,
    pts: i64,
    fps: u32,
    /// Set when opened with `open_d3d11`: frames come in as D3D11 textures.
    #[cfg(windows)]
    d3d11: Option<D3d11Input>,
}

/// FFmpeg's pool of D3D11 input textures for the encoder, plus the device
/// context used to copy captured frames into it (on the GPU).
#[cfg(windows)]
struct D3d11Input {
    frames: *mut ff::ffi::AVBufferRef,
    ctx: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
}

#[cfg(windows)]
impl Drop for D3d11Input {
    fn drop(&mut self) {
        unsafe { ff::ffi::av_buffer_unref(&mut self.frames) };
    }
}

// The encoder is only ever used from the thread that owns it.
unsafe impl Send for FfEncoder {}

impl FfEncoder {
    pub fn open(kind: EncoderKind, s: &EncoderSettings, width: u32, height: u32) -> Result<Self> {
        init();
        let name = encoder_name(kind, s.codec)?;
        let codec = ff::encoder::find_by_name(name).ok_or_else(|| anyhow!("FFmpeg build has no {name}"))?;
        // HW encoders want even sizes (and some want multiples of 2 for chroma).
        let (w, h) = (width & !1, height & !1);
        // We feed BGRA (Windows) or RGBA (elsewhere); only the format matters at open time.
        let src_fmt = if cfg!(windows) { Pixel::BGRZ } else { Pixel::RGBZ };
        let supported: Vec<Pixel> = codec.video().ok().and_then(|v| v.formats().map(|f| f.collect())).unwrap_or_default();
        let enc_fmt = [src_fmt, Pixel::BGRZ, Pixel::BGRA, Pixel::NV12, Pixel::YUV420P]
            .into_iter()
            .find(|f| supported.contains(f))
            .unwrap_or(Pixel::NV12);

        let mut v = ff::codec::context::Context::new_with_codec(codec).encoder().video()?;
        v.set_width(w);
        v.set_height(h);
        v.set_format(enc_fmt);
        v.set_time_base((1, s.fps as i32));
        v.set_frame_rate(Some((s.fps as i32, 1)));
        let bps = s.bitrate_kbps as usize * 1000;
        v.set_bit_rate(bps);
        v.set_max_bit_rate(bps);
        v.set_gop(s.fps * 60); // long GOP; clients request IDRs when they need them
        v.set_max_b_frames(0);
        unsafe {
            let raw = v.as_mut_ptr();
            // ~1 frame of VBV: lowest latency, bitrate spikes absorbed by the network.
            (*raw).rc_buffer_size = (bps / s.fps.max(1) as usize * 2) as i32;
            (*raw).flags |= ff::ffi::AV_CODEC_FLAG_LOW_DELAY as i32;
        }
        let enc = v.open_with(vendor_options(kind)).with_context(|| format!("open {name}"))?;

        let convert = if enc_fmt == src_fmt {
            None
        } else {
            let ctx = scaling::Context::get(src_fmt, w, h, enc_fmt, w, h, scaling::Flags::POINT)?;
            Some((ff::frame::Video::new(src_fmt, w, h), ctx))
        };
        // Measured with tests/color_roundtrip.rs: what each encoder does to RGB
        // input. swscale (our CPU conversion for NV12/YUV encoders) defaults to BT.601.
        let matrix = match (kind, convert.is_some()) {
            (_, true) | (EncoderKind::Nvenc, false) => ColorMatrix::Bt601,
            _ => ColorMatrix::Bt709,
        };
        let color = ColorInfo { matrix, full_range: false };
        tracing::info!("opened {name} {w}x{h} input {enc_fmt:?}, {matrix:?}");
        Ok(Self {
            enc,
            name,
            codec: s.codec,
            width: w,
            height: h,
            frame: ff::frame::Video::new(enc_fmt, w, h),
            convert,
            src_fmt,
            color,
            pts: 0,
            fps: s.fps.max(1),
            #[cfg(windows)]
            d3d11: None,
        })
    }

    /// An encoder fed D3D11 textures from `device` (the capture device): no
    /// copies through CPU memory. NVENC and AMF only.
    #[cfg(windows)]
    pub fn open_d3d11(
        kind: EncoderKind,
        s: &EncoderSettings,
        width: u32,
        height: u32,
        device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
    ) -> Result<Self> {
        use ff::ffi;
        use windows::core::Interface;
        init();
        if !matches!(kind, EncoderKind::Nvenc | EncoderKind::Amf) {
            bail!("{kind:?} can't take D3D11 textures");
        }
        let name = encoder_name(kind, s.codec)?;
        let codec = ff::encoder::find_by_name(name).ok_or_else(|| anyhow!("FFmpeg build has no {name}"))?;
        let (w, h) = (width & !1, height & !1);
        unsafe {
            // A D3D11 "hardware device" wrapping the capture device...
            let mut dev_ref = ffi::av_hwdevice_ctx_alloc(ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA);
            if dev_ref.is_null() {
                bail!("av_hwdevice_ctx_alloc failed");
            }
            let dev = (*dev_ref).data as *mut ffi::AVHWDeviceContext;
            let d3d = (*dev).hwctx as *mut ffi::AVD3D11VADeviceContext;
            // FFmpeg releases this reference when the device context goes.
            (*d3d).device = device.clone().into_raw() as *mut _;
            if ffi::av_hwdevice_ctx_init(dev_ref) < 0 {
                ffi::av_buffer_unref(&mut dev_ref);
                bail!("av_hwdevice_ctx_init failed");
            }
            // ...and a small pool of BGRA textures on it for the encoder to read.
            let mut frames = ffi::av_hwframe_ctx_alloc(dev_ref);
            ffi::av_buffer_unref(&mut dev_ref); // the frames context keeps its own reference
            if frames.is_null() {
                bail!("av_hwframe_ctx_alloc failed");
            }
            let fc = (*frames).data as *mut ffi::AVHWFramesContext;
            (*fc).format = ffi::AVPixelFormat::AV_PIX_FMT_D3D11;
            (*fc).sw_format = ffi::AVPixelFormat::AV_PIX_FMT_BGRA;
            (*fc).width = w as i32;
            (*fc).height = h as i32;
            (*fc).initial_pool_size = 4;
            if ffi::av_hwframe_ctx_init(frames) < 0 {
                ffi::av_buffer_unref(&mut frames);
                bail!("av_hwframe_ctx_init failed");
            }
            let input = D3d11Input { frames, ctx: device.GetImmediateContext()? };

            let mut v = ff::codec::context::Context::new_with_codec(codec).encoder().video()?;
            v.set_width(w);
            v.set_height(h);
            v.set_time_base((1, s.fps as i32));
            v.set_frame_rate(Some((s.fps as i32, 1)));
            let bps = s.bitrate_kbps as usize * 1000;
            v.set_bit_rate(bps);
            v.set_max_bit_rate(bps);
            v.set_gop(s.fps * 60);
            v.set_max_b_frames(0);
            let raw = v.as_mut_ptr();
            (*raw).pix_fmt = ffi::AVPixelFormat::AV_PIX_FMT_D3D11;
            (*raw).hw_frames_ctx = ffi::av_buffer_ref(input.frames);
            (*raw).rc_buffer_size = (bps / s.fps.max(1) as usize * 2) as i32;
            (*raw).flags |= ffi::AV_CODEC_FLAG_LOW_DELAY as i32;
            let enc = v.open_with(vendor_options(kind)).with_context(|| format!("open {name} with D3D11 input"))?;
            // Same RGB->YUV conversion as feeding it BGRA from memory.
            let matrix = if kind == EncoderKind::Nvenc { ColorMatrix::Bt601 } else { ColorMatrix::Bt709 };
            tracing::info!("opened {name} {w}x{h} with D3D11 texture input (zero-copy), {matrix:?}");
            Ok(Self {
                enc,
                name,
                codec: s.codec,
                width: w,
                height: h,
                frame: ff::frame::Video::empty(),
                convert: None,
                src_fmt: Pixel::BGRZ,
                color: ColorInfo { matrix, full_range: false },
                pts: 0,
                fps: s.fps.max(1),
                d3d11: Some(input),
            })
        }
    }

    fn receive_all(&mut self) -> EncodedFrame {
        let mut out = EncodedFrame { data: Vec::new(), keyframe: false };
        let mut pkt = ff::Packet::empty();
        while self.enc.receive_packet(&mut pkt).is_ok() {
            if let Some(d) = pkt.data() {
                out.data.extend_from_slice(d);
            }
            out.keyframe |= pkt.is_key();
        }
        out
    }

    fn fill(&mut self, src: &Frame) -> Result<()> {
        let want = match src.format {
            PixelFormat::Bgra => Pixel::BGRZ,
            PixelFormat::Rgba => Pixel::RGBZ,
        };
        // RGBA into a BGRA encoder or the other way round (xcap gives RGBA on
        // every system): swap red and blue on the way.
        let swap = match (want, self.src_fmt) {
            (a, b) if a == b => false,
            (Pixel::BGRZ, Pixel::RGBZ) | (Pixel::RGBZ, Pixel::BGRZ) => true,
            _ => bail!("frame format changed after encoder open"),
        };
        let target = match &mut self.convert {
            Some((packed, _)) => packed,
            None => &mut self.frame,
        };
        let stride = target.stride(0);
        let row = self.width as usize * 4;
        let data = target.data_mut(0);
        for y in 0..self.height as usize {
            let dst = &mut data[y * stride..y * stride + row];
            dst.copy_from_slice(&src.row(y)[..row]);
            if swap {
                for px in dst.chunks_exact_mut(4) {
                    px.swap(0, 2);
                }
            }
        }
        if let Some((packed, ctx)) = &mut self.convert {
            ctx.run(packed, &mut self.frame)?;
        }
        Ok(())
    }
}

impl VideoEncoder for FfEncoder {
    fn name(&self) -> String {
        format!("{} (FFmpeg)", self.name)
    }

    fn codec(&self) -> Codec {
        self.codec
    }

    fn color(&self) -> ColorInfo {
        self.color
    }

    fn encode(&mut self, frame: &Frame, force_keyframe: bool) -> Result<Option<EncodedFrame>> {
        if frame.width & !1 != self.width || frame.height & !1 != self.height {
            bail!("resolution changed ({}x{}); encoder must be reopened", frame.width, frame.height);
        }
        self.fill(frame)?;
        self.frame.set_pts(Some(self.pts));
        self.pts += 1;
        self.frame.set_kind(if force_keyframe { ff::picture::Type::I } else { ff::picture::Type::None });
        self.enc.send_frame(&self.frame)?;
        let out = self.receive_all();
        Ok((!out.data.is_empty()).then_some(out))
    }

    #[cfg(windows)]
    fn encode_texture(
        &mut self,
        tex: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
        force_keyframe: bool,
    ) -> Result<Option<EncodedFrame>> {
        use ff::ffi;
        use windows::core::Interface;
        use windows::Win32::Graphics::Direct3D11::{ID3D11Texture2D, D3D11_BOX, D3D11_TEXTURE2D_DESC};
        let Some(input) = &self.d3d11 else { bail!("encoder wasn't opened for D3D11 input") };
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            if desc.Width & !1 != self.width || desc.Height & !1 != self.height {
                bail!("resolution changed ({}x{}); encoder must be reopened", desc.Width, desc.Height);
            }
            let mut f = ffi::av_frame_alloc();
            if f.is_null() || ffi::av_hwframe_get_buffer(input.frames, f, 0) < 0 {
                ffi::av_frame_free(&mut f);
                bail!("no free encoder input texture");
            }
            // data[0]: the pool's texture (an array); data[1]: our slice of it.
            let raw = (*f).data[0] as *mut std::ffi::c_void;
            let slice = (*f).data[1] as usize as u32;
            let Some(dst) = ID3D11Texture2D::from_raw_borrowed(&raw) else {
                ffi::av_frame_free(&mut f);
                bail!("encoder input texture missing");
            };
            let area = D3D11_BOX { left: 0, top: 0, front: 0, right: self.width, bottom: self.height, back: 1 };
            input.ctx.CopySubresourceRegion(dst, slice, 0, 0, 0, tex, 0, Some(&area));
            (*f).pts = self.pts;
            self.pts += 1;
            (*f).pict_type = if force_keyframe { ffi::AVPictureType::AV_PICTURE_TYPE_I } else { ffi::AVPictureType::AV_PICTURE_TYPE_NONE };
            let r = ffi::avcodec_send_frame(self.enc.as_mut_ptr(), f);
            ffi::av_frame_free(&mut f);
            if r < 0 {
                bail!("avcodec_send_frame: {}", ff::Error::from(r));
            }
        }
        let out = self.receive_all();
        Ok((!out.data.is_empty()).then_some(out))
    }

    fn set_bitrate(&mut self, kbps: u32) -> bool {
        // FFmpeg's NVENC wrapper notices a changed bit_rate on the next frame and
        // reconfigures the running encoder (no keyframe). AMF and QSV only read
        // it when opening, so they're reopened instead.
        if !self.name.contains("nvenc") {
            return false;
        }
        let bps = kbps as i64 * 1000;
        unsafe {
            let raw = self.enc.as_mut_ptr();
            (*raw).bit_rate = bps;
            (*raw).rc_max_rate = bps;
            (*raw).rc_buffer_size = (bps / self.fps as i64 * 2) as i32;
        }
        true
    }
}

// ---------------------------------------------------------------- decoder

pub struct FfDecoder {
    dec: ff::decoder::Video,
    hw: bool,
    scaler: Option<(scaling::Context, Pixel, u32, u32)>,
    out: ff::frame::Video,
    last_fmt: Option<Pixel>,
    /// Where it decodes has been logged.
    said: bool,
    /// Kept between frames: GPU frames are transferred into it (no new 5 MB
    /// allocation per frame).
    sw: ff::frame::Video,
    /// Displayed frames handed back for reuse.
    spare: Vec<DecodedFrame>,
    /// Leave decoded pictures on the GPU (see `set_gpu_output`).
    gpu_out: bool,
    #[cfg(windows)]
    ring: Option<SharedRing>,
}

/// Frames in the ring below.
#[cfg(windows)]
const SHARED_FRAMES: usize = 6;

/// Windows: a few NV12 textures shared with the renderer by NT handle. Each
/// decoded picture is copied into the next one on the GPU.
#[cfg(windows)]
struct SharedRing {
    textures: Vec<(windows::Win32::Graphics::Direct3D11::ID3D11Texture2D, windows::Win32::Foundation::HANDLE, u64)>,
    next: usize,
    width: u32,
    height: u32,
    query: windows::Win32::Graphics::Direct3D11::ID3D11Query,
}

#[cfg(windows)]
impl Drop for SharedRing {
    fn drop(&mut self) {
        for (_, h, _) in &self.textures {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(*h);
            }
        }
    }
}

unsafe impl Send for FfDecoder {}

#[cfg(windows)]
const HW_DEVICE: ff::ffi::AVHWDeviceType = ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA;
#[cfg(target_os = "macos")]
const HW_DEVICE: ff::ffi::AVHWDeviceType = ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX;
#[cfg(all(unix, not(target_os = "macos")))]
const HW_DEVICE: ff::ffi::AVHWDeviceType = ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI;

impl FfDecoder {
    pub fn open(codec: Codec, try_hw: bool) -> Result<Self> {
        init();
        let id = match codec {
            Codec::H264 => ff::codec::Id::H264,
            Codec::H265 => ff::codec::Id::HEVC,
            Codec::Av1 => ff::codec::Id::AV1,
        };
        // For AV1, find(id) returns libdav1d (software only, ignores the GPU
        // device). FFmpeg's native "av1" decoder is the hwaccel path.
        let dec_codec = match (codec, try_hw) {
            (Codec::Av1, true) => ff::decoder::find_by_name("av1"),
            (Codec::Av1, false) => ff::decoder::find_by_name("libdav1d"),
            _ => None,
        }
        .or_else(|| ff::decoder::find(id))
        .ok_or_else(|| anyhow!("FFmpeg has no {codec:?} decoder"))?;

        let mut ctx = ff::codec::context::Context::new_with_codec(dec_codec);
        let mut hw = false;
        unsafe {
            let raw = ctx.as_mut_ptr();
            (*raw).flags |= ff::ffi::AV_CODEC_FLAG_LOW_DELAY as i32;
            (*raw).flags2 |= ff::ffi::AV_CODEC_FLAG2_FAST as i32;
            if try_hw {
                let mut dev = ptr::null_mut();
                if ff::ffi::av_hwdevice_ctx_create(&mut dev, HW_DEVICE, ptr::null(), ptr::null_mut(), 0) >= 0 {
                    (*raw).hw_device_ctx = dev;
                    hw = true;
                }
            }
        }
        // Slice threads only: frame threading adds a frame of latency per thread.
        ctx.set_threading(ff::threading::Config { kind: ff::threading::Type::Slice, count: 0 });
        let dec = ctx.decoder().video()?;
        Ok(Self { dec, hw, scaler: None, out: ff::frame::Video::empty(), last_fmt: None, said: false, sw: ff::frame::Video::empty(), spare: Vec::new(), gpu_out: false, #[cfg(windows)] ring: None })
    }

    pub fn is_hw(&self) -> bool {
        self.hw
    }

    /// Hand the frame on as NV12. Hardware decoders already produce NV12, so
    /// normally this is just a plane copy; colour conversion happens on the GPU.
    fn convert(&mut self, src: &ff::frame::Video) -> Result<DecodedFrame> {
        let (w, h, fmt) = (src.width(), src.height(), src.format());
        let matrix = match src.color_space() {
            ff::color::Space::BT709 => ColorMatrix::Bt709,
            // NVENC encodes RGB input as BT.601 and signals BT470BG; unknown -> 601 too.
            _ => ColorMatrix::Bt601,
        };
        let full_range = src.color_range() == ff::color::Range::JPEG || fmt == Pixel::YUVJ420P;
        if self.last_fmt != Some(fmt) {
            tracing::info!("decoder output {w}x{h} {fmt:?}, {matrix:?}, full_range={full_range}");
            self.last_fmt = Some(fmt);
        }
        match fmt {
            Pixel::NV12 => Ok(nv12_from(src, matrix, full_range, self.spare.pop())),
            Pixel::YUV420P | Pixel::YUVJ420P => Ok(DecodedFrame::from_i420(
                w,
                h,
                src.data(0),
                src.stride(0),
                src.data(1),
                src.data(2),
                src.stride(1),
                matrix,
                full_range,
            )),
            other => {
                // 10-bit, 4:4:4, ...: squash to NV12 on the CPU. TODO: P010 textures for HDR.
                if !matches!(&self.scaler, Some((_, f, sw, sh)) if *f == other && *sw == w && *sh == h) {
                    let ctx = scaling::Context::get(other, w, h, Pixel::NV12, w, h, scaling::Flags::POINT)?;
                    self.scaler = Some((ctx, other, w, h));
                    self.out = ff::frame::Video::empty();
                }
                self.scaler.as_mut().unwrap().0.run(src, &mut self.out)?;
                Ok(nv12_from(&self.out, matrix, full_range, self.spare.pop()))
            }
        }
    }
}

#[cfg(windows)]
impl FfDecoder {
    /// Copy a D3D11VA-decoded picture (a slice of the decoder's texture array)
    /// into the next shared NV12 texture, on the GPU, and wait for the copy so
    /// the renderer can sample it straight away.
    fn share(&mut self, frame: &ff::frame::Video) -> Result<DecodedFrame> {
        use ff::ffi;
        use windows::core::{Interface, PCWSTR};
        use windows::Win32::Graphics::Direct3D11::*;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
        use windows::Win32::Graphics::Dxgi::{IDXGIResource1, DXGI_SHARED_RESOURCE_READ};

        let (w, h) = (frame.width() & !1, frame.height() & !1);
        unsafe {
            let raw = frame.as_ptr();
            if (*raw).format != ffi::AVPixelFormat::AV_PIX_FMT_D3D11 as i32 {
                bail!("not a D3D11 frame");
            }
            let fc = (*(*raw).hw_frames_ctx).data as *const ffi::AVHWFramesContext;
            if (*fc).sw_format != ffi::AVPixelFormat::AV_PIX_FMT_NV12 {
                bail!("decoder output is {:?}, not NV12", (*fc).sw_format);
            }
            let dc = (*(*fc).device_ctx).hwctx as *const ffi::AVD3D11VADeviceContext;
            let device_raw = (*dc).device as *mut std::ffi::c_void;
            let ctx_raw = (*dc).device_context as *mut std::ffi::c_void;
            let device = ID3D11Device::from_raw_borrowed(&device_raw).ok_or_else(|| anyhow!("no D3D11 device"))?.clone();
            let ctx = ID3D11DeviceContext::from_raw_borrowed(&ctx_raw).ok_or_else(|| anyhow!("no D3D11 context"))?.clone();
            let src_raw = (*raw).data[0] as *mut std::ffi::c_void;
            let src = ID3D11Texture2D::from_raw_borrowed(&src_raw).ok_or_else(|| anyhow!("no decoded texture"))?;
            let index = (*raw).data[1] as usize as u32;

            if !matches!(&self.ring, Some(r) if r.width == w && r.height == h) {
                static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: (D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 | D3D11_RESOURCE_MISC_SHARED.0) as u32,
                };
                let mut textures = Vec::new();
                // Six: the renderer may still be drawing the previous one or two,
                // and a viewer pacing frames keeps up to three waiting.
                for _ in 0..SHARED_FRAMES {
                    let mut t = None;
                    device.CreateTexture2D(&desc, None, Some(&mut t)).context("create shared NV12 texture")?;
                    let t = t.unwrap();
                    let handle = t
                        .cast::<IDXGIResource1>()?
                        .CreateSharedHandle(None, DXGI_SHARED_RESOURCE_READ.0, PCWSTR::null())
                        .context("share NV12 texture")?;
                    textures.push((t, handle, NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
                }
                let mut query = None;
                device.CreateQuery(&D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 }, Some(&mut query))?;
                self.ring = Some(SharedRing { textures, next: 0, width: w, height: h, query: query.unwrap() });
                tracing::info!("decoded frames stay on the GPU ({w}x{h} NV12, shared with the renderer)");
            }
            let ring = self.ring.as_mut().unwrap();
            let (dst, handle, id) = ring.textures[ring.next].clone();
            ring.next = (ring.next + 1) % ring.textures.len();

            // FFmpeg's lock guards the device context it shares with the decoder.
            let lock = ((*dc).lock, (*dc).unlock, (*dc).lock_ctx);
            if let Some(l) = lock.0 {
                l(lock.2);
            }
            let area = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
            ctx.CopySubresourceRegion(&dst, 0, 0, 0, 0, src, index, Some(&area));
            ctx.End(&ring.query);
            ctx.Flush();
            if let Some(u) = lock.1 {
                u(lock.2);
            }
            // Wait for the decode and the copy to finish on the GPU (the
            // renderer reads through a different API that can't see this
            // device's work).
            let start = std::time::Instant::now();
            // The event query's result is a Win32 BOOL (i32), set once done.
            let mut done: i32 = 0;
            while done == 0 {
                let _ = ctx.GetData(&ring.query, Some(&mut done as *mut i32 as *mut _), 4, 0);
                if done == 0 {
                    if start.elapsed() > std::time::Duration::from_millis(100) {
                        bail!("GPU copy didn't finish");
                    }
                    std::thread::yield_now();
                }
            }

            let matrix = match frame.color_space() {
                ff::color::Space::BT709 => ColorMatrix::Bt709,
                _ => ColorMatrix::Bt601,
            };
            let full_range = frame.color_range() == ff::color::Range::JPEG;
            Ok(DecodedFrame {
                width: w,
                height: h,
                y: Vec::new(),
                y_stride: 0,
                uv: Vec::new(),
                uv_stride: 0,
                matrix,
                full_range,
                gpu: Some(crate::GpuFrame { handle: handle.0 as usize, id, width: w, height: h }),
            })
        }
    }
}

fn nv12_from(f: &ff::frame::Video, matrix: ColorMatrix, full_range: bool, reuse: Option<DecodedFrame>) -> DecodedFrame {
    let (w, h) = (f.width(), f.height());
    let (ys, uvs) = (f.stride(0), f.stride(1));
    let ch = h.div_ceil(2) as usize;
    // Refill a displayed frame's buffers when we have one (same size: no
    // allocation, no fresh pages to fault in).
    let (mut y, mut uv) = reuse.map(|r| (r.y, r.uv)).unwrap_or_default();
    y.clear();
    y.extend_from_slice(&f.data(0)[..ys * h as usize]);
    uv.clear();
    uv.extend_from_slice(&f.data(1)[..uvs * ch]);
    // Keep FFmpeg's row padding: the GPU upload takes a stride, so no repacking.
    DecodedFrame { width: w, height: h, y, y_stride: ys, uv, uv_stride: uvs, matrix, full_range, gpu: None }
}

impl VideoDecoder for FfDecoder {
    fn recycle(&mut self, frame: DecodedFrame) {
        if self.spare.len() < 3 && frame.gpu.is_none() {
            self.spare.push(frame);
        }
    }

    fn set_gpu_output(&mut self, on: bool) -> bool {
        self.gpu_out = on && cfg!(windows) && self.hw;
        self.gpu_out
    }

    fn decode(&mut self, bitstream: &[u8]) -> Result<Option<DecodedFrame>> {
        let pkt = ff::Packet::copy(bitstream);
        self.dec.send_packet(&pkt)?;
        let mut latest = None;
        let mut frame = ff::frame::Video::empty();
        while self.dec.receive_frame(&mut frame).is_ok() {
            let on_gpu = unsafe { !(*frame.as_ptr()).hw_frames_ctx.is_null() };
            if !std::mem::replace(&mut self.said, true) {
                tracing::info!("decoding on {}", if on_gpu { "GPU" } else { "CPU" });
            }
            #[cfg(windows)]
            if on_gpu && self.gpu_out {
                match self.share(&frame) {
                    Ok(d) => {
                        latest = Some(d);
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!("can't hand decoded frames to the renderer on the GPU ({e:#}); copying through memory");
                        self.gpu_out = false;
                    }
                }
            }
            let decoded = if on_gpu {
                // Transfer into the same CPU frame every time (allocated once,
                // in the decoder's own format, e.g. NV12).
                let sw_fmt: Pixel = unsafe {
                    let fc = (*(*frame.as_ptr()).hw_frames_ctx).data as *const ff::ffi::AVHWFramesContext;
                    (*fc).sw_format.into()
                };
                if self.sw.format() != sw_fmt || self.sw.width() != frame.width() || self.sw.height() != frame.height() {
                    self.sw = ff::frame::Video::new(sw_fmt, frame.width(), frame.height());
                }
                let r = unsafe { ff::ffi::av_hwframe_transfer_data(self.sw.as_mut_ptr(), frame.as_ptr(), 0) };
                if r < 0 {
                    bail!("av_hwframe_transfer_data failed ({r})");
                }
                let sw = std::mem::replace(&mut self.sw, ff::frame::Video::empty());
                let d = self.convert(&sw);
                self.sw = sw;
                d?
            } else {
                self.convert(&frame)?
            };
            latest = Some(decoded);
        }
        Ok(latest)
    }
}
