//! Encode solid colours with each available hardware encoder, decode them, and
//! convert back to RGB using the colour matrix/range the encoder claims. This
//! catches mismatches between what the encoder does to RGB input and what the
//! client's YUV->RGB shader assumes.
//!
//! Needs a GPU encoder; skips (passes) when none is available. On Windows the
//! FFmpeg DLLs must be on PATH (e.g. `$env:PATH = "target\debug;$env:PATH"`).
#![cfg(feature = "ffmpeg")]

use om_proto::Codec;
use om_video::{ColorMatrix, DecodedFrame, EncoderKind, EncoderSettings, Frame, PixelFormat};

const W: u32 = 256;
const H: u32 = 256;

/// The same maths as the client shader (apps/odins-mirror/src/render.rs).
fn to_rgb(f: &DecodedFrame, x: usize, y: usize) -> [f32; 3] {
    let luma = f.y[y * f.y_stride + x] as f32 / 255.0;
    let ci = (y / 2) * f.uv_stride + (x / 2) * 2;
    let (cb, cr) = (f.uv[ci] as f32 / 255.0, f.uv[ci + 1] as f32 / 255.0);
    let (kr_v, kg_u, kg_v, kb_u) = match f.matrix {
        ColorMatrix::Bt601 => (1.402, 0.344136, 0.714136, 1.772),
        ColorMatrix::Bt709 => (1.5748, 0.187324, 0.468124, 1.8556),
    };
    let (ys, cs, yo) = if f.full_range { (1.0, 1.0, 0.0) } else { (255.0 / 219.0, 255.0 / 224.0, 16.0 / 255.0) };
    let (yy, u, v) = ((luma - yo) * ys, (cb - 128.0 / 255.0) * cs, (cr - 128.0 / 255.0) * cs);
    [yy + kr_v * v, yy - kg_u * u - kg_v * v, yy + kb_u * u].map(|c| c.clamp(0.0, 1.0))
}

fn solid(rgb: [u8; 3]) -> Frame {
    let px = [rgb[2], rgb[1], rgb[0], 255]; // BGRA
    Frame { width: W, height: H, stride: W as usize * 4, format: PixelFormat::Bgra, data: px.repeat((W * H) as usize) }
}

#[test]
fn hardware_encoders_preserve_colour() {
    let colours: [[u8; 3]; 6] = [[255, 0, 0], [0, 255, 0], [0, 0, 255], [128, 128, 128], [255, 255, 255], [32, 160, 220]];
    let mut tested = 0;
    for kind in [EncoderKind::Nvenc, EncoderKind::Amf, EncoderKind::Qsv, EncoderKind::VideoToolbox] {
        for codec in [Codec::H264, Codec::H265, Codec::Av1] {
            let settings = EncoderSettings { kind, codec, bitrate_kbps: 20_000, fps: 60 };
            let Ok(mut enc) = om_video::open_encoder(&settings, W, H) else { continue };
            if enc.codec() != codec || enc.name().contains("OpenH264") {
                continue; // fell back to software
            }
            let mut dec = om_video::open_decoder(codec).expect("decoder");
            for rgb in colours {
                let frame = solid(rgb);
                let mut decoded = None;
                // A few frames so rate control settles; force IDR first.
                for i in 0..5 {
                    if let Some(pkt) = enc.encode(&frame, i == 0).unwrap() {
                        if let Some(d) = dec.decode(&pkt.data).unwrap() {
                            decoded = Some(d);
                        }
                    }
                }
                let mut d = decoded.unwrap_or_else(|| panic!("{} {codec:?}: no frame decoded", enc.name()));
                // The client uses the host-reported colour info, so validate that claim.
                let color = enc.color();
                d.matrix = color.matrix;
                d.full_range = color.full_range;
                let got = to_rgb(&d, W as usize / 2, H as usize / 2);
                if std::env::var_os("OM_DUMP_YUV").is_some() {
                    let (cx, cy) = (W as usize / 2, H as usize / 2);
                    let ci = (cy / 2) * d.uv_stride + (cx / 2) * 2;
                    eprintln!(
                        "{} {codec:?} rgb {rgb:?}: Y={} Cb={} Cr={} ({:?}, full={})",
                        enc.name(), d.y[cy * d.y_stride + cx], d.uv[ci], d.uv[ci + 1], d.matrix, d.full_range
                    );
                }
                let want = rgb.map(|c| c as f32 / 255.0);
                let err = got.iter().zip(want).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
                assert!(
                    err < 0.04,
                    "{} {codec:?}: rgb {rgb:?} came back as {:?} (matrix {:?}, full_range {})",
                    enc.name(),
                    got.map(|c| (c * 255.0).round() as u8),
                    d.matrix,
                    d.full_range
                );
            }
            eprintln!("ok: {} {codec:?}", enc.name());
            tested += 1;
        }
    }
    if tested == 0 {
        eprintln!("no hardware encoder available; skipped");
    }
}
