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

/// Ways to decode. Phones differ in which of them work, so the next is tried
/// when one gives no picture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Route {
    /// The phone's decoder, writing pictures to ordinary memory.
    Memory,
    /// The phone's decoder, drawing onto a surface that's read back.
    Surface,
    /// Android's own decoder, on the processor.
    Software,
}

impl Route {
    pub const ALL: [Route; 3] = [Route::Memory, Route::Surface, Route::Software];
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

    fn open_codec(f: Format, route: Route) -> Result<(&'static str, MediaCodec)> {
        let (mime, name, own): (_, _, &[&str]) = match f.codec {
            Codec::H264 => ("video/avc", "H.264", &["c2.android.avc.decoder", "OMX.google.h264.decoder"]),
            Codec::H265 => ("video/hevc", "H.265", &["c2.android.hevc.decoder", "OMX.google.hevc.decoder"]),
            Codec::Av1 => ("video/av01", "AV1", &["c2.android.av1-dav1d.decoder", "c2.android.av1.decoder"]),
        };
        let codec = if route == Route::Software {
            own.iter().find_map(|n| MediaCodec::from_codec_name(n))
        } else {
            MediaCodec::from_decoder_type(mime)
        };
        let codec = codec.with_context(|| {
            format!("This phone can't show {name} video. Choose H.264 on the computer, in its Settings.")
        })?;
        Ok((mime, codec))
    }

    pub struct Decoder {
        shared: Arc<Shared>,
        collect: Option<JoinHandle<()>>,
        /// The decoder draws into this, so it's dropped after the decoder stops.
        reader: Option<ImageReader>,
    }

    impl Decoder {
        pub fn open(f: Format, route: Route, slot: Arc<Slot>, shown: Shown) -> Result<Self> {
            let (mime, codec) = open_codec(f, route)?;
            slot.note(format!("{route:?} decoder"));
            let done = {
                let slot = slot.clone();
                move |p: Result<Picture>, capture_us: u64| match p {
                    Ok(p) => {
                        slot.put(Picture { capture_us, ..p });
                        shown();
                    }
                    Err(e) => slot.note(format!("a decoded picture couldn't be read: {e:#}")),
                }
            };
            let done = Arc::new(done);
            let reader = if route == Route::Surface {
                let mut reader = ImageReader::new(f.width as i32, f.height as i32, ImageFormat::YUV_420_888, IMAGES)?;
                let (slot, done) = (slot.clone(), done.clone());
                reader.set_image_listener(Box::new(move |r| match r.acquire_latest_image() {
                    // Skips to the newest if several are waiting.
                    Ok(AcquireResult::Image(image)) => {
                        // It's passed along with each picture, here in nanoseconds.
                        let captured = image.timestamp().map_or(0, |t| t.max(0) as u64 / 1000);
                        done(from_image(&image, f.color, &slot), captured)
                    }
                    Ok(_) => {}
                    Err(e) => slot.note(format!("no picture from the reader: {e}")),
                }))?;
                Some(reader)
            } else {
                None
            };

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
            if reader.is_none() {
                format.set_i32("color-format", FLEXIBLE);
            }
            let window = reader.as_ref().map(|r| r.window()).transpose()?;
            codec.configure(&format, window.as_ref(), MediaCodecDirection::Decoder)?;
            codec.start()?;

            let shared = Arc::new(Shared { codec, stop: AtomicBool::new(false), failed: AtomicBool::new(false) });
            let collect = {
                let shared = shared.clone();
                std::thread::Builder::new().name("om-pictures".into()).spawn(move || collect(&shared, f, route, &slot, &*done))?
            };
            Ok(Self { shared, collect: Some(collect), reader })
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

    /// Send each decoded picture on (to the reader, if there is one) as soon as
    /// it's ready.
    fn collect(s: &Shared, f: Format, route: Route, slot: &Slot, done: &dyn Fn(Result<Picture>, u64)) {
        let surface = route == Route::Surface;
        let mut layout = None;
        while !s.stop.load(Ordering::Relaxed) {
            match s.codec.dequeue_output_buffer(Duration::from_millis(20)) {
                Ok(DequeuedOutputBufferInfoResult::Buffer(b)) => {
                    let size = b.info().size().max(0) as usize;
                    if !surface && size > 0 {
                        let from = b.info().offset().max(0) as usize;
                        let layout = layout.get_or_insert_with(|| Layout::of(&s.codec.output_format(), f));
                        let data = b.buffer();
                        let data = data.get(from..from + size).unwrap_or(data);
                        let p = layout.planes(data).and_then(|p| copy(p, (0, 0), (f.width as usize, f.height as usize), f.color, slot));
                        done(p, b.info().presentation_time_us().max(0) as u64);
                    }
                    if let Err(e) = s.codec.release_output_buffer(b, surface) {
                        tracing::warn!("releasing a picture: {e}");
                    }
                }
                Ok(DequeuedOutputBufferInfoResult::OutputFormatChanged) => {
                    layout = None;
                    tracing::info!("decoder: {}", s.codec.output_format());
                }
                Ok(_) => {}
                Err(e) => {
                    slot.note(format!("the decoder stopped: {e}"));
                    s.failed.store(true, Ordering::Relaxed);
                    return;
                }
            }
        }
    }

    /// `COLOR_FormatYUV420Flexible`: any arrangement of 8-bit 4:2:0.
    const FLEXIBLE: i32 = 0x7F42_0888;

    /// Bytes, bytes in a row, bytes between pixels.
    type Plane<'a> = (&'a [u8], usize, usize);

    /// Where Y, Cb and Cr are in a decoder's memory: offset, bytes in a row,
    /// bytes between pixels.
    #[derive(Debug)]
    struct Layout([(usize, usize, usize); 3]);

    impl Layout {
        fn of(format: &MediaFormat, f: Format) -> Self {
            let l = format.buffer("image-data").and_then(Self::described).unwrap_or_else(|| {
                let or = |key, least: u32| format.i32(key).map_or(0, |v| v.max(0) as usize).max(least as usize);
                Self::usual(format.i32("color-format").unwrap_or(21), or("stride", f.width), or("slice-height", f.height))
            });
            tracing::info!("pictures in memory: {l:?}");
            l
        }

        /// Android's description of it (`MediaImage2`): type, planes, width,
        /// height, bit depth and bits stored; then for each plane its offset,
        /// bytes between pixels and between rows, and subsampling across and down.
        fn described(d: &[u8]) -> Option<Self> {
            let at = |i: usize| Some(u32::from_ne_bytes(d.get(i * 4..i * 4 + 4)?.try_into().ok()?) as usize);
            if (at(0)?, at(1)?, at(5)?) != (1, 3, 8) {
                return None;
            }
            let plane = |n: usize| Some((at(6 + n * 5)?, at(8 + n * 5)?, at(7 + n * 5)?));
            Some(Self([plane(0)?, plane(1)?, plane(2)?]))
        }

        /// Without a description: planar (19, 20), or else Cb and Cr interleaved.
        fn usual(color: i32, stride: usize, rows: usize) -> Self {
            let chroma = stride * rows;
            if matches!(color, 19 | 20) {
                let half = stride.div_ceil(2);
                return Self([(0, stride, 1), (chroma, half, 1), (chroma + half * rows.div_ceil(2), half, 1)]);
            }
            Self([(0, stride, 1), (chroma, stride, 2), (chroma + 1, stride, 2)])
        }

        fn planes<'a>(&self, data: &'a [u8]) -> Result<[Plane<'a>; 3]> {
            let p = |(from, row, step): (usize, usize, usize)| data.get(from..).map(|d| (d, row, step));
            let [y, cb, cr] = self.0.map(p);
            y.zip(cb).zip(cr).map(|((y, cb), cr)| [y, cb, cr]).ok_or_else(|| anyhow!("{} bytes don't hold {self:?}", data.len()))
        }
    }

    fn from_image(i: &Image, color: ColorInfo, slot: &Slot) -> Result<Picture> {
        let crop = i.crop_rect()?;
        let (left, top) = (crop.left.max(0) as usize & !1, crop.top.max(0) as usize & !1);
        let (w, h) = ((crop.right.max(0) as usize).saturating_sub(left), (crop.bottom.max(0) as usize).saturating_sub(top));
        if w == 0 || h == 0 {
            bail!("an empty picture");
        }
        let plane = |n| -> Result<Plane> {
            Ok((i.plane_data(n)?, i.plane_row_stride(n)? as usize, i.plane_pixel_stride(n)? as usize))
        };
        copy([plane(0)?, plane(1)?, plane(2)?], (left, top), (w, h), color, slot)
    }

    /// Copy a picture out of the decoder's memory, whatever its layout.
    fn copy(planes: [Plane; 3], (left, top): (usize, usize), (w, h): (usize, usize), color: ColorInfo, slot: &Slot) -> Result<Picture> {
        let [(luma, ls, _), (cb, bs, bp), (cr, rs, rp)] = planes;
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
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
            capture_us: 0,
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
        pub fn open(f: Format, _route: Route, slot: Arc<Slot>, shown: Shown) -> Result<Self> {
            tracing::info!("{:?} {}x{}", f.codec, f.width, f.height);
            Ok(Self { dec: om_video::open_decoder(f.codec)?, color: f.color, slot, shown })
        }

        pub fn decode(&mut self, data: &[u8], capture_us: u64) -> Result<()> {
            if let Some(f) = self.dec.decode(data)? {
                self.slot.put(Picture {
                    capture_us,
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
