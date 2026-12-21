//! Video decoding: the phone's own hardware decoder (MediaCodec), or the
//! desktop app's in the desktop test window.

use std::sync::Arc;

use anyhow::Result;
use om_proto::{Codec, ColorInfo};

use crate::picture::{Picture, Slot};

/// What a decoder needs to know about the stream.
#[derive(Clone, Copy)]
pub struct Format {
    pub codec: Codec,
    pub color: ColorInfo,
    pub width: u32,
    pub height: u32,
}

#[cfg(target_os = "android")]
pub use hardware::Decoder;
#[cfg(not(target_os = "android"))]
pub use software::Decoder;

/// Called each time a new picture is in the slot.
type Shown = Arc<dyn Fn() + Send + Sync>;

#[cfg(target_os = "android")]
mod hardware {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::JoinHandle;
    use std::time::Duration;

    use anyhow::{anyhow, bail, Context};
    use ndk::media::image_reader::{AcquireResult, Image, ImageFormat, ImageReader};
    use ndk::media::media_codec::{
        DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec, MediaCodecDirection,
    };
    use ndk::media::media_format::MediaFormat;

    use super::*;

    /// Pictures the reader can hold at once: one being copied, one arriving,
    /// one in hand.
    const IMAGES: i32 = 3;

    struct Shared {
        codec: MediaCodec,
        stop: AtomicBool,
        failed: AtomicBool,
    }

    // SAFETY: MediaCodec takes calls from any thread. Feeding it and
    // collecting pictures from different ones is how it's meant to be used.
    unsafe impl Send for Shared {}
    unsafe impl Sync for Shared {}

    pub struct Decoder {
        shared: Arc<Shared>,
        collect: Option<JoinHandle<()>>,
        /// The decoder draws into this, so it's dropped after the decoder stops.
        reader: Option<ImageReader>,
    }

    impl Decoder {
        pub fn open(f: Format, slot: Arc<Slot>, shown: Shown) -> Result<Self> {
            let (mime, name) = match f.codec {
                Codec::H264 => ("video/avc", "H.264"),
                Codec::H265 => ("video/hevc", "H.265"),
                Codec::Av1 => ("video/av01", "AV1"),
            };
            let codec = MediaCodec::from_decoder_type(mime).with_context(|| {
                format!("This phone can't show {name} video. Choose H.264 on the computer, in its Settings.")
            })?;

            let mut reader = ImageReader::new(f.width as i32, f.height as i32, ImageFormat::YUV_420_888, IMAGES)?;
            reader.set_image_listener(Box::new(move |r| {
                // Skips to the newest if several are waiting.
                let Ok(AcquireResult::Image(image)) = r.acquire_latest_image() else { return };
                match copy(&image, f.color, &slot) {
                    Ok(p) => {
                        slot.put(p);
                        shown();
                    }
                    Err(e) => tracing::warn!("a decoded picture couldn't be read: {e:#}"),
                }
            }))?;

            let mut format = MediaFormat::new();
            format.set_str("mime", mime);
            format.set_i32("width", f.width as i32);
            format.set_i32("height", f.height as i32);
            // Keyframes at high bitrates are far bigger than the default guess.
            format.set_i32("max-input-size", ((f.width * f.height) as i32).max(2 << 20));
            // Give each picture back at once. Decoders that don't know these
            // settings ignore them.
            format.set_i32("low-latency", 1);
            format.set_i32("priority", 0);
            format.set_i32("vendor.qti-ext-dec-low-latency.enable", 1);
            let window = reader.window()?;
            codec.configure(&format, Some(&window), MediaCodecDirection::Decoder)?;
            codec.start()?;

            let shared = Arc::new(Shared { codec, stop: AtomicBool::new(false), failed: AtomicBool::new(false) });
            let collect = {
                let shared = shared.clone();
                std::thread::Builder::new().name("om-pictures".into()).spawn(move || collect(&shared))?
            };
            Ok(Self { shared, collect: Some(collect), reader: Some(reader) })
        }

        pub fn decode(&mut self, data: &[u8], capture_us: u64) -> Result<()> {
            if self.shared.failed.load(Ordering::Relaxed) {
                bail!("the decoder stopped");
            }
            let c = &self.shared.codec;
            let mut b = match c.dequeue_input_buffer(Duration::from_millis(200))? {
                DequeuedInputBufferResult::Buffer(b) => b,
                DequeuedInputBufferResult::TryAgainLater => bail!("the decoder is behind"),
            };
            let room = b.buffer_mut();
            if data.len() > room.len() {
                bail!("a {} byte frame doesn't fit the decoder's {}", data.len(), room.len());
            }
            for (to, from) in room.iter_mut().zip(data) {
                to.write(*from);
            }
            c.queue_input_buffer(b, 0, data.len(), capture_us, 0).map_err(|e| anyhow!("{e}"))
        }
    }

    impl Drop for Decoder {
        fn drop(&mut self) {
            self.shared.stop.store(true, Ordering::Relaxed);
            if let Some(t) = self.collect.take() {
                let _ = t.join();
            }
            let _ = self.shared.codec.stop();
            self.reader = None;
        }
    }

    /// Send each decoded picture on to the reader as soon as it's ready.
    fn collect(s: &Shared) {
        while !s.stop.load(Ordering::Relaxed) {
            match s.codec.dequeue_output_buffer(Duration::from_millis(20)) {
                Ok(DequeuedOutputBufferInfoResult::Buffer(b)) => {
                    if let Err(e) = s.codec.release_output_buffer(b, true) {
                        tracing::warn!("releasing a picture: {e}");
                    }
                }
                Ok(DequeuedOutputBufferInfoResult::OutputFormatChanged) => {
                    tracing::info!("decoder: {}", s.codec.output_format());
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!("the decoder stopped: {e}");
                    s.failed.store(true, Ordering::Relaxed);
                    return;
                }
            }
        }
    }

    /// Copy a picture out of the decoder's memory, whatever its layout.
    fn copy(i: &Image, color: ColorInfo, slot: &Slot) -> Result<Picture> {
        let crop = i.crop_rect()?;
        let (left, top) = (crop.left.max(0) as usize & !1, crop.top.max(0) as usize & !1);
        let (w, h) = ((crop.right.max(0) as usize).saturating_sub(left), (crop.bottom.max(0) as usize).saturating_sub(top));
        if w == 0 || h == 0 {
            bail!("an empty picture");
        }
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        // Bytes, bytes in a row, bytes between pixels.
        let plane = |n| -> Result<(&[u8], usize, usize)> {
            Ok((i.plane_data(n)?, i.plane_row_stride(n)? as usize, i.plane_pixel_stride(n)? as usize))
        };
        let (luma, ls, _) = plane(0)?;
        let ((cb, bs, bp), (cr, rs, rp)) = (plane(1)?, plane(2)?);
        let short = || anyhow!("a plane is too short");

        let (mut y, mut uv) = slot.buffers();
        y.reserve(w * h);
        for row in top..top + h {
            let from = row * ls + left;
            y.extend_from_slice(luma.get(from..from + w).ok_or_else(short)?);
        }
        uv.reserve(cw * ch * 2);
        // Usually Cb and Cr are already interleaved, one byte apart.
        let interleaved = bp == 2 && rp == 2 && bs == rs && cr.as_ptr() as usize == cb.as_ptr() as usize + 1;
        for row in top / 2..top / 2 + ch {
            let from = row * bs + left / 2 * bp;
            if let (true, Some(r)) = (interleaved, cb.get(from..from + cw * 2)) {
                uv.extend_from_slice(r);
                continue;
            }
            for col in left / 2..left / 2 + cw {
                uv.push(*cb.get(row * bs + col * bp).ok_or_else(short)?);
                uv.push(*cr.get(row * rs + col * rp).ok_or_else(short)?);
            }
        }
        Ok(Picture {
            width: w as u32,
            height: h as u32,
            y,
            y_stride: w,
            uv,
            uv_stride: cw * 2,
            matrix: color.matrix,
            full_range: color.full_range,
        })
    }
}

#[cfg(not(target_os = "android"))]
mod software {
    use super::*;

    pub struct Decoder {
        dec: Box<dyn om_video::VideoDecoder>,
        color: ColorInfo,
        slot: Arc<Slot>,
        shown: Shown,
    }

    impl Decoder {
        pub fn open(f: Format, slot: Arc<Slot>, shown: Shown) -> Result<Self> {
            tracing::info!("{:?} {}x{}", f.codec, f.width, f.height);
            Ok(Self { dec: om_video::open_decoder(f.codec)?, color: f.color, slot, shown })
        }

        pub fn decode(&mut self, data: &[u8], _capture_us: u64) -> Result<()> {
            if let Some(f) = self.dec.decode(data)? {
                self.slot.put(Picture {
                    width: f.width,
                    height: f.height,
                    y: f.y,
                    y_stride: f.y_stride,
                    uv: f.uv,
                    uv_stride: f.uv_stride,
                    matrix: self.color.matrix,
                    full_range: self.color.full_range,
                });
                (self.shown)();
            }
            Ok(())
        }
    }
}
