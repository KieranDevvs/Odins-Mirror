//! "Are you sure?": a question over the whole window. Everything behind it is
//! dimmed and doesn't react until it's answered.

use egui::{vec2, Area, Context, Id, Key, Modifiers, Order, Rect, RichText, Sense, Ui};

use crate::{black, card, safe_area, touch, touch_button, button, dialog_buttons, BACK, BAD, MUTED, TEXT};

/// Yes can't be chosen sooner than this, so the second half of a double click
/// on whatever opened the question isn't an answer to it.
pub const THINK: f64 = 0.5;

/// A card in the middle of the window, over everything, that dims what's behind
/// it and keeps it from reacting.
pub fn over(ctx: &Context, name: &str, title: &str, add: impl FnOnce(&mut Ui)) {
    let id = Id::unique((name, ctx.viewport_id()));
    let screen = ctx.content_rect();
    let sheet = Area::new(id.with("sheet")).order(Order::Foreground).fixed_pos(screen.min).constrain(false).fade_in(false).show(ctx, |ui| {
        let (r, _) = ui.allocate_exact_size(screen.size(), Sense::CLICK | Sense::DRAG);
        ui.painter().rect_filled(r, 0.0, black(150));
    });
    ctx.move_to_top(sheet.response.layer_id);

    let size_id = id.with("height");
    let width = 360.0_f32.min(screen.width() - 24.0).floor();
    let height: f32 = ctx.data(|d| d.get_temp(size_id)).unwrap_or(150.0);
    let screen = safe_area(ctx);
    let pos = (screen.center() - vec2(width, height) / 2.0).round();
    let out = Area::new(id).order(Order::Foreground).fixed_pos(pos).constrain(false).fade_in(false).show(ctx, |ui| {
        ui.set_width(width);
        let back = ui.painter().add(egui::Shape::Noop);
        card(ui, title, add);
        let r = ui.min_rect();
        // Solid behind the card, which leaves its title tab's corner open.
        ui.painter().set(back, egui::Shape::rect_filled(Rect::from_min_max(r.min + vec2(0.0, 13.0), r.max), 0.0, BACK));
    });
    ctx.move_to_top(out.response.layer_id);
    let h = out.response.rect.height();
    if (h - height).abs() > 0.5 {
        ctx.data_mut(|d| d.insert_temp(size_id, h));
        ctx.request_discard("card sized to its content");
    }
}

/// Something to be sure about. Keep it until `show` gives an answer.
#[derive(Clone, Debug)]
pub struct Question {
    pub question: String,
    /// What to know before saying yes.
    pub detail: String,
    /// When it was first drawn (egui's clock).
    since: Option<f64>,
}

impl Question {
    pub fn new(question: impl Into<String>, detail: impl Into<String>) -> Self {
        Self { question: question.into(), detail: detail.into(), since: None }
    }

    /// Draw it. `Some(true)` for Yes; `Some(false)` for No or Escape. Clicks
    /// outside do nothing: it takes an answer.
    pub fn show(&mut self, ctx: &Context) -> Option<bool> {
        let now = ctx.input(|i| i.time);
        let first = self.since.is_none();
        let since = *self.since.get_or_insert(now);
        if first {
            // Enter mustn't press a button that had the focus behind it.
            ctx.memory_mut(|m| {
                if let Some(f) = m.focused() {
                    m.surrender_focus(f);
                }
            });
        }
        let mut answer = None;
        over(ctx, "om-question", "Are you sure?", |ui| {
            ui.add(egui::Label::new(RichText::new(&self.question).color(TEXT)).wrap());
            if !self.detail.is_empty() {
                ui.add(egui::Label::new(RichText::new(&self.detail).color(MUTED)).wrap());
            }
            ui.add_space(6.0);
            let ready = now - since >= THINK;
            if !ready {
                ctx.request_repaint_after_secs((THINK - (now - since)) as f32 + 0.01);
            }
            if touch() {
                ui.horizontal(|ui| {
                    let w = (ui.available_width() - 8.0) / 2.0;
                    if ui.add_enabled_ui(ready, |ui| touch_button(ui, "Yes", w, false, Some(BAD))).inner.clicked() {
                        answer = Some(true);
                    }
                    if touch_button(ui, "No", w, false, None).clicked() {
                        answer = Some(false);
                    }
                });
            } else {
                let w = ui.available_width();
                ui.allocate_ui(vec2(w, 26.0), |ui| {
                    dialog_buttons(ui, |ui| {
                        if button(ui, "No").clicked() {
                            answer = Some(false);
                        }
                        if ui.add_enabled_ui(ready, |ui| button(ui, "Yes")).inner.clicked() {
                            answer = Some(true);
                        }
                    })
                });
            }
        });
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            answer = Some(false);
        }
        if answer.is_some() {
            ctx.request_repaint();
        }
        answer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{pos2, Event, PointerButton, Pos2, RawInput};

    struct Window {
        ctx: Context,
        time: f64,
        q: Option<Question>,
        answers: Vec<bool>,
        behind: usize,
    }

    impl Window {
        fn new() -> Self {
            let ctx = Context::default();
            crate::apply(&ctx);
            let mut w = Self { ctx, time: 0.0, q: Some(Question::new("Turn off Office laptop?", "Unsaved work is lost.")), answers: vec![], behind: 0 };
            w.frame(vec![]);
            w.frame(vec![]);
            w
        }

        fn frame(&mut self, events: Vec<Event>) {
            self.time += 1.0 / 60.0;
            let screen = Rect::from_min_size(Pos2::ZERO, vec2(580.0, 500.0));
            let raw = RawInput { screen_rect: Some(screen), time: Some(self.time), events, focused: true, ..Default::default() };
            let (q, answers, behind) = (&mut self.q, &mut self.answers, &mut self.behind);
            let mut out = self.ctx.clone().run_ui(raw, |ui| {
                *behind += ui.interact(screen, Id::unique("behind"), Sense::click()).clicked() as usize;
                if let Some(a) = q.as_mut().and_then(|q| q.show(ui.ctx())) {
                    answers.push(a);
                    *q = None;
                }
            });
            out.textures_delta.clear();
        }

        /// At the card's bottom right: Yes, then No.
        fn button(&self, label: &str) -> Pos2 {
            let id = Id::unique(("om-question", self.ctx.viewport_id()));
            let r = self.ctx.memory(|m| m.area_rect(id)).expect("on screen");
            r.right_bottom() - vec2(if label == "No" { 30.0 } else { 80.0 }, 24.0)
        }

        fn click(&mut self, p: Pos2) {
            let ev = |pressed| Event::PointerButton { pos: p, button: PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
            self.frame(vec![Event::PointerMoved(p)]);
            self.frame(vec![ev(true)]);
            self.frame(vec![ev(false)]);
        }
    }

    #[test]
    fn only_a_considered_yes_is_a_yes() {
        let mut w = Window::new();
        let yes = w.button("Yes");
        w.click(yes);
        assert!(w.answers.is_empty(), "too soon to be meant");
        w.click(pos2(10.0, 10.0));
        assert!(w.answers.is_empty() && w.behind == 0, "a click outside did something");
        for _ in 0..40 {
            w.frame(vec![]);
        }
        w.click(yes);
        assert_eq!(w.answers, [true]);

        let mut w = Window::new();
        let no = w.button("No");
        w.click(no);
        assert_eq!(w.answers, [false]);

        let mut w = Window::new();
        let esc = |pressed| Event::Key { key: Key::Escape, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE };
        w.frame(vec![esc(true)]);
        assert_eq!(w.answers, [false]);

        let mut w = Window::new();
        let enter = |pressed| Event::Key { key: Key::Enter, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE };
        for _ in 0..40 {
            w.frame(vec![]);
        }
        w.frame(vec![enter(true)]);
        assert!(w.answers.is_empty(), "Enter alone said yes");
    }
}
