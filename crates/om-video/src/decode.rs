use anyhow::{bail, Result};
use om_proto::Codec;
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;

pub use om_proto::ColorMatrix;

/// A decoded picture in NV12: a full-resolution luma plane and a
/// half-resolution interleaved chroma (Cb, Cr) plane. Colour conversion and
/// scaling happen on the GPU when rendering.
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub y_stride: usize,
    pub uv: Vec<u8>,
    pub uv_stride: usize,
    pub matrix: ColorMatrix,
    /// true = 0..255 (JPEG/full range), false = 16..235 (TV/limited range).
    pub full_range: bool,
    /// Set when the picture stayed on the GPU (`y`/`uv` are then empty).
    pub gpu: Option<GpuFrame>,
}

/// A decoded picture left on the GPU (Windows): an NV12 texture the renderer
/// opens through a shared NT handle, so it never passes through CPU memory.
/// The decoder owns the texture; `id` changes whenever it's replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuFrame {
    pub handle: usize,
    pub id: u64,
    pub width: u32,
    pub height: u32,
}

impl DecodedFrame {
    pub fn chroma_size(&self) -> (u32, u32) {
        (self.width.div_ceil(2), self.height.div_ceil(2))
    }

    /// Build from three separate planes (I420 / YUV420P).
    #[allow(clippy::too_many_arguments)]
    pub fn from_i420(
        width: u32,
        height: u32,
        y: &[u8],
        y_stride: usize,
        u: &[u8],
        v: &[u8],
        uv_stride: usize,
        matrix: ColorMatrix,
        full_range: bool,
    ) -> Self {
        let (cw, ch) = (width.div_ceil(2) as usize, height.div_ceil(2) as usize);
        let mut luma = Vec::with_capacity(width as usize * height as usize);
        for r in 0..height as usize {
            luma.extend_from_slice(&y[r * y_stride..r * y_stride + width as usize]);
        }
        let mut uv = Vec::with_capacity(cw * ch * 2);
        for r in 0..ch {
            let (ur, vr) = (&u[r * uv_stride..r * uv_stride + cw], &v[r * uv_stride..r * uv_stride + cw]);
            for (a, b) in ur.iter().zip(vr) {
                uv.push(*a);
                uv.push(*b);
            }
        }
        Self { width, height, y: luma, y_stride: width as usize, uv, uv_stride: cw * 2, matrix, full_range, gpu: None }
    }
}

pub trait VideoDecoder: Send {
    fn decode(&mut self, bitstream: &[u8]) -> Result<Option<DecodedFrame>>;
    /// Hand back a frame that's been displayed, so its buffers are refilled
    /// rather than freshly allocated (large new allocations are slow to touch).
    fn recycle(&mut self, _frame: DecodedFrame) {}
    /// Ask for frames left on the GPU (`DecodedFrame::gpu`) instead of CPU
    /// memory, or go back to CPU frames. Returns whether GPU frames are on.
    fn set_gpu_output(&mut self, _on: bool) -> bool {
        false
    }
}

/// Open a decoder; hardware-accelerated when built with `ffmpeg` and a GPU
/// decoder is available, else software.
pub fn open_decoder(codec: Codec) -> Result<Box<dyn VideoDecoder>> {
    #[cfg(feature = "ffmpeg")]
    {
        match crate::ffmpeg::FfDecoder::open(codec, true) {
            Ok(d) => {
                tracing::info!("decoder: FFmpeg {codec:?} ({})", if d.is_hw() { "hardware" } else { "software" });
                return Ok(Box::new(d));
            }
            Err(e) => tracing::warn!("FFmpeg decoder unavailable: {e:#}"),
        }
    }
    match codec {
        Codec::H264 => Ok(Box::new(OpenH264Decoder { dec: Decoder::new()? })),
        other => bail!("no decoder for {other:?} without the `ffmpeg` feature"),
    }
}

struct OpenH264Decoder {
    dec: Decoder,
}

impl VideoDecoder for OpenH264Decoder {
    fn decode(&mut self, bitstream: &[u8]) -> Result<Option<DecodedFrame>> {
        let Some(yuv) = self.dec.decode(bitstream)? else {
            return Ok(None);
        };
        let (w, h) = yuv.dimensions();
        let (ys, us, _vs) = yuv.strides();
        // OpenH264's RGB->YUV path (used by our software encoder) is BT.601 limited.
        Ok(Some(DecodedFrame::from_i420(
            w as u32,
            h as u32,
            yuv.y(),
            ys,
            yuv.u(),
            yuv.v(),
            us,
            ColorMatrix::Bt601,
            false,
        )))
    }
}
