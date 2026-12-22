//! Decoded pictures and drawing them.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui::Rect;
use om_proto::ColorMatrix;
use om_remote::media::{HostClock, Pacer};

/// NV12: full-resolution luma, then half-resolution interleaved Cb and Cr.
pub struct Picture {
    /// When the host captured it, on its clock.
    pub capture_us: u64,
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub y_stride: usize,
    pub uv: Vec<u8>,
    pub uv_stride: usize,
    pub matrix: ColorMatrix,
    pub full_range: bool,
}

/// Decoded pictures on their way to the screen: the newest, or while they're
/// evenly spaced a couple more. Older ones are skipped, and their memory is
/// used again.
#[derive(Default)]
pub struct Slot {
    waiting: Mutex<Waiting>,
    /// The host's, to know how old a picture is.
    clock: Arc<HostClock>,
}

/// Pictures kept while they're evenly spaced: the one due next, and one in hand.
const PACED: usize = 3;

#[derive(Default)]
struct Waiting {
    ready: VecDeque<Picture>,
    /// Smooth video: the time from one to the next.
    spacing: Option<Duration>,
    pacer: Pacer,
    spare: Vec<(Vec<u8>, Vec<u8>)>,
    count: u64,
    drawn: u64,
    /// Capture to display: how long in all, and for how many.
    ages: (u64, u64),
    /// The decoder in use, or the last thing that went wrong.
    note: String,
}

impl Slot {
    pub fn new(clock: Arc<HostClock>) -> Self {
        Self { clock, ..Default::default() }
    }

    /// Show pictures evenly, this far apart; `None`: each as soon as it's there.
    pub fn space(&self, by: Option<Duration>) {
        let mut w = self.waiting.lock().unwrap();
        if w.spacing != by {
            (w.spacing, w.pacer) = (by, Pacer::default());
        }
    }

    /// How long until the next one that's waiting is due.
    pub fn wait(&self) -> Option<Duration> {
        let w = self.waiting.lock().unwrap();
        w.spacing.filter(|_| !w.ready.is_empty())?;
        Some(w.pacer.next.map_or(Duration::ZERO, |t| t.saturating_duration_since(Instant::now())))
    }

    /// How old pictures were when they were drawn, since the last call.
    pub fn latency_ms(&self) -> Option<f32> {
        let (sum, n) = std::mem::take(&mut self.waiting.lock().unwrap().ages);
        (n > 0).then(|| sum as f32 / n as f32 / 1000.0)
    }

    pub fn put(&self, p: Picture) {
        let mut w = self.waiting.lock().unwrap();
        w.count += 1;
        w.ready.push_back(p);
        let keep = if w.spacing.is_some() { PACED } else { 1 };
        while w.ready.len() > keep {
            let old = w.ready.pop_front();
            old.into_iter().for_each(|p| w.recycle(p));
        }
    }

    /// The one to draw now, if it's a new one.
    pub fn take(&self) -> Option<Picture> {
        let w = &mut *self.waiting.lock().unwrap();
        if w.spacing.is_some_and(|by| !w.pacer.due(Instant::now(), w.ready.len(), by)) {
            return None;
        }
        let p = w.ready.pop_front()?;
        if let Some(age) = self.clock.now_us().map(|now| now.saturating_sub(p.capture_us)).filter(|a| *a < 5_000_000) {
            w.ages = (w.ages.0 + age, w.ages.1 + 1);
        }
        Some(p)
    }

    /// Empty buffers to fill (with their memory, if some came back).
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub fn buffers(&self) -> (Vec<u8>, Vec<u8>) {
        self.waiting.lock().unwrap().spare.pop().unwrap_or_default()
    }

    pub fn give_back(&self, p: Picture) {
        self.waiting.lock().unwrap().recycle(p);
    }

    /// Remember what's going on, for when someone asks why there's no picture.
    pub fn note(&self, note: String) {
        let mut w = self.waiting.lock().unwrap();
        if w.note != note {
            tracing::info!("{note}");
            w.note = note;
        }
    }

    pub fn drew(&self) {
        self.waiting.lock().unwrap().drawn += 1;
    }

    pub fn showing(&self) -> bool {
        self.waiting.lock().unwrap().drawn > 0
    }

    /// How it's going, in a few words.
    pub fn report(&self) -> String {
        let w = self.waiting.lock().unwrap();
        format!("{} decoded, {} drawn. {}", w.count, w.drawn, w.note)
    }

    /// Pictures decoded so far.
    pub fn count(&self) -> u64 {
        self.waiting.lock().unwrap().count
    }
}

impl Waiting {
    fn recycle(&mut self, mut p: Picture) {
        if self.spare.len() < PACED {
            p.y.clear();
            p.uv.clear();
            self.spare.push((p.y, p.uv));
        }
    }
}

/// YCbCr to RGB: luma scale, luma offset, chroma scale, then how much Cr adds
/// to red, Cb and Cr take from green, and Cb adds to blue.
fn coefficients(matrix: ColorMatrix, full_range: bool) -> [f32; 7] {
    let (r, gb, gr, b) = match matrix {
        ColorMatrix::Bt601 => (1.402, 0.344136, 0.714136, 1.772),
        ColorMatrix::Bt709 => (1.5748, 0.187324, 0.468124, 1.8556),
    };
    let (ys, yo, cs) = if full_range { (1.0, 0.0, 1.0) } else { (255.0 / 219.0, 16.0 / 255.0, 255.0 / 224.0) };
    [ys, yo, cs, r, gb, gr, b]
}

#[cfg(target_os = "android")]
pub use gl::Screen;
#[cfg(not(target_os = "android"))]
pub use plain::Screen;

/// Straight from the planes with OpenGL ES 3: colours are converted on the GPU.
#[cfg(target_os = "android")]
mod gl {
    use super::*;
    use eframe::egui_glow::CallbackFn;
    use eframe::glow::{self, HasContext, PixelUnpackData};

    #[derive(Default)]
    pub struct Screen(Arc<Mutex<State>>);

    #[derive(Default)]
    struct State {
        program: Option<glow::Program>,
        vao: Option<glow::VertexArray>,
        textures: Option<[glow::Texture; 2]>,
        size: (u32, u32),
        color: [f32; 7],
        broken: bool,
    }

    const VERTEX: &str = "#version 300 es
        uniform vec4 part; out vec2 at;
        void main() {
            vec2 p = vec2(float(gl_VertexID & 1), float(gl_VertexID >> 1));
            at = mix(part.xy, part.zw, p);
            gl_Position = vec4(p.x * 2.0 - 1.0, 1.0 - p.y * 2.0, 0.0, 1.0);
        }";
    const FRAGMENT: &str = "#version 300 es
        precision highp float;
        uniform sampler2D luma; uniform sampler2D chroma; uniform float c[7];
        in vec2 at; out vec4 color;
        void main() {
            float y = (texture(luma, at).r - c[1]) * c[0];
            vec2 uv = (texture(chroma, at).rg - 128.0 / 255.0) * c[2];
            color = vec4(y + c[3] * uv.y, y - c[4] * uv.x - c[5] * uv.y, y + c[6] * uv.x, 1.0);
        }";

    impl Screen {
        /// Draw the `part` (0..1) of the newest picture that shows in `area`.
        pub fn draw(&mut self, ui: &egui::Ui, slot: &Arc<Slot>, area: Rect, part: Rect) {
            let (state, slot) = (self.0.clone(), slot.clone());
            let f = CallbackFn::new(move |_, painter| {
                let mut s = state.lock().unwrap();
                if s.broken {
                    return;
                }
                if let Err(e) = unsafe { s.paint(painter.gl(), &slot, part) } {
                    slot.note(format!("drawing the picture: {e}"));
                    s.broken = true;
                }
            });
            ui.painter().add(egui::PaintCallback { rect: area, callback: Arc::new(f) });
        }
    }

    impl State {
        unsafe fn setup(&mut self, gl: &glow::Context) -> Result<glow::Program, String> {
            if let Some(p) = self.program {
                return Ok(p);
            }
            unsafe {
                let program = gl.create_program()?;
                for (kind, source) in [(glow::VERTEX_SHADER, VERTEX), (glow::FRAGMENT_SHADER, FRAGMENT)] {
                    let sh = gl.create_shader(kind)?;
                    gl.shader_source(sh, source);
                    gl.compile_shader(sh);
                    if !gl.get_shader_compile_status(sh) {
                        return Err(gl.get_shader_info_log(sh));
                    }
                    gl.attach_shader(program, sh);
                }
                gl.link_program(program);
                if !gl.get_program_link_status(program) {
                    return Err(gl.get_program_info_log(program));
                }
                self.vao = Some(gl.create_vertex_array()?);
                self.program = Some(program);
                Ok(program)
            }
        }

        unsafe fn upload(&mut self, gl: &glow::Context, p: &Picture) -> Result<(), String> {
            // Internal format, format, size, pixels in a row, bytes in a pixel.
            let planes = [
                (glow::R8, glow::RED, p.width, p.height, p.y_stride, 1, &p.y),
                (glow::RG8, glow::RG, p.width.div_ceil(2), p.height.div_ceil(2), p.uv_stride / 2, 2, &p.uv),
            ];
            let fresh = self.textures.is_none() || self.size != (p.width, p.height);
            unsafe {
                if fresh {
                    for t in self.textures.take().into_iter().flatten() {
                        gl.delete_texture(t);
                    }
                    self.textures = Some([gl.create_texture()?, gl.create_texture()?]);
                    self.size = (p.width, p.height);
                }
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
                for (t, (inner, format, w, h, row, bytes, data)) in self.textures.unwrap().into_iter().zip(planes) {
                    if data.len() < (row * (h as usize - 1) + w as usize) * bytes {
                        return Err("the decoder's picture is too short".into());
                    }
                    gl.bind_texture(glow::TEXTURE_2D, Some(t));
                    if fresh {
                        gl.tex_storage_2d(glow::TEXTURE_2D, 1, inner, w as i32, h as i32);
                        for (k, v) in [
                            (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
                            (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                            (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                            (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
                        ] {
                            gl.tex_parameter_i32(glow::TEXTURE_2D, k, v as i32);
                        }
                    }
                    gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, row as i32);
                    let data = PixelUnpackData::Slice(Some(data));
                    gl.tex_sub_image_2d(glow::TEXTURE_2D, 0, 0, 0, w as i32, h as i32, format, glow::UNSIGNED_BYTE, data);
                }
                gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
            }
            self.color = coefficients(p.matrix, p.full_range);
            Ok(())
        }

        unsafe fn paint(&mut self, gl: &glow::Context, slot: &Slot, part: Rect) -> Result<(), String> {
            unsafe {
                // Anything left from before isn't ours.
                gl.get_error();
                gl.active_texture(glow::TEXTURE0);
                let program = self.setup(gl)?;
                if let Some(p) = slot.take() {
                    let r = self.upload(gl, &p);
                    slot.give_back(p);
                    r?;
                }
                let Some([luma, chroma]) = self.textures else { return Ok(()) };
                gl.use_program(Some(program));
                gl.bind_vertex_array(self.vao);
                gl.disable(glow::BLEND);
                gl.bind_texture(glow::TEXTURE_2D, Some(luma));
                gl.active_texture(glow::TEXTURE1);
                gl.bind_texture(glow::TEXTURE_2D, Some(chroma));
                let at = |name| gl.get_uniform_location(program, name);
                gl.uniform_1_i32(at("luma").as_ref(), 0);
                gl.uniform_1_i32(at("chroma").as_ref(), 1);
                gl.uniform_1_f32_slice(at("c").as_ref(), &self.color);
                gl.uniform_4_f32(at("part").as_ref(), part.min.x, part.min.y, part.max.x, part.max.y);
                gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                // Leave things as egui expects them.
                gl.bind_texture(glow::TEXTURE_2D, None);
                gl.active_texture(glow::TEXTURE0);
                gl.bind_vertex_array(None);
                match gl.get_error() {
                    glow::NO_ERROR => slot.drew(),
                    e => slot.note(format!("drawing the picture: OpenGL error {e:#x}")),
                }
            }
            Ok(())
        }
    }
}

/// The desktop test window: colours converted by the CPU, good enough to work
/// on everything around the picture.
#[cfg(not(target_os = "android"))]
mod plain {
    use super::*;

    #[derive(Default)]
    pub struct Screen(Option<egui::TextureHandle>);

    impl Screen {
        /// Draw the `part` (0..1) of the newest picture that shows in `area`.
        pub fn draw(&mut self, ui: &egui::Ui, slot: &Arc<Slot>, area: Rect, part: Rect) {
            if let Some(p) = slot.take() {
                let image = rgb(&p);
                slot.give_back(p);
                match &mut self.0 {
                    Some(t) => t.set(image, egui::TextureOptions::LINEAR),
                    None => self.0 = Some(ui.ctx().load_texture("picture", image, egui::TextureOptions::LINEAR)),
                }
            }
            if let Some(t) = &self.0 {
                ui.painter().image(t.id(), area, part, egui::Color32::WHITE);
                slot.drew();
            }
        }
    }

    fn rgb(p: &Picture) -> egui::ColorImage {
        let c = coefficients(p.matrix, p.full_range);
        let mut out = Vec::with_capacity((p.width * p.height) as usize);
        for row in 0..p.height as usize {
            for col in 0..p.width as usize {
                let y = (p.y[row * p.y_stride + col] as f32 / 255.0 - c[1]) * c[0];
                let at = row / 2 * p.uv_stride + col / 2 * 2;
                let [cb, cr] = [p.uv[at], p.uv[at + 1]].map(|v| (v as f32 - 128.0) / 255.0 * c[2]);
                let [r, g, b] = [y + c[3] * cr, y - c[4] * cb - c[5] * cr, y + c[6] * cb].map(|v| (v * 255.0).round() as u8);
                out.push(egui::Color32::from_rgb(r, g, b));
            }
        }
        egui::ColorImage::new([p.width as usize, p.height as usize], out)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn smooth_video_keeps_one_in_hand() {
            let p = |n| Picture { capture_us: n, width: 0, height: 0, y: vec![], y_stride: 0, uv: vec![], uv_stride: 0, matrix: ColorMatrix::Bt709, full_range: false };
            let next = |s: &Slot| s.take().map(|p| p.capture_us);
            let s = Slot::default();
            (1..=3).for_each(|n| s.put(p(n)));
            assert_eq!((next(&s), next(&s), s.wait()), (Some(3), None, None));

            s.space(Some(Duration::from_secs(5)));
            (4..=5).for_each(|n| s.put(p(n)));
            assert_eq!((next(&s), next(&s)), (Some(4), None));
            assert!(s.wait().is_some_and(|w| w > Duration::from_secs(4)));
            // More than it keeps: the oldest go.
            (6..=9).for_each(|n| s.put(p(n)));
            s.space(None);
            assert_eq!(next(&s), Some(7));
        }

        #[test]
        fn colours() {
            let p = |y, cb, cr, matrix| Picture {
                capture_us: 0,
                width: 2,
                height: 2,
                y: vec![y; 4],
                y_stride: 2,
                uv: vec![cb, cr],
                uv_stride: 2,
                matrix,
                full_range: false,
            };
            let near = |p: Picture, want: [u8; 3]| {
                let got = rgb(&p).pixels[0].to_array();
                assert!((0..3).all(|i| got[i].abs_diff(want[i]) <= 2), "{got:?} {want:?}");
            };
            near(p(235, 128, 128, ColorMatrix::Bt709), [255; 3]);
            near(p(16, 128, 128, ColorMatrix::Bt709), [0; 3]);
            near(p(81, 90, 240, ColorMatrix::Bt601), [255, 0, 0]);
        }
    }
}
