//! Small pictures for buttons where words would take too much room.

use egui::{pos2, vec2, Color32, Pos2, Rect, Response, Shape, Stroke, StrokeKind, Ui};

use crate::TEXT;

/// About a key of a phone's keyboard, which they sit next to.
pub const SIZE: egui::Vec2 = vec2(36.0, 36.0);

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Icon {
    Paste,
    Send,
    Stop,
    Close,
    Keyboard,
    Eye,
}

/// A button with a picture. Its name is for screen readers.
pub fn icon_button(ui: &mut Ui, icon: Icon, name: &str, enabled: bool, color: Option<Color32>) -> Response {
    let r = ui.add_enabled_ui(enabled, |ui| crate::button_sized(ui, "", SIZE, crate::BODY, false, None)).inner;
    r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, name));
    let color = if enabled { color.unwrap_or(TEXT) } else { Color32::from_gray(80) };
    draw(ui, icon, Rect::from_center_size(r.rect.center(), vec2(18.0, 18.0)), color);
    r
}

/// `r` is square.
pub fn draw(ui: &Ui, icon: Icon, r: Rect, color: Color32) {
    // Places in it, 0..1.
    let at = |x: f32, y: f32| -> Pos2 { r.min + r.size() * vec2(x, y) };
    let part = |x0: f32, y0: f32, x1: f32, y1: f32| Rect::from_min_max(at(x0, y0), at(x1, y1));
    let line = Stroke::new((r.width() / 12.0).max(1.0), color);
    let p = ui.painter();
    match icon {
        Icon::Close => {
            p.line_segment([at(0.15, 0.15), at(0.85, 0.85)], line);
            p.line_segment([at(0.85, 0.15), at(0.15, 0.85)], line);
        }
        Icon::Stop => {
            p.rect_filled(part(0.2, 0.2, 0.8, 0.8), 0.0, color);
        }
        Icon::Send => {
            // A paper plane: two wings, with the fold between them.
            p.add(Shape::convex_polygon(vec![at(0.05, 0.1), at(1.0, 0.5), at(0.2, 0.45)], color, Stroke::NONE));
            p.add(Shape::convex_polygon(vec![at(0.2, 0.55), at(1.0, 0.5), at(0.05, 0.9)], color, Stroke::NONE));
        }
        Icon::Paste => {
            p.rect_stroke(part(0.14, 0.12, 0.86, 1.0), 1.0, line, StrokeKind::Inside);
            p.rect_filled(part(0.32, 0.0, 0.68, 0.24), 1.0, color);
            for y in [0.44, 0.61, 0.78] {
                p.line_segment([at(0.32, y), at(0.68, y)], Stroke::new(1.0, color));
            }
        }
        Icon::Eye => {
            // Two lids that meet in the corners, and the pupil.
            let lid = |up: f32| (0..=12).map(|i| i as f32 / 12.0).map(|x| at(x, 0.5 + up * 0.32 * (x * std::f32::consts::PI).sin())).collect();
            p.add(Shape::line(lid(-1.0), line));
            p.add(Shape::line(lid(1.0), line));
            p.circle_filled(at(0.5, 0.5), r.width() * 0.15, color);
        }
        Icon::Keyboard => {
            p.rect_stroke(part(0.0, 0.18, 1.0, 0.82), 1.0, line, StrokeKind::Inside);
            for (y, xs) in [(0.38, [0.2, 0.4, 0.6, 0.8]), (0.53, [0.2, 0.4, 0.6, 0.8])] {
                for x in xs {
                    p.rect_filled(Rect::from_center_size(at(x, y), vec2(2.0, 2.0)), 0.0, color);
                }
            }
            p.line_segment([pos2(at(0.28, 0.0).x, at(0.0, 0.68).y), pos2(at(0.72, 0.0).x, at(0.0, 0.68).y)], Stroke::new(2.0, color));
        }
    }
}
