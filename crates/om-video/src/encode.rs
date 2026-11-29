use std::str::FromStr;

use anyhow::{bail, Result};
use om_proto::{Codec, ColorInfo, ColorMatrix};
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, RateControlMode, UsageType};
use openh264::formats::{BgraSliceU8, RgbaSliceU8, YUVBuffer, YUVSource};
use openh264::OpenH264API;

use crate::{Frame, PixelFormat};

/// Which encoder to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderKind {
    /// Best available: NVENC > AMF > QuickSync > VideoToolbox > software.
    Auto,
    /// NVIDIA (Windows, Linux).
    Nvenc,
    /// AMD (Windows; on Linux use VAAPI).
    Amf,
    /// Intel QuickSync (Windows, Linux).
    Qsv,
    /// AMD/Intel on Linux.
    Vaapi,
    /// Apple Silicon / Intel Macs.
    VideoToolbox,
    /// OpenH264 on the CPU. Always available, H.264 only.
    Software,
}

impl FromStr for EncoderKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "auto" => Self::Auto,
            "nvenc" | "nvidia" => Self::Nvenc,
            "amf" | "amd" => Self::Amf,
            "qsv" | "quicksync" | "intel" => Self::Qsv,
            "vaapi" => Self::Vaapi,
            "videotoolbox" | "vt" => Self::VideoToolbox,
            "software" | "sw" | "openh264" => Self::Software,
            other => return Err(format!("unknown encoder '{other}'")),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderSettings {
    pub kind: EncoderKind,
    pub codec: Codec,
    pub bitrate_kbps: u32,
    pub fps: u32,
}

pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub keyframe: bool,
}

pub trait VideoEncoder {
    fn name(&self) -> String;
    fn codec(&self) -> Codec;
    /// The RGB->YUV conversion this encoder applies (sent to clients).
    fn color(&self) -> ColorInfo;
    fn encode(&mut self, frame: &Frame, force_keyframe: bool) -> Result<Option<EncodedFrame>>;
    /// Change the target bitrate from the next frame on. `false`: this encoder
    /// can't, and must be reopened with the new bitrate instead.
    fn set_bitrate(&mut self, _kbps: u32) -> bool {
        false
    }
    /// Encode a GPU texture (BGRA) without it ever leaving the GPU. Only for
    /// encoders opened with `open_encoder_d3d11`.
    #[cfg(windows)]
    fn encode_texture(
        &mut self,
        _tex: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
        _force_keyframe: bool,
    ) -> Result<Option<EncodedFrame>> {
        bail!("this encoder only takes frames in CPU memory")
    }
}

/// Windows: open a hardware encoder that takes D3D11 textures from `device`
/// directly (NVENC or AMF, on the GPU the screen is captured on). Skips
/// reading every frame back to CPU memory and uploading it again.
#[cfg(windows)]
pub fn open_encoder_d3d11(
    s: &EncoderSettings,
    width: u32,
    height: u32,
    device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
) -> Result<Box<dyn VideoEncoder>> {
    #[cfg(feature = "ffmpeg")]
    {
        use crate::ffmpeg::FfEncoder;
        let candidates: &[EncoderKind] = match s.kind {
            EncoderKind::Auto => &[EncoderKind::Nvenc, EncoderKind::Amf],
            EncoderKind::Nvenc => &[EncoderKind::Nvenc],
            EncoderKind::Amf => &[EncoderKind::Amf],
            k => bail!("{k:?} can't take D3D11 textures"),
        };
        let mut last = None;
        for &kind in candidates {
            match FfEncoder::open_d3d11(kind, s, width, height, device) {
                Ok(e) => return Ok(Box::new(e)),
                Err(e) => last = Some(e.context(format!("{kind:?}"))),
            }
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("no encoder")))
    }
    #[cfg(not(feature = "ffmpeg"))]
    {
        let _ = (s, width, height, device);
        bail!("built without the `ffmpeg` feature")
    }
}

/// Open an encoder. `width`/`height` are the capture size (needed up front so
/// hardware encoders can be probed for real).
pub fn open_encoder(s: &EncoderSettings, width: u32, height: u32) -> Result<Box<dyn VideoEncoder>> {
    #[cfg(feature = "ffmpeg")]
    {
        use crate::ffmpeg::FfEncoder;
        let candidates: &[EncoderKind] = match s.kind {
            EncoderKind::Auto => &[EncoderKind::Nvenc, EncoderKind::Amf, EncoderKind::Qsv, EncoderKind::VideoToolbox],
            EncoderKind::Software => &[],
            ref k => std::slice::from_ref(k),
        };
        for &kind in candidates {
            match FfEncoder::open(kind, s, width, height) {
                Ok(e) => return Ok(Box::new(e)),
                Err(e) if s.kind == EncoderKind::Auto => tracing::debug!("{kind:?} unavailable: {e:#}"),
                Err(e) => return Err(e),
            }
        }
        if s.kind == EncoderKind::Auto {
            tracing::warn!("no hardware encoder found; falling back to software H.264");
        }
    }
    #[cfg(not(feature = "ffmpeg"))]
    {
        let _ = (width, height);
        match s.kind {
            EncoderKind::Software => {}
            EncoderKind::Auto => tracing::warn!("built without the `ffmpeg` feature; using software H.264"),
            hw => bail!("{hw:?} needs a build with the `ffmpeg` feature"),
        }
    }
    Ok(Box::new(OpenH264Encoder::new(s)?))
}

// ---------------------------------------------------------------- OpenH264

struct OpenH264Encoder {
    enc: Encoder,
    yuv: Option<YUVBuffer>,
    packed: Vec<u8>,
}

impl OpenH264Encoder {
    fn new(s: &EncoderSettings) -> Result<Self> {
        if s.codec != Codec::H264 {
            bail!("software encoder only supports H.264 (use --codec h264)");
        }
        let cfg = EncoderConfig::new()
            .usage_type(UsageType::ScreenContentRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .bitrate(BitRate::from_bps(s.bitrate_kbps.saturating_mul(1000)))
            .max_frame_rate(FrameRate::from_hz(s.fps as f32))
            .skip_frames(false);
        let enc = Encoder::with_api_config(OpenH264API::from_source(), cfg)?;
        Ok(Self { enc, yuv: None, packed: Vec::new() })
    }
}

impl VideoEncoder for OpenH264Encoder {
    fn name(&self) -> String {
        "OpenH264 (software)".into()
    }

    fn codec(&self) -> Codec {
        Codec::H264
    }

    fn color(&self) -> ColorInfo {
        ColorInfo { matrix: ColorMatrix::Bt601, full_range: false }
    }

    fn encode(&mut self, frame: &Frame, force_keyframe: bool) -> Result<Option<EncodedFrame>> {
        // YUV 4:2:0 needs even dimensions; crop the odd row/column. Also drop row padding.
        let w = (frame.width & !1) as usize;
        let h = (frame.height & !1) as usize;
        self.packed.clear();
        for y in 0..h {
            self.packed.extend_from_slice(&frame.row(y)[..w * 4]);
        }
        let buf = match frame.format {
            PixelFormat::Rgba => fill(&mut self.yuv, RgbaSliceU8::new(&self.packed, (w, h)), (w, h)),
            PixelFormat::Bgra => fill(&mut self.yuv, BgraSliceU8::new(&self.packed, (w, h)), (w, h)),
        };
        if force_keyframe {
            self.enc.force_intra_frame();
        }
        let bs = self.enc.encode(buf)?;
        let data = bs.to_vec();
        if data.is_empty() {
            return Ok(None);
        }
        let keyframe = matches!(bs.frame_type(), openh264::encoder::FrameType::IDR | openh264::encoder::FrameType::I);
        Ok(Some(EncodedFrame { data, keyframe }))
    }
}

fn fill(slot: &mut Option<YUVBuffer>, src: impl openh264::formats::RGBSource, dims: (usize, usize)) -> &YUVBuffer {
    match slot {
        Some(buf) if buf.dimensions() == dims => buf.read_rgb(src),
        _ => *slot = Some(YUVBuffer::from_rgb_source(src)),
    }
    slot.as_ref().unwrap()
}
