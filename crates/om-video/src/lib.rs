//! Video pipeline: capture -> encode (host), decode (client).
//!
//! Every stage is a trait so backends can be swapped per platform/GPU:
//!
//! | Stage   | Backends                                                                 |
//! |---------|--------------------------------------------------------------------------|
//! | Capture | DXGI Desktop Duplication (Windows), `xcap` (portable fallback)           |
//! | Encode  | FFmpeg: NVENC, AMF, QuickSync, VideoToolbox; OpenH264 software fallback  |
//! | Decode  | FFmpeg: D3D11VA / VAAPI / VideoToolbox, software; OpenH264 fallback      |
//!
//! On Windows, DXGI frames go straight to NVENC/AMF as D3D11 textures (no trip
//! through CPU memory); other combinations use CPU frames.
//!
//! Planned: ScreenCaptureKit (macOS), PipeWire (Linux), VAAPI encode.

pub mod capture;
pub mod decode;
pub mod encode;
#[cfg(feature = "ffmpeg")]
mod ffmpeg;
pub mod test_screen;

pub use capture::{
    cursor_in_video, list_monitors, open_capturer, set_cursor_in_video, CaptureKind, Captured, Capturer, Frame, MonitorInfo, PixelFormat,
};
pub use decode::{open_decoder, ColorMatrix, DecodedFrame, GpuFrame, VideoDecoder};
pub use encode::{open_encoder, EncodedFrame, EncoderKind, EncoderSettings, VideoEncoder};
#[cfg(windows)]
pub use encode::open_encoder_d3d11;
#[cfg(windows)]
pub use capture::{open_dxgi_at, TextureUpload};
