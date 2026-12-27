//! The app's skinned control library, drawn on egui's painter: near-black
//! surfaces, white "gloss" gradients over the top half of controls, 1px black
//! outlines with faint white inner highlights, chipped corners, and a title
//! bar with angled corner tabs.
//!
//! GDI+ → egui mapping:
//! - `LinearGradientBrush` / `ColorBlend` → [`Mesh`] with per-vertex colours
//! - `DrawBorders(pen, inset)` → 1 px `rect_stroke` at that inset
//! - `DrawCorners` → single-pixel fills in each corner
//! - corner-tab `GraphicsPath` → convex polygons, gradient filled per vertex
//!
//! Built-in egui widgets can't take gradients, so the themed controls below
//! paint what the original `PaintHook`s did; global [`Visuals`] carry the
//! palette for everything else (sliders, scrollbars, tooltips).

pub mod account;
pub mod auto;
pub mod computer;
pub mod edit;
pub mod icon;
pub mod menu;
pub mod modal;
pub mod transfers;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use egui::{
    pos2, vec2, Color32, CornerRadius, CursorIcon, FontFamily, FontId, Galley, Mesh, Painter, Pos2, Rect, Response, RichText,
    Sense, Shape, Stroke, StrokeKind, TextStyle, Ui, ViewportCommand, Visuals,
};

// ---------------------------------------------------------------- palette

const fn g(v: u8) -> Color32 {
    Color32::from_rgb(v, v, v)
}

/// Form/back colour (DeumosTheme.BackColor).
pub const BACK: Color32 = g(14);
/// Group box fill.
pub const FILL: Color32 = g(20);
/// Text box background.
pub const FIELD: Color32 = g(7);
const OUTLINE: Color32 = Color32::BLACK;
const EDGE: Color32 = g(32);
const BORDER: Color32 = g(45);

pub const TEXT: Color32 = Color32::WHITE;
pub const MUTED: Color32 = g(140);
/// Deumos is monochrome; "accent" is plain white.
pub const ACCENT: Color32 = Color32::from_rgb(235, 235, 235);
// Status colours, desaturated to sit in the grey palette.
pub const GOOD: Color32 = Color32::from_rgb(120, 200, 140);
pub const WARN: Color32 = Color32::from_rgb(225, 180, 95);
pub const BAD: Color32 = Color32::from_rgb(225, 105, 100);

fn white(a: u8) -> Color32 {
    Color32::from_white_alpha(a)
}
fn black(a: u8) -> Color32 {
    Color32::from_black_alpha(a)
}

// ---------------------------------------------------------------- text

/// EXE Pixel Perfect (by Gazbriel), a pixel font on a 16 px em: sharp at
/// exactly 16 and 32 px (one font pixel per screen pixel, or two). Other
/// sizes smear.
const FONT: &[u8] = include_bytes!("../assets/fonts/EXEPixelPerfect.ttf");
/// Everyday text, labels and buttons.
pub const BODY: f32 = 16.0;
/// Secondary text (the font has no smaller sharp size).
pub const SMALL: f32 = 16.0;
/// Titles, tabs, card headings.
pub const TITLE: f32 = 16.0;
/// Big text (monitor tiles).
pub const LARGE: f32 = 32.0;

/// Where capitals start below the top of a line, and how tall they are, in
/// em: 4 and 7 font pixels on the 16-pixel em.
const CAP_TOP: f32 = 4.0 / 16.0;
const CAP_HEIGHT: f32 = 7.0 / 16.0;

/// Top of a line of `size` text whose capitals sit centred between `top` and
/// `bottom` (centring the whole line box looks off: the space above capitals
/// and below the baseline differ). Whole pixels, so the pixel font stays sharp.
fn text_top(top: f32, bottom: f32, size: f32) -> f32 {
    (top + (bottom - top - CAP_HEIGHT * size) / 2.0 - CAP_TOP * size).round()
}

/// Use the pixel font everywhere, with egui's own fonts behind it for
/// characters it doesn't have (it's ASCII only: "…", "·", "›" and so on).
fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    // Its ascent (682/1024 em) isn't on the 64-unit pixel grid, so the
    // baseline would fall part-way through a pixel and blur every line:
    // moving the glyphs down 22/1024 em puts it on a whole pixel at 16 and 32.
    let tweak = egui::FontTweak { y_offset_factor: 22.0 / 1024.0, ..Default::default() };
    fonts.font_data.insert("pixel".into(), Arc::new(egui::FontData::from_static(FONT).tweak(tweak)));
    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        fonts.families.entry(family).or_default().insert(0, "pixel".into());
    }
    ctx.set_fonts(fonts);
}

// ---------------------------------------------------------------- touch

static TOUCH: AtomicBool = AtomicBool::new(false);

/// Where menus and questions may go, if not the whole window: a phone's bars
/// and keyboard cover some of it. Set every frame.
pub fn set_safe_area(ctx: &egui::Context, area: Rect) {
    ctx.data_mut(|d| d.insert_temp(egui::Id::unique("om-safe-area"), area));
}

pub(crate) fn safe_area(ctx: &egui::Context) -> Rect {
    ctx.data(|d| d.get_temp(egui::Id::unique("om-safe-area"))).unwrap_or(ctx.content_rect())
}

/// For phones: controls are big enough for a thumb, and lines are as thick as
/// the font's pixels, so the whole skin is scaled up together. Call
/// `whole_pixels` every frame too.
pub fn use_touch() {
    TOUCH.store(true, Ordering::Relaxed);
}

pub fn touch() -> bool {
    TOUCH.load(Ordering::Relaxed)
}

/// Height of a button meant for a thumb.
pub const TOUCH_H: f32 = 46.0;

/// Scale to a whole number of screen pixels per point, which the pixel font
/// needs to stay sharp (phones have scales such as 2.625).
pub fn whole_pixels(ctx: &egui::Context) {
    let native = ctx.native_pixels_per_point().unwrap_or(1.0);
    let width = ctx.content_rect().width() * ctx.pixels_per_point();
    let mut scale = native.round().max(1.0);
    // Never so big that a narrow screen can't fit a row.
    while scale > 1.0 && width / scale < 320.0 {
        scale -= 1.0;
    }
    if (ctx.pixels_per_point() - scale).abs() > 0.001 {
        ctx.set_zoom_factor(scale / native);
    }
}

// ---------------------------------------------------------------- global style

pub fn apply(ctx: &egui::Context) {
    install_fonts(ctx);
    let mut v = Visuals::dark();
    v.panel_fill = BACK;
    v.window_fill = FILL;
    v.extreme_bg_color = FIELD;
    v.faint_bg_color = FILL;
    v.code_bg_color = FIELD;
    v.window_stroke = Stroke::new(1.0, OUTLINE);
    v.window_corner_radius = CornerRadius::ZERO;
    v.menu_corner_radius = CornerRadius::ZERO;
    v.selection.bg_fill = g(70);
    v.selection.stroke = Stroke::new(1.0, TEXT);
    v.hyperlink_color = ACCENT;
    for (w, fill) in [
        (&mut v.widgets.noninteractive, FILL),
        (&mut v.widgets.inactive, g(24)),
        (&mut v.widgets.hovered, g(30)),
        (&mut v.widgets.active, g(41)),
        (&mut v.widgets.open, g(30)),
    ] {
        w.bg_fill = fill;
        w.weak_bg_fill = fill;
        w.corner_radius = CornerRadius::ZERO;
        w.bg_stroke = Stroke::new(1.0, OUTLINE);
        w.fg_stroke.color = TEXT;
    }
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, EDGE);
    v.widgets.noninteractive.fg_stroke.color = g(215);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, g(62));
    ctx.options_mut(|o| {
        o.theme_preference = egui::ThemePreference::Dark;
        if touch() {
            // How long a finger is held to open a menu.
            o.input_options.max_click_duration = 0.5;
        }
    });
    ctx.set_visuals_of(egui::Theme::Dark, v);

    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = vec2(8.0, 7.0);
        s.spacing.button_padding = vec2(10.0, 4.0);
        s.spacing.interact_size.y = 24.0;
        s.text_styles = [
            (TextStyle::Heading, FontId::new(LARGE, FontFamily::Proportional)),
            (TextStyle::Body, FontId::new(BODY, FontFamily::Proportional)),
            (TextStyle::Button, FontId::new(BODY, FontFamily::Proportional)),
            (TextStyle::Small, FontId::new(SMALL, FontFamily::Proportional)),
            (TextStyle::Monospace, FontId::new(BODY, FontFamily::Monospace)),
        ]
        .into();
    });
}

// ---------------------------------------------------------------- drawing primitives

/// Collects shapes, so chrome can be painted *behind* content laid out first.
struct Canvas {
    shapes: Vec<Shape>,
    /// The width of the skin's lines: one physical pixel, in points (or one
    /// of the font's pixels with `use_touch`).
    one: f32,
}

impl Canvas {
    fn new(ui: &Ui) -> Self {
        Self { shapes: Vec::new(), one: if touch() { 1.0 } else { 1.0 / ui.ctx().pixels_per_point() } }
    }

    fn add(&mut self, s: impl Into<Shape>) {
        self.shapes.push(s.into());
    }

    /// Round a rect to whole physical pixels. GDI always drew on the pixel grid;
    /// egui lays out at fractional positions, which smears 1 px borders across
    /// two rows and lets fills peek out past them.
    fn snap(&self, r: Rect) -> Rect {
        let s = |v: f32| (v / self.one).round() * self.one;
        Rect::from_min_max(pos2(s(r.left()), s(r.top())), pos2(s(r.right()), s(r.bottom())))
    }

    fn fill(&mut self, r: Rect, c: Color32) {
        let r = self.snap(r);
        self.add(Shape::rect_filled(r, 0.0, c));
    }

    fn text(&mut self, pos: Pos2, galley: Arc<Galley>, c: Color32) {
        self.add(Shape::galley(pos, galley, c));
    }

    /// `LinearGradientBrush(..., 90°)`: top colour to bottom colour.
    fn vgrad(&mut self, r: Rect, top: Color32, bottom: Color32) {
        let r = self.snap(r);
        if r.width() <= 0.0 || r.height() <= 0.0 {
            return;
        }
        let mut m = Mesh::default();
        m.colored_vertex(r.left_top(), top);
        m.colored_vertex(r.right_top(), top);
        m.colored_vertex(r.right_bottom(), bottom);
        m.colored_vertex(r.left_bottom(), bottom);
        m.add_triangle(0, 1, 2);
        m.add_triangle(0, 2, 3);
        self.add(Shape::mesh(m));
    }

    /// Horizontal `ColorBlend`: colours at fractional positions across the rect.
    fn hblend(&mut self, r: Rect, stops: &[(f32, Color32)]) {
        let r = self.snap(r);
        let mut m = Mesh::default();
        for (i, &(t, c)) in stops.iter().enumerate() {
            let x = r.left() + r.width() * t;
            m.colored_vertex(pos2(x, r.top()), c);
            m.colored_vertex(pos2(x, r.bottom()), c);
            if i > 0 {
                let b = i as u32 * 2;
                m.add_triangle(b - 2, b, b + 1);
                m.add_triangle(b - 2, b + 1, b - 1);
            }
        }
        self.add(Shape::mesh(m));
    }

    /// `DrawBorders(pen, inset)`: a 1 px outline `inset` pixels inside `r`.
    fn border(&mut self, r: Rect, c: Color32, inset_px: f32) {
        let r = self.snap(r);
        let one = self.one;
        self.add(Shape::rect_stroke(r.shrink(inset_px * one), 0.0, Stroke::new(one, c), StrokeKind::Inside));
    }

    /// `DrawCorners(color, r)`: chip a single pixel off each corner.
    fn corners(&mut self, r: Rect, c: Color32) {
        let r = self.snap(r);
        let one = self.one;
        for at in [r.left_top(), pos2(r.right() - one, r.top()), pos2(r.left(), r.bottom() - one), r.right_bottom() - vec2(one, one)] {
            self.fill(Rect::from_min_size(at, vec2(one, one)), c);
        }
    }

    /// A 1 px horizontal line.
    fn hline(&mut self, x0: f32, x1: f32, y: f32, c: Color32) {
        self.fill(Rect::from_min_max(pos2(x0, y), pos2(x1, y + self.one)), c);
    }

    /// Convex polygon with a vertical gradient between `y0` (top) and `y1`.
    fn poly_vgrad(&mut self, pts: &[Pos2], y0: f32, y1: f32, top: Color32, bottom: Color32) {
        let mut m = Mesh::default();
        for &q in pts {
            m.colored_vertex(q, lerp_color(top, bottom, ((q.y - y0) / (y1 - y0)).clamp(0.0, 1.0)));
        }
        for i in 1..pts.len() as u32 - 1 {
            m.add_triangle(0, i, i + 1);
        }
        self.add(Shape::mesh(m));
    }

    /// Ellipse with a vertical gradient (radio buttons).
    fn ellipse_vgrad(&mut self, r: Rect, top: Color32, bottom: Color32) {
        let (c, rx, ry) = (r.center(), r.width() / 2.0, r.height() / 2.0);
        let col = |y: f32| lerp_color(top, bottom, ((y - r.top()) / r.height().max(0.001)).clamp(0.0, 1.0));
        let mut m = Mesh::default();
        m.colored_vertex(c, col(c.y));
        const N: u32 = 32;
        for i in 0..=N {
            let a = i as f32 / N as f32 * std::f32::consts::TAU;
            let q = pos2(c.x + rx * a.cos(), c.y + ry * a.sin());
            m.colored_vertex(q, col(q.y));
            if i > 0 {
                m.add_triangle(0, i, i + 1);
            }
        }
        self.add(Shape::mesh(m));
    }

    /// Paint now, on top of what's already there.
    fn paint(self, p: &Painter) {
        p.extend(self.shapes);
    }

    /// Paint into a slot reserved earlier, i.e. behind later content.
    fn paint_at(self, p: &Painter, slot: egui::layers::ShapeIdx) {
        p.set(slot, Shape::Vec(self.shapes));
    }
}

/// Clip a convex polygon to y <= `max_y` (Sutherland–Hodgman, one edge).
fn clip_below(pts: &[Pos2], max_y: f32) -> Vec<Pos2> {
    let mut out = Vec::new();
    for i in 0..pts.len() {
        let (a, b) = (pts[i], pts[(i + 1) % pts.len()]);
        let (ain, bin) = (a.y <= max_y, b.y <= max_y);
        if ain {
            out.push(a);
        }
        if ain != bin {
            let t = (max_y - a.y) / (b.y - a.y);
            out.push(pos2(a.x + (b.x - a.x) * t, max_y));
        }
    }
    out
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_premultiplied(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()), l(a.a(), b.a()))
}

fn centroid(pts: &[Pos2]) -> Pos2 {
    let s = pts.iter().fold(vec2(0.0, 0.0), |a, p| a + p.to_vec2());
    (s / pts.len() as f32).to_pos2()
}

fn layout(ui: &Ui, text: &str, size: f32, c: Color32) -> Arc<Galley> {
    ui.painter().layout_no_wrap(text.to_string(), FontId::proportional(size), c)
}

/// Text with the theme's 1 px black drop shadow.
fn shadow_text(cv: &mut Canvas, ui: &Ui, pos: Pos2, text: &str, size: f32, c: Color32) {
    cv.text(pos + vec2(1.0, 1.0), layout(ui, text, size, Color32::BLACK), Color32::BLACK);
    cv.text(pos, layout(ui, text, size, c), c);
}

// ---------------------------------------------------------------- button

fn paint_button(cv: &mut Canvas, r: Rect, hovered: bool, down: bool, parent_bg: Color32) {
    paint_button_state(cv, r, hovered, down, false, parent_bg)
}

/// `latched`: a toggle that stays on. The original's pressed gradient is too
/// subtle to read as "selected", so latched buttons get a brighter well and rim.
fn paint_button_state(cv: &mut Canvas, r: Rect, hovered: bool, down: bool, latched: bool, parent_bg: Color32) {
    let one = cv.one;
    cv.fill(r, BACK);
    if latched {
        cv.vgrad(r, g(20), g(58));
    } else if down {
        cv.vgrad(r, g(14), g(41));
    } else if hovered {
        cv.fill(r, white(5));
    }
    // Gloss over the top half, highlight line, inner highlight, border, chipped corners.
    cv.vgrad(Rect::from_min_max(r.min, pos2(r.right(), r.top() + (r.height() / 2.0).floor())), white(30), white(5));
    cv.hline(r.left(), r.right(), r.top() + one, g(62));
    cv.border(r, white(if latched { 45 } else { 15 }), 1.0);
    cv.border(r, OUTLINE, 0.0);
    cv.corners(r.shrink(one), g(16));
    cv.corners(r, parent_bg);
}

fn button_impl(ui: &mut Ui, text: &str, pad: egui::Vec2, size: f32, on: bool) -> Response {
    let tsize = layout(ui, text, size, TEXT).size();
    let want = vec2(tsize.x + pad.x * 2.0, (tsize.y + pad.y * 2.0).max(22.0));
    button_sized(ui, text, want, size, on, None)
}

/// A thumb-sized button of a given width. `color` tints the text (a warning
/// for things that can't be undone).
pub fn touch_button(ui: &mut Ui, text: &str, width: f32, on: bool, color: Option<Color32>) -> Response {
    button_sized(ui, text, vec2(width.floor(), TOUCH_H), BODY, on, color)
}

/// A button of a given width, as tall as suits a mouse or a thumb.
pub fn wide_button(ui: &mut Ui, text: &str, width: f32, color: Option<Color32>) -> Response {
    button_sized(ui, text, vec2(width.floor(), if touch() { TOUCH_H } else { 26.0 }), BODY, false, color)
}

fn button_sized(ui: &mut Ui, text: &str, want: egui::Vec2, size: f32, on: bool, tint: Option<Color32>) -> Response {
    let tsize = layout(ui, text, size, TEXT).size();
    let (rect, resp) = ui.allocate_exact_size(want, Sense::click());
    auto::record(ui, "button", text, if on { "on" } else { "" }, rect);
    if ui.is_rect_visible(rect) {
        let enabled = ui.is_enabled();
        let mut cv = Canvas::new(ui);
        let down = enabled && resp.is_pointer_button_down_on();
        paint_button_state(&mut cv, rect, enabled && resp.hovered(), down, on, ui.visuals().panel_fill);
        let color = if !enabled {
            g(110)
        } else if let Some(c) = tint {
            c
        } else if on {
            TEXT
        } else {
            g(200)
        };
        let tpos = pos2((rect.center().x - tsize.x / 2.0).round(), text_top(rect.top(), rect.bottom(), size));
        shadow_text(&mut cv, ui, tpos, text, size, color);
        cv.paint(ui.painter());
    }
    if resp.hovered() && ui.is_enabled() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp
}

/// DeumosButton.
pub fn button(ui: &mut Ui, text: &str) -> Response {
    button_impl(ui, text, vec2(12.0, 5.0), BODY, false)
}

pub fn small_button(ui: &mut Ui, text: &str) -> Response {
    button_impl(ui, text, vec2(8.0, 3.0), BODY, false)
}

/// A button that stays "pressed" while `on` (mute, game mode).
pub fn toggle(ui: &mut Ui, on: bool, text: &str) -> Response {
    button_impl(ui, text, vec2(12.0, 5.0), BODY, on)
}

/// Large toggle tile (monitor numbers).
pub fn tile(ui: &mut Ui, on: bool, text: &str) -> Response {
    button_impl(ui, text, vec2(20.0, 10.0), LARGE, on)
}

// ---------------------------------------------------------------- checkbox / radio

const FIELD_PX: f32 = 16.0;

/// Allocates the 16 px field plus label; returns (field rect, response, canvas with label drawn).
fn boxed_label(ui: &mut Ui, text: &str) -> (Rect, Response, Canvas) {
    let tsize = layout(ui, text, BODY, TEXT).size();
    let w = FIELD_PX + if text.is_empty() { 0.0 } else { 6.0 + tsize.x };
    let (rect, resp) = ui.allocate_exact_size(vec2(w, FIELD_PX.max(tsize.y)), Sense::click());
    let mut cv = Canvas::new(ui);
    if !text.is_empty() {
        let color = if ui.is_enabled() { TEXT } else { g(110) };
        cv.text(pos2(rect.left() + FIELD_PX + 6.0, text_top(rect.top(), rect.bottom(), BODY)), layout(ui, text, BODY, color), color);
    }
    let field = Rect::from_min_size(pos2(rect.left(), (rect.center().y - FIELD_PX / 2.0).round()), vec2(FIELD_PX, FIELD_PX));
    if resp.hovered() && ui.is_enabled() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    (field, resp, cv)
}

/// DeumosCheckBox. A checked box shows a lit field (plus a small mark so it
/// reads at a glance on high-DPI screens).
pub fn checkbox(ui: &mut Ui, checked: &mut bool, text: &str) -> Response {
    let (b, mut resp, mut cv) = boxed_label(ui, text);
    if resp.clicked() {
        *checked = !*checked;
        resp.mark_changed();
    }
    auto::record(ui, "checkbox", text, if *checked { "checked" } else { "unchecked" }, resp.rect);
    let bg = ui.visuals().panel_fill;
    let inner = b.shrink(2.0 * cv.one);
    cv.fill(b, bg);
    cv.border(b, g(26), 1.0);
    cv.vgrad(Rect::from_min_max(b.min, pos2(b.right(), b.top() + FIELD_PX / 2.0)), white(35), white(5));
    if *checked {
        cv.vgrad(inner, Color32::TRANSPARENT, white(40));
        cv.fill(inner.shrink(3.0), white(150));
    } else {
        cv.vgrad(inner, g(8), g(16));
    }
    if resp.hovered() && ui.is_enabled() {
        cv.fill(b, white(5));
    }
    cv.border(b, OUTLINE, 2.0);
    cv.border(b, OUTLINE, 0.0);
    cv.corners(b, bg);
    cv.paint(ui.painter());
    resp
}

/// DeumosRadioButton.
pub fn radio(ui: &mut Ui, selected: bool, text: &str) -> Response {
    let (b, resp, mut cv) = boxed_label(ui, text);
    auto::record(ui, "radio", text, if selected { "selected" } else { "" }, resp.rect);
    let f = FIELD_PX;
    cv.ellipse_vgrad(Rect::from_min_size(b.min + vec2(4.0, 2.0), vec2(f - 8.0, f / 2.0 - 1.0)), white(38), white(5));
    let inner = Rect::from_min_size(b.min + vec2(2.0, 2.0), vec2(f - 4.0, f - 4.0));
    if selected {
        cv.ellipse_vgrad(inner, Color32::TRANSPARENT, white(40));
        cv.add(Shape::circle_filled(inner.center(), 3.0, white(170)));
    } else {
        cv.ellipse_vgrad(inner, g(8), g(16));
    }
    if resp.hovered() && ui.is_enabled() {
        cv.add(Shape::circle_filled(inner.center(), inner.width() / 2.0, white(5)));
    }
    cv.add(Shape::circle_stroke(inner.center(), inner.width() / 2.0, Stroke::new(1.0, OUTLINE)));
    cv.add(Shape::circle_stroke(b.center(), (f - 2.0) / 2.0, Stroke::new(1.0, white(15))));
    cv.paint(ui.painter());
    resp
}

/// Pick one of several values with radio buttons.
pub fn radio_value<T: PartialEq>(ui: &mut Ui, current: &mut T, value: T, text: &str) -> Response {
    let mut r = radio(ui, *current == value, text);
    if r.clicked() && *current != value {
        *current = value;
        r.mark_changed();
    }
    r
}

// ---------------------------------------------------------------- slider

/// A slider drawn as a DeumosProgressBar (sunken track, glossy grey fill) with
/// a small Deumos-button thumb. `fmt` renders the value shown to the right.
pub fn slider<T: egui::emath::Numeric>(
    ui: &mut Ui,
    value: &mut T,
    range: std::ops::RangeInclusive<T>,
    step: f64,
    width: f32,
    fmt: impl Fn(T) -> String,
) -> Response {
    // Own row, so it also works inside a Grid (which forbids add_space).
    ui.horizontal(|ui| slider_row(ui, value, range, step, width, fmt)).inner
}

/// Whether a drag that began on a slider moves it. A finger going up or down
/// scrolls the page instead, as it does from anywhere else.
fn slides(ui: &Ui, resp: &Response) -> bool {
    if !touch() {
        return true;
    }
    let way = resp.id.with("way");
    if resp.drag_started() {
        ui.data_mut(|d| d.remove::<bool>(way));
    }
    let known = ui.data(|d| d.get_temp::<bool>(way));
    let across = known.or_else(|| {
        let gone = ui.input(|i| i.pointer.interact_pos().zip(i.pointer.press_origin())).map_or(egui::Vec2::ZERO, |(now, from)| now - from);
        (gone.length() > 6.0).then_some(gone.x.abs() > gone.y.abs())
    });
    let Some(across) = across else { return false };
    if !across {
        // All of it, once it's clear.
        let gone = if known.is_none() { resp.total_drag_delta().unwrap_or_default() } else { resp.drag_delta() };
        ui.scroll_with_delta_animation(vec2(0.0, gone.y), egui::style::ScrollAnimation::none());
    }
    ui.data_mut(|d| d.insert_temp(way, across));
    across
}

fn slider_row<T: egui::emath::Numeric>(
    ui: &mut Ui,
    value: &mut T,
    range: std::ops::RangeInclusive<T>,
    step: f64,
    width: f32,
    fmt: impl Fn(T) -> String,
) -> Response {
    let (lo, hi) = (range.start().to_f64(), range.end().to_f64());
    let (rect, mut resp) = ui.allocate_exact_size(vec2(width, 20.0), Sense::click_and_drag());
    if let (true, Some(p)) = (resp.clicked() || resp.dragged() && slides(ui, &resp), resp.interact_pointer_pos()) {
        let t = ((p.x - rect.left() - 3.0) / (rect.width() - 6.0)).clamp(0.0, 1.0) as f64;
        let mut v = lo + t * (hi - lo);
        if step > 0.0 {
            v = (v / step).round() * step;
        }
        let v = T::from_f64(v.clamp(lo, hi));
        if v.to_f64() != value.to_f64() {
            *value = v;
            resp.mark_changed();
        }
    }
    if resp.hovered() || resp.dragged() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    let track = Rect::from_min_max(pos2(rect.left(), rect.top() + 3.0), pos2(rect.right(), rect.bottom() - 3.0));
    let t = ((value.to_f64() - lo) / (hi - lo).max(f64::EPSILON)).clamp(0.0, 1.0) as f32;
    let mut cv = Canvas::new(ui);
    let one = cv.one;
    let h = track.height();
    cv.fill(track, g(18));
    cv.vgrad(Rect::from_min_max(track.min, pos2(track.right(), track.top() + (h / 2.0).floor())), white(30), white(5));
    cv.vgrad(track.shrink(2.0 * one), g(2), g(8));
    cv.border(track, OUTLINE, 2.0);
    let fill_w = ((track.width() - 6.0 * one) * t).round();
    if fill_w > 0.0 {
        let bar = Rect::from_min_size(track.min + vec2(3.0 * one, 3.0 * one), vec2(fill_w, h - 6.0 * one));
        cv.vgrad(bar, g(38), g(52));
        cv.border(bar, white(16), 0.0);
        cv.vgrad(Rect::from_min_max(bar.min, pos2(bar.right(), track.top() + (h / 2.0).floor())), white(32), white(12));
    }
    cv.border(track, OUTLINE, 0.0);
    cv.corners(track, ui.visuals().panel_fill);
    // Thumb.
    let tx = (track.left() + 3.0 + (track.width() - 6.0) * t).round();
    let thumb = Rect::from_center_size(pos2(tx, rect.center().y), vec2(9.0, rect.height()));
    paint_button(&mut cv, thumb, resp.hovered(), resp.dragged(), ui.visuals().panel_fill);
    cv.paint(ui.painter());

    let label = fmt(*value);
    auto::record(ui, "slider", "", &label, rect);
    ui.add_space(4.0);
    ui.label(RichText::new(label).color(TEXT));
    resp
}

// ---------------------------------------------------------------- scroll area

/// Width of the themed scroll bar, and the gap between it and the content.
const SCROLL_BAR: f32 = 16.0;
const SCROLL_GAP: f32 = 8.0;

/// A vertical scroll area with a scroll bar in the theme: a sunken track (like
/// the slider's) and a raised Deumos-button thumb, kept `SCROLL_GAP` away from
/// the content. The bar only shows when there's something to scroll; then the
/// content gives up the bar's width, otherwise it has the full width. The
/// wheel and touchpad scroll as usual; the thumb drags and the track pages.
pub fn scroll_area<R>(ui: &mut Ui, id_salt: &str, add: impl FnOnce(&mut Ui) -> R) -> R {
    scroll_area_sized(ui, id_salt, add).0
}

/// `scroll_area`, also returning the height of everything inside it (for
/// windows that size themselves to their content).
pub fn scroll_area_sized<R>(ui: &mut Ui, id_salt: &str, add: impl FnOnce(&mut Ui) -> R) -> (R, f32) {
    let outer = ui.available_rect_before_wrap();
    let id = ui.make_persistent_id(("deumos-scroll", id_salt));
    let set_id = id.with("set");
    let grab_id = id.with("grab");
    let shown_id = id.with("shown");
    // An offset our own bar asked for last frame.
    let want: Option<f32> = ui.data_mut(|d| d.remove_temp(set_id));
    // Whether the content overflowed last time (decides the width now).
    let shown: bool = ui.data(|d| d.get_temp(shown_id)).unwrap_or(false);

    let reserve = if shown { SCROLL_BAR + SCROLL_GAP } else { 0.0 };
    let content = Rect::from_min_max(outer.min, pos2(outer.right() - reserve, outer.bottom()));
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(content).layout(*ui.layout()));
    let mut area = egui::ScrollArea::vertical()
        .id_salt(id)
        .auto_shrink(false)
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden);
    if let Some(o) = want {
        area = area.vertical_scroll_offset(o);
    }
    let out = area.show(&mut child, add);
    ui.allocate_rect(outer, Sense::hover());
    auto::record(
        ui,
        "scroll",
        id_salt,
        &format!("{:.0} of {:.0}", out.state.clamped_offset().y, (out.content_size.y - out.inner_rect.height()).max(0.0)),
        outer,
    );

    let view_h = out.inner_rect.height();
    let content_h = out.content_size.y;
    let max_off = (content_h - view_h).max(0.0);
    let needed = max_off > 0.5;
    if needed != shown {
        // The width changes with the bar: lay this frame out again (unseen).
        ui.data_mut(|d| d.insert_temp(shown_id, needed));
        ui.ctx().request_discard("scroll bar shown or hidden");
    }
    if !needed {
        return (out.inner, content_h);
    }
    let track = Rect::from_min_max(pos2(outer.right() - SCROLL_BAR, outer.top()), outer.right_bottom());
    let mut cv = Canvas::new(ui);
    let one = cv.one;
    let parent = ui.visuals().panel_fill;
    // Track: sunken, as the slider's.
    cv.fill(track, g(18));
    cv.vgrad(track.shrink(2.0 * one), g(2), g(8));
    cv.border(track, OUTLINE, 2.0);
    cv.border(track, OUTLINE, 0.0);
    cv.corners(track, parent);

    if max_off > 0.5 {
        let inner = track.shrink(2.0 * one);
        let thumb_h = (inner.height() * view_h / content_h).clamp(24.0_f32.min(inner.height()), inner.height());
        let travel = (inner.height() - thumb_h).max(1.0);
        let offset = out.state.clamped_offset().y.clamp(0.0, max_off);
        let top = inner.top() + travel * offset / max_off;
        let thumb = Rect::from_min_size(pos2(inner.left(), top.round()), vec2(inner.width(), thumb_h.round()));

        let resp = ui.interact(track, id.with("bar"), Sense::click_and_drag());
        let set = |o: f32| {
            ui.data_mut(|d| d.insert_temp(set_id, o.clamp(0.0, max_off)));
            ui.ctx().request_repaint();
        };
        if resp.drag_started() {
            if let Some(p) = resp.interact_pointer_pos() {
                // Grab the thumb where it was pressed; on the track, centre it there.
                let grab = if thumb.contains(p) { p.y - thumb.top() } else { thumb_h / 2.0 };
                ui.data_mut(|d| d.insert_temp(grab_id, grab));
            }
        }
        if resp.dragged() {
            if let Some(p) = resp.interact_pointer_pos() {
                let grab: f32 = ui.data(|d| d.get_temp(grab_id)).unwrap_or(thumb_h / 2.0);
                set((p.y - grab - inner.top()) / travel * max_off);
            }
        } else if resp.clicked() {
            if let Some(p) = resp.interact_pointer_pos() {
                if p.y < thumb.top() {
                    set(offset - view_h * 0.9);
                } else if p.y > thumb.bottom() {
                    set(offset + view_h * 0.9);
                }
            }
        }
        let hot = resp.hovered() && resp.hover_pos().is_some_and(|p| thumb.contains(p));
        paint_scroll_thumb(&mut cv, thumb, hot, resp.dragged());
    }
    cv.paint(ui.painter());
    (out.inner, content_h)
}

/// The scroll thumb: the slider's raised grey fill turned on its side (light
/// at the left, like light from above-left), with gloss, inner highlight and
/// a black outline. Brighter while hovered or dragged.
fn paint_scroll_thumb(cv: &mut Canvas, r: Rect, hot: bool, down: bool) {
    let one = cv.one;
    let lift = if down { 14 } else if hot { 8 } else { 0 };
    cv.hblend(r, &[(0.0, g(60 + lift)), (0.5, g(48 + lift)), (1.0, g(36 + lift))]);
    cv.hblend(Rect::from_min_max(r.min, pos2(r.left() + (r.width() / 2.0).floor(), r.bottom())), &[(0.0, white(30)), (1.0, white(8))]);
    cv.border(r, white(22), 1.0);
    cv.border(r, OUTLINE, 0.0);
    cv.corners(r, g(8));
    // Grip: three short lines across the middle.
    let c = r.center();
    if r.height() > 30.0 {
        for i in -1..=1 {
            let y = (c.y + i as f32 * 3.0).round();
            cv.hline(r.left() + 4.0 * one, r.right() - 4.0 * one, y, g(24));
            cv.hline(r.left() + 4.0 * one, r.right() - 4.0 * one, y + one, white(28));
        }
    }
}

// ---------------------------------------------------------------- dropdown

/// A drop-down list. Closed, it's a Deumos button showing the choice, with an
/// arrow section split off by an engraved divider; open, the button stays
/// pressed and the list drops below it (or above, near the bottom of the
/// window) in a sunken panel. The hovered row lights up like the slider's
/// fill; the current choice has a lit marker. Long lists scroll with the
/// themed scroll bar. Escape or a click elsewhere closes it.
pub fn dropdown<T: PartialEq + Clone>(ui: &mut Ui, id_salt: &str, current: &mut T, options: &[(T, &str)], width: f32) -> Response {
    const H: f32 = 24.0;
    const ARROW_W: f32 = 22.0;
    const ROW: f32 = 22.0;
    const MAX_ROWS: usize = 8;
    const PAD: f32 = 3.0;
    let id = ui.make_persistent_id(("deumos-dropdown", id_salt));
    let mut open: bool = ui.data(|d| d.get_temp(id)).unwrap_or(false);
    let (rect, mut resp) = ui.allocate_exact_size(vec2(width, H), Sense::click());
    let enabled = ui.is_enabled();
    if resp.clicked() && enabled {
        open = !open;
    }
    if resp.hovered() && enabled {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    // The closed control.
    let parent = ui.visuals().panel_fill;
    let mut cv = Canvas::new(ui);
    let one = cv.one;
    let hovered = enabled && resp.hovered();
    paint_button_state(&mut cv, rect, hovered, enabled && resp.is_pointer_button_down_on(), open, parent);
    let label = options.iter().find(|(v, _)| v == current).map_or("", |o| o.1);
    auto::record_labelled(ui, "dropdown", id_salt, label, rect);
    let color = if !enabled {
        g(110)
    } else if hovered || open {
        TEXT
    } else {
        g(200)
    };
    let text_w = rect.width() - ARROW_W - 14.0;
    let shown = elide(ui, label, BODY, text_w);
    shadow_text(&mut cv, ui, pos2(rect.left() + 9.0, text_top(rect.top(), rect.bottom(), BODY)), &shown, BODY, color);
    // Engraved divider, then the arrow (pointing up while open).
    let dx = (rect.right() - ARROW_W).round();
    cv.fill(Rect::from_min_max(pos2(dx, rect.top() + 4.0), pos2(dx + one, rect.bottom() - 4.0)), OUTLINE);
    cv.fill(Rect::from_min_max(pos2(dx + one, rect.top() + 4.0), pos2(dx + 2.0 * one, rect.bottom() - 4.0)), white(18));
    let c = pos2(((dx + rect.right()) / 2.0).round() + one, rect.center().y.round());
    let tri = |c: Pos2| -> Vec<Pos2> {
        if open {
            vec![c + vec2(-4.0, 2.0), c + vec2(4.0, 2.0), c + vec2(0.0, -2.0)]
        } else {
            vec![c + vec2(-4.0, -2.0), c + vec2(4.0, -2.0), c + vec2(0.0, 2.0)]
        }
    };
    cv.add(Shape::convex_polygon(tri(c + vec2(1.0, 1.0)), Color32::BLACK, Stroke::NONE));
    cv.add(Shape::convex_polygon(tri(c), color, Stroke::NONE));
    cv.paint(ui.painter());

    if open {
        let rows = options.len().min(MAX_ROWS);
        let list_h = rows as f32 * ROW + 2.0 * PAD;
        let screen = ui.ctx().content_rect();
        let below = rect.bottom() + 2.0 + list_h <= screen.bottom() - 4.0;
        let pos = if below { rect.left_bottom() + vec2(0.0, 2.0) } else { rect.left_top() - vec2(0.0, list_h + 2.0) };
        let scroll = options.len() > MAX_ROWS;
        let area = egui::Area::new(id.with("list")).order(egui::Order::Foreground).fixed_pos(pos).show(ui.ctx(), |ui| {
            let panel = Rect::from_min_size(ui.cursor().min, vec2(width, list_h));
            ui.allocate_rect(panel, Sense::hover());
            let mut cv = Canvas::new(ui);
            let one = cv.one;
            paint_menu_panel(&mut cv, panel);
            cv.paint(ui.painter());

            let inner = panel.shrink(PAD);
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(inner).layout(egui::Layout::top_down(egui::Align::Min)));
            child.visuals_mut().panel_fill = g(10);
            let mut chosen = None;
            let mut list = |ui: &mut Ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for (i, (value, text)) in options.iter().enumerate() {
                    let (r, row) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::click());
                    if row.clicked() {
                        chosen = Some(i);
                    }
                    if row.hovered() {
                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                    }
                    let selected = value == current;
                    auto::record(ui, "option", text, if selected { "selected" } else { "" }, r);
                    let mut cv = Canvas::new(ui);
                    if row.hovered() {
                        paint_lit_row(&mut cv, r);
                    }
                    if selected {
                        // A small lit square, as a checked box's.
                        let m = Rect::from_center_size(pos2(r.left() + 8.0, r.center().y), vec2(4.0, 4.0));
                        cv.fill(m.expand(one), OUTLINE);
                        cv.fill(m, white(170));
                    }
                    let col = if row.hovered() || selected { TEXT } else { g(185) };
                    let shown = elide(ui, text, BODY, r.width() - 22.0);
                    shadow_text(&mut cv, ui, pos2(r.left() + 16.0, text_top(r.top(), r.bottom(), BODY)), &shown, BODY, col);
                    cv.paint(ui.painter());
                }
            };
            if scroll {
                scroll_area(&mut child, &format!("{id_salt}-list"), list);
            } else {
                list(&mut child);
            }
            chosen
        });
        if let Some(i) = area.inner {
            if options[i].0 != *current {
                *current = options[i].0.clone();
                resp.mark_changed();
            }
            open = false;
        }
        // Close on Escape, or a press anywhere outside the list and the button.
        let outside = ui.input(|i| {
            i.pointer.any_pressed()
                && i.pointer.interact_pos().is_some_and(|p| !area.response.rect.contains(p) && !rect.contains(p))
        });
        if outside || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            open = false;
        }
    }
    ui.data_mut(|d| d.insert_temp(id, open));
    resp
}

/// Behind lists and menus: a soft drop shadow, then a sunken panel like a text box.
fn paint_menu_panel(cv: &mut Canvas, panel: Rect) {
    cv.fill(panel.translate(vec2(2.0, 3.0)), black(90));
    cv.fill(panel, g(10));
    cv.border(panel, white(14), 1.0);
    cv.border(panel, OUTLINE, 0.0);
}

/// The row under the pointer: the slider's lit fill.
fn paint_lit_row(cv: &mut Canvas, r: Rect) {
    cv.vgrad(r, g(38), g(52));
    cv.vgrad(Rect::from_min_max(r.min, pos2(r.right(), r.top() + (r.height() / 2.0).floor())), white(32), white(12));
    cv.border(r, white(16), 1.0);
    cv.border(r, OUTLINE, 0.0);
}

/// `text`, shortened with "…" to fit `max_w`.
fn elide(ui: &Ui, text: &str, size: f32, max_w: f32) -> String {
    if layout(ui, text, size, TEXT).size().x <= max_w {
        return text.to_string();
    }
    let mut s: String = text.to_string();
    while !s.is_empty() {
        s.pop();
        let t = format!("{}...", s.trim_end());
        if layout(ui, &t, size, TEXT).size().x <= max_w {
            return t;
        }
    }
    String::new()
}

// ---------------------------------------------------------------- tab control

/// A tab strip in the theme's language: trapezoid tabs that echo the title
/// bar's angled corner tabs. The selected tab is taller and lighter, with a
/// shine along its top and no bottom edge, so it opens into the page below; the
/// others sit lower and darker behind it. `right` lays out extra content (e.g.
/// status pills) at the right end of the strip.
pub fn tab_bar<T: PartialEq + Copy, R>(
    ui: &mut Ui,
    current: &mut T,
    items: &[(T, &str)],
    right: impl FnOnce(&mut Ui) -> R,
) -> R {
    let h = if touch() { 40.0 } else { 30.0 };
    const SLANT: f32 = 9.0;
    const PAD: f32 = 18.0;
    const LOWER: f32 = 4.0;
    let width = ui.available_width();
    let (strip, _) = ui.allocate_exact_size(vec2(width, h), Sense::hover());
    let mut cv = Canvas::new(ui);
    let one = cv.one;
    let (top, bottom) = (strip.top(), strip.bottom());

    // Lay out and handle clicks.
    let mut x = strip.left();
    let mut tabs = Vec::new();
    for (i, (value, label)) in items.iter().enumerate() {
        let tw = (layout(ui, label, BODY, TEXT).size().x + PAD * 2.0).round();
        let r = Rect::from_min_max(pos2(x, top), pos2(x + tw, bottom));
        let resp = ui.interact(r, ui.scope_id().with(("deumos-tab", i)), Sense::click());
        if resp.clicked() {
            *current = *value;
        }
        if resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        auto::record(ui, "tab", label, if *value == *current { "selected" } else { "" }, r);
        tabs.push((*value, *label, r, resp.hovered()));
        x += tw - SLANT + 2.0; // neighbours overlap at their slanted edges
    }

    // Baseline under the whole strip (the selected tab opens a gap in it).
    cv.hline(strip.left(), strip.right(), bottom - one, OUTLINE);

    let shape = |r: Rect, t: f32| [pos2(r.left(), r.bottom()), pos2(r.left() + SLANT, t), pos2(r.right() - SLANT, t), pos2(r.right(), r.bottom())];
    let inward = |pts: &[Pos2; 4], d: f32| -> Vec<Pos2> {
        let c = centroid(pts);
        pts.iter().map(|q| *q + (c - *q).normalized() * d).collect()
    };
    // Unselected tabs first, so the selected one sits in front.
    let order = tabs.iter().filter(|t| t.0 != *current).chain(tabs.iter().filter(|t| t.0 == *current));
    for &(value, label, r, hovered) in order {
        let selected = value == *current;
        let t = if selected { top } else { top + LOWER };
        let pts = shape(r, t);
        if selected {
            cv.poly_vgrad(&pts, t, bottom, g(34), BACK);
            let gloss = clip_below(&pts, t + (bottom - t) * 0.45);
            if gloss.len() >= 3 {
                cv.add(Shape::convex_polygon(gloss, white(16), Stroke::NONE));
            }
            // Open outline (no bottom edge) with highlight inside and a shine on top.
            cv.add(Shape::line(inward(&pts, 1.5 * one), Stroke::new(one, white(20))));
            cv.add(Shape::line(inward(&pts, 0.5 * one), Stroke::new(one, OUTLINE)));
            cv.hline(r.left() + SLANT + one, r.right() - SLANT - one, t + one, g(95));
            // Break the baseline where the tab meets the page.
            cv.fill(Rect::from_min_max(pos2(r.left() + one, bottom - one), pos2(r.right() - one, bottom)), BACK);
        } else {
            cv.poly_vgrad(&pts, t, bottom, if hovered { g(30) } else { g(22) }, g(8));
            let gloss = clip_below(&pts, t + (bottom - t) * 0.45);
            if gloss.len() >= 3 {
                cv.add(Shape::convex_polygon(gloss, white(if hovered { 14 } else { 9 }), Stroke::NONE));
            }
            cv.add(Shape::closed_line(inward(&pts, 1.5 * one), Stroke::new(one, white(8))));
            cv.add(Shape::closed_line(inward(&pts, 0.5 * one), Stroke::new(one, OUTLINE)));
        }
        let col = if selected || hovered { TEXT } else { g(150) };
        let ts = layout(ui, label, BODY, col).size();
        let tp = pos2((r.center().x - ts.x / 2.0).round(), text_top(t, bottom, BODY));
        shadow_text(&mut cv, ui, tp, label, BODY, col);
    }
    cv.paint(ui.painter());

    // Right-hand content, vertically centred in the strip.
    let rest = Rect::from_min_max(pos2(x + SLANT + 8.0, top), pos2(strip.right(), bottom - 3.0));
    ui.scope_builder(
        egui::UiBuilder::new().max_rect(rest).layout(egui::Layout::right_to_left(egui::Align::Center)),
        right,
    )
    .inner
}

// ---------------------------------------------------------------- containers

/// DeumosGroupBox: filled panel with a raised title tab.
pub fn card<R>(ui: &mut Ui, title: &str, add: impl FnOnce(&mut Ui) -> R) -> R {
    let slot = ui.painter().add(Shape::Noop);
    let margin = egui::Margin { left: 12, right: 12, top: 36, bottom: 12 };
    let inner = egui::Frame::NONE.inner_margin(margin).show(ui, |ui| {
        ui.set_width(ui.available_width());
        // Controls inside chip their corners to *this* background, as
        // DrawCorners(BackColor) did with the group box as parent.
        ui.visuals_mut().panel_fill = FILL;
        add(ui)
    });
    let r = inner.response.rect;
    auto::record(ui, "card", title, "", r);
    let mut cv = Canvas::new(ui);
    let body = Rect::from_min_max(pos2(r.left(), r.top() + 13.0), r.max);
    cv.fill(body, FILL);
    cv.border(body, EDGE, 1.0);
    cv.border(body, OUTLINE, 0.0);
    let tsize = layout(ui, title, TITLE, TEXT).size();
    let tab = Rect::from_min_size(pos2(r.left() + 8.0, r.top()), vec2(tsize.x + 16.0, 26.0));
    cv.border(Rect::from_min_size(tab.min - vec2(1.0, 0.0), tab.size() + vec2(1.0, 1.0)), black(50), 0.0);
    cv.fill(tab, FILL);
    let tpos = pos2((tab.center().x - tsize.x / 2.0).round(), text_top(tab.top(), tab.bottom(), TITLE));
    shadow_text(&mut cv, ui, tpos, title, TITLE, TEXT);
    cv.border(tab, EDGE, 1.0);
    cv.border(tab, OUTLINE, 0.0);
    cv.corners(body, ui.visuals().panel_fill);
    cv.paint_at(ui.painter(), slot);
    inner.inner
}

/// `card`, also returning its heading (the strip along its top), to give the
/// card a menu.
pub fn card_head<R>(ui: &mut Ui, title: &str, add: impl FnOnce(&mut Ui) -> R) -> (R, Response) {
    let out = ui.scope(|ui| card(ui, title, add));
    let r = out.response.rect;
    let head = Rect::from_min_max(r.min, pos2(r.right(), r.top() + 32.0));
    let resp = ui.interact(head, ui.scope_id().with(("card-head", title)), Sense::click());
    (out.inner, resp)
}

/// DeumosTextBox frame around an egui single-line editor.
pub fn text_field(ui: &mut Ui, text: &mut String, hint: &str, width: f32) -> Response {
    text_field_ex(ui, text, hint, width, false)
}

/// Masked text box (passwords), with an eye at its end: what's in it shows
/// while that's held.
pub fn password_field(ui: &mut Ui, text: &mut String, hint: &str, width: f32) -> Response {
    text_field_ex(ui, text, hint, width, true)
}

/// The text is a thin line in the middle of its box; a finger on the rest of
/// the box means it too.
fn tap_anywhere(ui: &Ui, whole: Rect, text: &Response) {
    let tapped = |i: &egui::InputState| i.pointer.primary_clicked() && i.pointer.interact_pos().is_some_and(|p| whole.contains(p));
    if touch() && !text.has_focus() && ui.is_enabled() && ui.ctx().layer_id_at(whole.center()) == Some(ui.layer_id()) && ui.input(tapped) {
        text.request_focus();
    }
}

/// The box being typed in comes back into view when a phone's keyboard covers
/// it, with its label above and what follows below. After that it can be
/// scrolled away as ever.
fn keep_in_view(ui: &Ui, whole: Rect, text: &Response) {
    if !touch() {
        return;
    }
    let id = egui::Id::unique("om-typing-in");
    type Seen = (egui::Id, f32, f64);
    let before = ui.data(|d| d.get_temp::<Seen>(id));
    if !text.has_focus() {
        if before.is_some_and(|b| b.0 == text.id) {
            ui.data_mut(|d| d.remove::<Seen>(id));
        }
        return;
    }
    let (view, now) = (ui.clip_rect(), ui.input(|i| i.time));
    // The keyboard slides up, moving the edge many times, and nothing else has
    // each of them drawn.
    let since = before.filter(|b| b.0 == text.id && b.1 == view.bottom()).map_or(now, |b| b.2);
    ui.data_mut(|d| d.insert_temp::<Seen>(id, (text.id, view.bottom(), since)));
    let want = whole.expand2(vec2(0.0, 30.0));
    if now - since < 1.0 {
        ui.ctx().request_repaint();
        if want.bottom() > view.bottom() || want.top() < view.top() {
            ui.scroll_to_rect_animation(want, None, egui::style::ScrollAnimation::none());
        }
    }
}

/// The room around a box's text, which is part of it to a finger or the mouse.
fn boxed(ui: &mut Ui, margin: egui::Margin, add: impl FnOnce(&mut Ui) -> Response) -> egui::InnerResponse<Response> {
    ui.scope_builder(egui::UiBuilder::new().sense(Sense::click()), |ui| egui::Frame::NONE.inner_margin(margin).show(ui, add).inner)
}

fn text_field_ex(ui: &mut Ui, text: &mut String, hint: &str, width: f32, password: bool) -> Response {
    let slot = ui.painter().add(Shape::Noop);
    edit::before(ui.ctx());
    let mut margin = if touch() { egui::Margin::symmetric(8, 13) } else { egui::Margin::symmetric(6, 4) };
    let eye = if !password { 0.0 } else if touch() { 44.0 } else { 26.0 };
    margin.right += eye as i8;
    let eye_id = ui.next_auto_id().with("eye");
    // Until the finger lifts: egui itself ends a long press, to offer a menu.
    let show = password && ui.input(|i| i.pointer.any_down() && i.pointer.latest_pos().is_some()) && {
        let pressed = ui.ctx().read_response(eye_id).is_some_and(|r| r.is_pointer_button_down_on());
        pressed || ui.data(|d| d.get_temp::<bool>(eye_id)).unwrap_or_default()
    };
    if password {
        ui.data_mut(|d| d.insert_temp(eye_id, show));
    }
    // Pressing the eye takes the focus from the box, and with it a phone's keyboard.
    let typing: Option<egui::Id> = ui.memory(|m| m.focused()).filter(|_| show);
    // Only looks different: it's still a password to the keyboard and to Copy.
    let mut plain = |ui: &Ui, text: &dyn egui::TextBuffer, _wrap: f32| {
        let font = egui::TextStyle::Body.resolve(ui.style());
        let mut job = egui::text::LayoutJob::simple_singleline(text.as_str().to_owned(), font, TEXT);
        job.keep_trailing_whitespace = true;
        ui.fonts_mut(|f| f.layout_job(job))
    };
    let inner = boxed(ui, margin, |ui| {
        let mut edit = egui::TextEdit::singleline(text)
            .hint_text(hint)
            .password(password)
            // The box is taller than one line; keep the text on its centre line.
            .align(egui::Align2::LEFT_CENTER)
            .frame(egui::Frame::NONE)
            .desired_width(width - eye);
        if show {
            edit = edit.layouter(&mut plain);
        }
        ui.add(edit)
    });
    let r = inner.response.rect;
    if password {
        let end = Rect::from_min_max(pos2(r.right() - eye - 4.0, r.top()), r.max);
        // (Dragging too, or a finger that moves a little would scroll the page.)
        let hold = ui.interact(end, eye_id, Sense::click_and_drag());
        hold.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), "Hold to show the password"));
        if typing == Some(inner.inner.id) {
            inner.inner.request_focus();
        }
        let color = if show { TEXT } else if hold.hovered() { g(200) } else { MUTED };
        icon::draw(ui, icon::Icon::Eye, Rect::from_center_size(end.center(), egui::Vec2::splat(if touch() { 18.0 } else { 14.0 })), color);
        if !touch() {
            hold.on_hover_text("Hold to show");
        }
        tap_anywhere(ui, Rect::from_min_max(r.min, end.left_bottom()), &inner.inner);
    } else {
        tap_anywhere(ui, r, &inner.inner);
    }
    keep_in_view(ui, r, &inner.inner);
    edit::menu(&inner.response, &inner.inner, text.is_empty(), password);
    if auto::enabled() {
        let mut value = if password { "*".repeat(text.chars().count()) } else { text.clone() };
        if inner.inner.has_focus() {
            value += " [focused]";
        }
        auto::record_labelled(ui, "text", hint, &value, r);
    }
    let mut cv = Canvas::new(ui);
    cv.fill(r, FIELD);
    cv.border(r, OUTLINE, 1.0);
    cv.border(r, g(20), 0.0);
    cv.paint_at(ui.painter(), slot);
    inner.inner
}

/// A box for several lines: as tall as its text, up to `most` lines, then it
/// scrolls. `end`: room kept at the end of the box, for a button.
pub fn text_area(ui: &mut Ui, text: &mut String, hint: &str, width: f32, end: f32, most: usize) -> Response {
    let slot = ui.painter().add(Shape::Noop);
    let row = ui.text_style_height(&egui::TextStyle::Body);
    // One line is as tall as the icon buttons next to it.
    let mut margin = if touch() { egui::Margin::symmetric(8, ((icon::SIZE.y - row) / 2.0) as i8) } else { egui::Margin::symmetric(6, 4) };
    margin.right += end as i8;
    edit::before(ui.ctx());
    let inner = boxed(ui, margin, |ui| {
        let font = egui::TextStyle::Body.resolve(ui.style());
        let lines = ui.painter().layout(text.clone(), font, TEXT, width).rows.len().clamp(1, most);
        let tall = row * lines as f32;
        let scroll = egui::ScrollArea::vertical().max_height(tall).min_scrolled_height(tall);
        scroll
            .show(ui, |ui| {
                ui.add(egui::TextEdit::multiline(text).hint_text(hint).frame(egui::Frame::NONE).desired_rows(1).desired_width(width))
            })
            .inner
    });
    let r = inner.response.rect;
    tap_anywhere(ui, r, &inner.inner);
    edit::menu(&inner.response, &inner.inner, text.is_empty(), false);
    if auto::enabled() {
        auto::record_labelled(ui, "text", hint, text, r);
    }
    let mut cv = Canvas::new(ui);
    cv.fill(r, FIELD);
    cv.border(r, OUTLINE, 1.0);
    cv.border(r, g(20), 0.0);
    cv.paint_at(ui.painter(), slot);
    inner.inner
}

/// DeumosSeperator (horizontal): a black line over a dark grey one.
pub fn separator(ui: &mut Ui) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 14.0), Sense::hover());
    let mut cv = Canvas::new(ui);
    let one = cv.one;
    cv.hline(r.left(), r.right(), r.top() + 6.0, OUTLINE);
    cv.hline(r.left(), r.right(), r.top() + 6.0 + one, g(22));
    cv.paint(ui.painter());
}

// ---------------------------------------------------------------- lists and settings

/// Width of the label column in settings grids, so controls line up between cards.
pub const LABEL_W: f32 = 110.0;

/// One row of a list (viewers, computers, friends, apps): a status dot (or the
/// space for one), a bold title, a small detail in `detail_color`, and
/// right-aligned content (usually buttons, primary one first = rightmost).
/// Returns the title's response (for tooltips: one on the whole row would
/// cover the buttons in it).
pub fn list_row<R>(
    ui: &mut Ui,
    dot: Option<Color32>,
    title: &str,
    detail: &str,
    detail_color: Color32,
    right: impl FnOnce(&mut Ui) -> R,
) -> (Response, R) {
    let r = ui.horizontal(|ui| {
        ui.set_min_height(28.0);
        let (d, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
        if let Some(c) = dot {
            let mut cv = Canvas::new(ui);
            let centre = d.center();
            cv.add(Shape::circle_filled(centre, 4.5, OUTLINE));
            cv.add(Shape::circle_filled(centre, 3.5, c));
            cv.add(Shape::circle_filled(centre - vec2(1.0, 1.0), 1.4, white(90)));
            cv.paint(ui.painter());
        }
        ui.add_space(2.0);
        let title = ui.label(RichText::new(title).strong().color(TEXT));
        if !detail.is_empty() {
            ui.label(RichText::new(detail).small().color(detail_color));
        }
        (title, ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), right).inner)
    });
    auto::record(ui, "row", title, detail, r.response.rect);
    r.inner
}

/// What a `list_item` says.
pub struct ListItem<'a> {
    pub title: &'a str,
    pub detail: &'a str,
    pub detail_color: Color32,
    /// Belongs to the row above it.
    pub child: bool,
}

/// A row that is one thing to click: it lights up under the pointer and while
/// its menu is open. A title, a detail beside it (below it on a phone), and
/// right-aligned content, usually a pill. `id` tells it from other rows.
/// Returns the row's response (for a click, a double click, `menu::context`).
pub fn list_item<R>(ui: &mut Ui, id: impl std::hash::Hash + std::fmt::Debug, item: ListItem, right: impl FnOnce(&mut Ui) -> R) -> (Response, R) {
    let h = if touch() { 52.0 } else { 32.0 };
    let (mut r, _) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::hover());
    if item.child {
        r.min.x += 16.0;
    }
    let resp = ui.interact(r, ui.scope_id().with(("list-item", id)), Sense::click());
    auto::record(ui, "row", item.title, item.detail, r);
    let slot = ui.painter().add(Shape::Noop);
    let inner = Rect::from_min_max(r.min + vec2(10.0, 0.0), r.max - vec2(8.0, 0.0));
    let mut side = ui.new_child(egui::UiBuilder::new().max_rect(inner).layout(egui::Layout::right_to_left(egui::Align::Center)));
    let out = right(&mut side);
    let room = side.min_rect().left() - 8.0 - inner.left();

    let mut cv = Canvas::new(ui);
    if resp.contains_pointer() && ui.is_enabled() || resp.has_focus() || menu::is_open(ui.ctx(), resp.id) {
        paint_lit_row(&mut cv, r);
    } else if item.child {
        cv.fill(Rect::from_min_max(r.left_top(), pos2(r.left() + cv.one, r.bottom())), g(48));
    }
    let title = elide(ui, item.title, BODY, room);
    let tw = layout(ui, &title, BODY, TEXT).size().x;
    if touch() {
        let mid = r.center().y;
        let (a, b) = if item.detail.is_empty() { (r.top(), r.bottom()) } else { (mid - 21.0, mid - 1.0) };
        shadow_text(&mut cv, ui, pos2(inner.left(), text_top(a, b, BODY)), &title, BODY, TEXT);
        let detail = elide(ui, item.detail, BODY, room);
        shadow_text(&mut cv, ui, pos2(inner.left(), text_top(mid, mid + 20.0, BODY)), &detail, BODY, item.detail_color);
    } else {
        let y = text_top(r.top(), r.bottom(), BODY);
        shadow_text(&mut cv, ui, pos2(inner.left(), y), &title, BODY, TEXT);
        let detail = elide(ui, item.detail, BODY, room - tw - 10.0);
        shadow_text(&mut cv, ui, pos2(inner.left() + tw + 10.0, y), &detail, BODY, item.detail_color);
    }
    cv.paint_at(ui.painter(), slot);
    (resp, out)
}

/// A small heading over a group of rows inside a card.
pub fn subheading(ui: &mut Ui, text: &str) {
    ui.add_space(2.0);
    ui.label(RichText::new(text).small().strong().color(g(165)));
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 2.0), Sense::hover());
    let mut cv = Canvas::new(ui);
    let one = cv.one;
    cv.hline(r.left(), r.right(), r.top(), OUTLINE);
    cv.hline(r.left(), r.right(), r.top() + one, g(30));
    cv.paint(ui.painter());
}

/// A two-column grid of settings with the label column at `LABEL_W`.
pub fn settings_grid<R>(ui: &mut Ui, id: &str, add: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Grid::new(id).num_columns(2).min_col_width(LABEL_W).spacing([12.0, 10.0]).show(ui, add).inner
}

/// The label of a setting in a `settings_grid`.
pub fn setting_label(ui: &mut Ui, text: &str) -> Response {
    let r = ui.label(RichText::new(text).color(MUTED));
    auto::record(ui, "label", text, "", r.rect);
    auto::label_for_next(text);
    r
}

/// A row of latched buttons choosing one page of a section (settings pages).
pub fn sub_tabs<T: PartialEq + Copy>(ui: &mut Ui, current: &mut T, items: &[(T, &str)]) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 3.0;
        for (value, label) in items {
            if button_impl(ui, label, vec2(14.0, 4.0), BODY, *value == *current).clicked() {
                *current = *value;
            }
        }
    });
}

/// A colour swatch: a small square in the theme's field look. `on` marks the
/// one in use.
pub fn swatch(ui: &mut Ui, rgb: [u8; 3], on: bool, name: &str) -> Response {
    let (r, resp) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::click());
    auto::record(ui, "swatch", name, if on { "selected" } else { "" }, r);
    let enabled = ui.is_enabled();
    if resp.hovered() && enabled {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    let mut cv = Canvas::new(ui);
    let one = cv.one;
    let mut c = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
    if !enabled {
        c = lerp_color(c, g(20), 0.6);
    }
    cv.fill(r, OUTLINE);
    cv.fill(r.shrink(2.0 * one), c);
    // Gloss over the top half, as other controls have.
    cv.vgrad(Rect::from_min_max(r.min + vec2(2.0 * one, 2.0 * one), pos2(r.right() - 2.0 * one, r.center().y)), white(40), white(5));
    if on {
        cv.border(r, TEXT, 0.0);
        cv.border(r, OUTLINE, 1.0);
    } else if resp.hovered() && enabled {
        cv.border(r, g(150), 0.0);
    }
    cv.paint(ui.painter());
    resp.on_hover_text(name)
}

/// A small "screen" with the sharing border drawn on it, to preview a style.
pub fn border_preview(ui: &mut Ui, rgb: [u8; 3], thickness: u32, opacity: u32) -> Response {
    let (r, resp) = ui.allocate_exact_size(vec2(160.0, 90.0), Sense::hover());
    let mut cv = Canvas::new(ui);
    // A desktop-ish backdrop.
    cv.vgrad(r, Color32::from_rgb(28, 36, 46), Color32::from_rgb(9, 11, 14));
    // A small screen: scale the border down, but keep thin ones visible.
    let t = ((thickness as f32) / 2.0).clamp(1.0, 12.0).round();
    let a = (opacity.clamp(10, 100) * 255 / 100) as u8;
    let c = Color32::from_rgba_unmultiplied(rgb[0], rgb[1], rgb[2], a);
    if ui.is_enabled() {
        cv.fill(Rect::from_min_max(r.min, pos2(r.right(), r.top() + t)), c);
        cv.fill(Rect::from_min_max(pos2(r.left(), r.bottom() - t), r.max), c);
        cv.fill(Rect::from_min_max(pos2(r.left(), r.top() + t), pos2(r.left() + t, r.bottom() - t)), c);
        cv.fill(Rect::from_min_max(pos2(r.right() - t, r.top() + t), pos2(r.right(), r.bottom() - t)), c);
    }
    cv.border(r, OUTLINE, 0.0);
    cv.paint(ui.painter());
    resp
}

/// A progress bar in the slider's look (sunken track, lit fill). `done` is 0..=1.
pub fn progress(ui: &mut Ui, done: f32, width: f32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 14.0), Sense::hover());
    let mut cv = Canvas::new(ui);
    let one = cv.one;
    let h = rect.height();
    cv.fill(rect, g(18));
    cv.vgrad(rect.shrink(2.0 * one), g(2), g(8));
    cv.border(rect, OUTLINE, 2.0);
    let fill_w = ((rect.width() - 6.0 * one) * done.clamp(0.0, 1.0)).round();
    if fill_w > 0.0 {
        let bar = Rect::from_min_size(rect.min + vec2(3.0 * one, 3.0 * one), vec2(fill_w, h - 6.0 * one));
        cv.vgrad(bar, g(38), g(52));
        cv.border(bar, white(16), 0.0);
        cv.vgrad(Rect::from_min_max(bar.min, pos2(bar.right(), rect.top() + (h / 2.0).floor())), white(32), white(12));
    }
    cv.border(rect, OUTLINE, 0.0);
    cv.corners(rect, ui.visuals().panel_fill);
    cv.paint(ui.painter());
    auto::record(ui, "progress", "", &format!("{:.0}%", done * 100.0), rect);
    resp
}

/// A small button that stays pressed while `on` (two-way switches in lists).
pub fn small_toggle(ui: &mut Ui, on: bool, text: &str) -> Response {
    button_impl(ui, text, vec2(8.0, 3.0), BODY, on)
}

/// Pill text starts with a capital letter, always ("Mouse steady", "60 fps").
fn pill_text(text: &str) -> std::borrow::Cow<'_, str> {
    let mut chars = text.chars();
    match chars.next() {
        Some(c) if c.is_lowercase() => c.to_uppercase().chain(chars).collect::<String>().into(),
        _ => text.into(),
    }
}

/// A status chip that can be clicked (it takes you to the details).
pub fn pill_link(ui: &mut Ui, text: &str, color: Color32) -> Response {
    let text = &*pill_text(text);
    let tsize = layout(ui, text, SMALL, color).size();
    let (r, resp) = ui.allocate_exact_size(tsize + vec2(14.0, 5.0), Sense::click());
    auto::record(ui, "status", text, "", r);
    let hovered = resp.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    let mut cv = Canvas::new(ui);
    cv.fill(r, FIELD);
    cv.vgrad(Rect::from_min_max(r.min, pos2(r.right(), r.center().y)), white(if hovered { 24 } else { 14 }), white(3));
    cv.border(r, if hovered { g(60) } else { EDGE }, 1.0);
    cv.border(r, OUTLINE, 0.0);
    cv.corners(r, ui.visuals().panel_fill);
    cv.text(pos2((r.center().x - tsize.x / 2.0).round(), text_top(r.top(), r.bottom(), SMALL)), layout(ui, text, SMALL, color), color);
    cv.paint(ui.painter());
    resp
}

/// Status chip in the theme's style, with coloured text.
pub fn pill(ui: &mut Ui, text: &str, color: Color32) {
    let text = &*pill_text(text);
    let tsize = layout(ui, text, SMALL, color).size();
    let (r, _) = ui.allocate_exact_size(tsize + vec2(14.0, 5.0), Sense::hover());
    auto::record(ui, "status", text, "", r);
    let mut cv = Canvas::new(ui);
    cv.fill(r, FIELD);
    cv.vgrad(Rect::from_min_max(r.min, pos2(r.right(), r.center().y)), white(14), white(3));
    cv.border(r, EDGE, 1.0);
    cv.border(r, OUTLINE, 0.0);
    cv.corners(r, ui.visuals().panel_fill);
    cv.text(pos2((r.center().x - tsize.x / 2.0).round(), text_top(r.top(), r.bottom(), SMALL)), layout(ui, text, SMALL, color), color);
    cv.paint(ui.painter());
}

// ---------------------------------------------------------------- form chrome

/// Window buttons shown in the right-hand title tab.
#[derive(Clone, Copy, PartialEq)]
pub enum Controls {
    /// Minimise, maximise/restore, close (borderless host window).
    Window { maximized: bool },
    /// Close only (overlay).
    CloseOnly,
    /// None: the system handles that (phones).
    None,
}

#[derive(Clone, Copy, PartialEq)]
enum WinButton {
    Minimize,
    Maximize,
    Restore,
    Close,
}

/// Snap a coordinate to the pixel grid.
fn snap(v: f32, one: f32) -> f32 {
    (v / one).round() * one
}

/// Vector window-control icons, 10 px, centred on `c` (a pixel corner).
/// Straight edges are pixel fills so they stay crisp; the X is anti-aliased.
fn window_icon(cv: &mut Canvas, kind: WinButton, c: Pos2, col: Color32, one: f32) {
    let s = 10.0 * one; // icon box
    let b = Rect::from_min_size(c - vec2(s / 2.0, s / 2.0), vec2(s, s));
    let box_outline = |cv: &mut Canvas, r: Rect| {
        // Classic heavy title edge: 2 px on top, 1 px elsewhere.
        cv.fill(Rect::from_min_max(r.min, pos2(r.right(), r.top() + 2.0 * one)), col);
        cv.fill(Rect::from_min_max(pos2(r.left(), r.bottom() - one), r.max), col);
        cv.fill(Rect::from_min_max(r.min, pos2(r.left() + one, r.bottom())), col);
        cv.fill(Rect::from_min_max(pos2(r.right() - one, r.top()), r.max), col);
    };
    match kind {
        WinButton::Minimize => {
            cv.fill(Rect::from_min_max(pos2(b.left() + one, b.bottom() - 2.0 * one), pos2(b.right() - one, b.bottom())), col);
        }
        WinButton::Maximize => box_outline(cv, b),
        WinButton::Restore => {
            let back = Rect::from_min_size(b.min + vec2(2.0 * one, 0.0), vec2(8.0 * one, 8.0 * one));
            let front = Rect::from_min_size(b.min + vec2(0.0, 2.0 * one), vec2(8.0 * one, 8.0 * one));
            // Back window: only the parts not hidden by the front one.
            cv.fill(Rect::from_min_max(back.min, pos2(back.right(), back.top() + 2.0 * one)), col);
            cv.fill(Rect::from_min_max(pos2(back.right() - one, back.top()), pos2(back.right(), front.top() + 4.0 * one)), col);
            box_outline(cv, front);
        }
        WinButton::Close => {
            let r = b.shrink(one);
            let st = Stroke::new(1.6 * one, col);
            cv.add(Shape::line_segment([r.left_top(), r.right_bottom()], st));
            cv.add(Shape::line_segment([r.right_top(), r.left_bottom()], st));
        }
    }
}

#[derive(Default)]
pub struct FormActions {
    pub close: bool,
    pub minimize: bool,
    pub maximize: bool,
    /// The header started being dragged (move the window).
    pub drag: bool,
    pub double_click: bool,
    /// How far the title bar was dragged this frame (for in-app windows).
    pub drag_delta: egui::Vec2,
    /// The pointer is over the title bar (show a move cursor).
    pub header_hovered: bool,
}

const HEADER: f32 = 24.0;
const HEADER_OFFSET: f32 = 1.0;

/// The form's title-bar corner tabs, in form-local points (the original's
/// `GraphicsPath`).
fn tab_polygons(w: f32) -> [[Pos2; 5]; 2] {
    [
        [pos2(3.0, 0.0), pos2(31.0, 0.0), pos2(55.0, HEADER), pos2(0.0, HEADER), pos2(0.0, 3.0)],
        [pos2(w - 68.0, 0.0), pos2(w - 4.0, 0.0), pos2(w - 1.0, 3.0), pos2(w - 1.0, HEADER), pos2(w - 92.0, HEADER)],
    ]
}

/// The opaque part of a `w`×`h` form, in form-local points. Everything else
/// (the strip above the title bar, the clipped tab corners) was painted with
/// the original's Fuchsia transparency key and should be see-through.
pub struct FormShape {
    pub tabs: [[Pos2; 5]; 2],
    pub rects: [Rect; 2],
}

pub fn form_shape(w: f32, h: f32) -> FormShape {
    let mut tabs = tab_polygons(w);
    // The right tab's outer edge sits on the last pixel column; include it.
    for p in tabs[1].iter_mut().filter(|p| p.x >= w - 1.0) {
        p.x = w;
    }
    FormShape {
        tabs,
        rects: [
            // Title bar (starts at HEADER_OFFSET).
            Rect::from_min_max(pos2(30.0, HEADER_OFFSET), pos2(w - 37.0, HEADER)),
            // Everything from 3 px down.
            Rect::from_min_max(pos2(0.0, 3.0), pos2(w, h)),
        ],
    }
}

/// DeumosTheme form: 8 px border, title bar with angled corner tabs, icon,
/// shadowed centred title. `fill` stretches it to the full available height.
pub fn form<R>(
    ui: &mut Ui,
    title: &str,
    icon: Option<egui::TextureId>,
    controls: Controls,
    fill: bool,
    add: impl FnOnce(&mut Ui) -> R,
) -> (R, FormActions) {
    form_inset(ui, title, icon, controls, fill, 0.0, add)
}

/// `form`, leaving `bottom_inset` points unused at the bottom (window rows
/// the OS cuts off; see `window_shape`).
pub fn form_inset<R>(
    ui: &mut Ui,
    title: &str,
    icon: Option<egui::TextureId>,
    controls: Controls,
    fill: bool,
    bottom_inset: f32,
    add: impl FnOnce(&mut Ui) -> R,
) -> (R, FormActions) {
    let mut full = ui.available_rect_before_wrap();
    full.max.y -= bottom_inset;
    let w = full.width();
    let slot = ui.painter().add(Shape::Noop);
    let margin = egui::Margin { left: 14, right: 14, top: (HEADER + 12.0) as i8, bottom: 14 };
    let inner = egui::Frame::NONE.inner_margin(margin).show(ui, |ui| {
        ui.set_width(w - 28.0);
        if fill {
            // Exactly the space given: content that takes all it can (a scroll
            // area) mustn't push the frame past `bottom_inset`.
            // A window being minimised has no height at all for a frame.
            let height = (full.height() - HEADER - 26.0).max(0.0);
            ui.set_min_height(height);
            ui.set_max_height(height);
        }
        add(ui)
    });
    let (x0, y0) = (full.left(), full.top());
    let h = inner.response.rect.height();
    let at = |x: f32, y: f32| pos2(x0 + x, y0 + y);

    let mut cv = Canvas::new(ui);
    let one = cv.one;
    // Background; the top 3 px stay clear so the tabs stand proud.
    cv.fill(Rect::from_min_max(at(0.0, 3.0), at(w, h)), BACK);
    // 8 px border below the header line (pen alignment: inset).
    cv.add(Shape::rect_stroke(Rect::from_min_max(at(0.0, 17.0), at(w, h)), 0.0, Stroke::new(8.0, BORDER), StrokeKind::Inside));
    cv.border(Rect::from_min_max(at(1.0, 23.0), at(w - 1.0, h - 1.0)), white(26), 0.0);
    cv.border(Rect::from_min_max(at(0.0, 24.0), at(w, h)), OUTLINE, 0.0);
    cv.border(Rect::from_min_max(at(7.0, 23.0), at(w - 7.0, h - 7.0)), OUTLINE, 0.0);

    // Title bar: horizontal blend 14 → 41 → 41 → 14, gloss, shine, outline.
    let title_r = Rect::from_min_max(at(30.0, HEADER_OFFSET), at(w - 37.0, HEADER));
    cv.hblend(title_r, &[(0.0, g(14)), (0.4, g(41)), (0.6, g(41)), (1.0, g(14))]);
    cv.fill(Rect::from_min_max(title_r.min, at(w - 37.0, 12.0)), white(42));
    cv.hline(title_r.left(), title_r.right(), y0 + HEADER_OFFSET + 1.0, g(100));
    cv.hline(title_r.left(), title_r.right(), y0 + HEADER_OFFSET, OUTLINE);

    // Corner tabs (the original GraphicsPath): gradient 48 → 4, gloss, highlight, outline.
    let tabs = tab_polygons(w).map(|t| t.map(|p| at(p.x, p.y)));
    for tab in tabs.iter().map(|t| &t[..]) {
        cv.poly_vgrad(tab, y0, y0 + HEADER, g(48), g(4));
        let gloss = clip_below(tab, y0 + 11.0);
        if gloss.len() >= 3 {
            cv.add(Shape::convex_polygon(gloss, white(15), Stroke::NONE));
        }
        // egui strokes are centred on the path; pull each line half a pixel
        // inward so the outline covers the edge pixels exactly (GDI draws on
        // pixel rows), with the highlight on the next pixel in.
        let c = centroid(tab);
        let inward = |d: f32| -> Vec<Pos2> { tab.iter().map(|q| *q + (c - *q).normalized() * d).collect() };
        cv.add(Shape::closed_line(inward(1.5 * one), Stroke::new(one, white(15))));
        cv.add(Shape::closed_line(inward(0.5 * one), Stroke::new(one, OUTLINE)));
    }

    // Title text (shadowed, centred and nudged left as in the original), icon.
    let tsize = layout(ui, title, TITLE, TEXT).size();
    let nudge = if controls == Controls::None { 0.0 } else { 20.0 };
    let tpos = pos2((x0 + (w - tsize.x) / 2.0 - nudge).round(), text_top(y0 + HEADER_OFFSET, y0 + HEADER, TITLE));
    shadow_text(&mut cv, ui, tpos, title, TITLE, TEXT);
    if let Some(tex) = icon {
        let ir = Rect::from_min_size(at(11.0, 4.0), vec2(16.0, 16.0));
        cv.add(Shape::image(tex, ir, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE));
    }

    // Window buttons in the right tab.
    let mut actions = FormActions::default();
    let buttons: &[WinButton] = match controls {
        Controls::Window { maximized: false } => &[WinButton::Minimize, WinButton::Maximize, WinButton::Close],
        Controls::Window { maximized: true } => &[WinButton::Minimize, WinButton::Restore, WinButton::Close],
        Controls::CloseOnly => &[WinButton::Close],
        Controls::None => &[],
    };
    const BW: f32 = 20.0;
    let mut bx = x0 + w - 7.0;
    for &kind in buttons.iter().rev() {
        bx -= BW;
        let br = Rect::from_min_size(pos2(bx, y0 + 4.0), vec2(BW - 2.0, 16.0));
        let resp = ui.interact(br, ui.scope_id().with(("deumos-form-btn", kind as u8)), Sense::click());
        let name = match kind {
            WinButton::Minimize => "minimize",
            WinButton::Maximize => "maximize",
            WinButton::Restore => "restore",
            WinButton::Close => "close",
        };
        auto::record(ui, "window-button", name, "", br);
        let (hovered, down) = (resp.hovered(), resp.is_pointer_button_down_on());
        if hovered || down {
            paint_button_state(&mut cv, br, hovered, down, false, g(20));
            if kind == WinButton::Close {
                // Muted red so "close" reads as close, without leaving the palette.
                cv.fill(br.shrink(one), Color32::from_rgba_unmultiplied(170, 35, 35, if down { 120 } else { 90 }));
            }
        }
        let col = if hovered { TEXT } else { g(190) };
        let c = pos2(snap(br.center().x, one), snap(br.center().y, one) + if down { one } else { 0.0 });
        window_icon(&mut cv, kind, c + vec2(one, one), Color32::BLACK, one);
        window_icon(&mut cv, kind, c, col, one);
        if resp.clicked() {
            match kind {
                WinButton::Minimize => actions.minimize = true,
                WinButton::Maximize | WinButton::Restore => actions.maximize = true,
                WinButton::Close => actions.close = true,
            }
        }
    }
    cv.paint_at(ui.painter(), slot);

    let drag = ui.interact(
        Rect::from_min_max(at(0.0, 0.0), pos2(bx, y0 + HEADER)),
        ui.scope_id().with("deumos-form-header"),
        Sense::click_and_drag(),
    );
    actions.drag = drag.drag_started();
    actions.double_click = drag.double_clicked();
    actions.drag_delta = drag.drag_delta();
    actions.header_hovered = drag.hovered() || drag.dragged();
    (inner.inner, actions)
}

/// A dialog window in the Deumos frame (installer, uninstaller): moves by its
/// title bar, close button only, fixed size.
pub fn dialog_frame<R>(ui: &mut Ui, title: &str, icon: Option<egui::TextureId>, bottom_inset: f32, add: impl FnOnce(&mut Ui) -> R) -> R {
    let ctx = ui.ctx().clone();
    let (r, a) = form_inset(ui, title, icon, Controls::CloseOnly, true, bottom_inset, add);
    if a.drag {
        ctx.send_viewport_cmd(ViewportCommand::StartDrag);
    }
    if a.close {
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }
    r
}

/// A dialog's buttons: right-aligned, added primary first so it ends up
/// furthest right.
pub fn dialog_buttons<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), add).inner
}

/// A top-level borderless window in the Deumos frame: handles moving, the
/// window buttons and resizing from the edges.
pub fn window_frame<R>(
    ui: &mut Ui,
    title: &str,
    icon: Option<egui::TextureId>,
    bottom_inset: f32,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    let ctx = ui.ctx().clone();
    let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
    let (r, a) = form_inset(ui, title, icon, Controls::Window { maximized }, true, bottom_inset, add);
    if a.drag {
        ctx.send_viewport_cmd(ViewportCommand::StartDrag);
    }
    if a.maximize || a.double_click {
        ctx.send_viewport_cmd(ViewportCommand::Maximized(!maximized));
    }
    if a.minimize {
        ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
    }
    if a.close {
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }
    if !maximized {
        edge_resize(&ctx);
    }
    r
}

fn edge_resize(ctx: &egui::Context) {
    use egui::viewport::ResizeDirection as D;
    let screen = ctx.content_rect();
    let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) else { return };
    const E: f32 = 6.0;
    let (l, r) = (pos.x - screen.left() < E, screen.right() - pos.x < E);
    let (t, b) = (pos.y - screen.top() < E, screen.bottom() - pos.y < E);
    let dir = match (l, r, t, b) {
        (true, _, true, _) => Some((D::NorthWest, CursorIcon::ResizeNorthWest)),
        (_, true, true, _) => Some((D::NorthEast, CursorIcon::ResizeNorthEast)),
        (true, _, _, true) => Some((D::SouthWest, CursorIcon::ResizeSouthWest)),
        (_, true, _, true) => Some((D::SouthEast, CursorIcon::ResizeSouthEast)),
        (true, ..) => Some((D::West, CursorIcon::ResizeWest)),
        (_, true, ..) => Some((D::East, CursorIcon::ResizeEast)),
        (_, _, true, _) => Some((D::North, CursorIcon::ResizeNorth)),
        (_, _, _, true) => Some((D::South, CursorIcon::ResizeSouth)),
        _ => None,
    };
    if let Some((d, cursor)) = dir {
        ctx.set_cursor_icon(cursor);
        if ctx.input(|i| i.pointer.primary_pressed()) {
            ctx.send_viewport_cmd(ViewportCommand::BeginResize(d));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_keeps_top_part_of_tab() {
        let tab = [pos2(3.0, 0.0), pos2(31.0, 0.0), pos2(55.0, 24.0), pos2(0.0, 24.0), pos2(0.0, 3.0)];
        let c = clip_below(&tab, 11.0);
        assert!(c.iter().all(|p| p.y <= 11.0 + 1e-4));
        // The slanted edge (31,0)→(55,24) crosses y=11 at x=42.
        assert!(c.iter().any(|p| (p.x - 42.0).abs() < 0.01 && (p.y - 11.0).abs() < 1e-4), "{c:?}");
    }

    #[test]
    fn gradient_endpoints() {
        assert_eq!(lerp_color(g(48), g(4), 0.0), g(48));
        assert_eq!(lerp_color(g(48), g(4), 1.0), g(4));
    }
}
