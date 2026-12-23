//! Menus as a phone shows them: a submenu takes its parent's place and has a
//! Back row. In a process of its own, as touch is on or off for all of it.

use egui::{pos2, vec2, Context, Event, Id, Modifiers, PointerButton, Pos2, RawInput, Rect, Sense};
use om_ui::menu;

const SCREEN: Rect = Rect { min: pos2(0.0, 0.0), max: pos2(400.0, 800.0) };

struct Phone {
    ctx: Context,
    time: f64,
    /// The menu on screen, and where the marker at its top is.
    page: Option<(&'static str, Rect)>,
}

impl Phone {
    fn frame(&mut self, events: Vec<Event>) {
        self.time += 1.0 / 60.0;
        let raw = RawInput { screen_rect: Some(SCREEN), time: Some(self.time), events, focused: true, ..Default::default() };
        let page = &mut self.page;
        let mut out = self.ctx.clone().run_ui(raw, |ui| {
            *page = None;
            let mut at = |m: &mut menu::Menu, name| {
                if let Some(r) = m.custom(0.0, |ui| ui.label("Marker").rect) {
                    *page = Some((name, r));
                }
            };
            let r = ui.interact(Rect::from_min_size(pos2(20.0, 60.0), vec2(300.0, 40.0)), Id::unique("a row"), Sense::click());
            menu::context(&r, |m| {
                at(m, "main");
                m.submenu("Power", |m| {
                    at(m, "power");
                    m.submenu("Sleep", |m| {
                        at(m, "sleep");
                        m.age();
                        m.item("Yes");
                    });
                });
            });
        });
        out.textures_delta.clear();
    }

    fn tap(&mut self, p: Pos2, button: PointerButton) {
        let ev = |pressed| Event::PointerButton { pos: p, button, pressed, modifiers: Modifiers::NONE };
        self.frame(vec![Event::PointerMoved(p)]);
        self.frame(vec![ev(true)]);
        self.frame(vec![ev(false)]);
        for _ in 0..30 {
            self.frame(vec![]);
        }
    }

    fn name(&self) -> &'static str {
        self.page.map_or("closed", |p| p.0)
    }

    /// The row under the marker, and the Back row above it.
    fn below(&self) -> Pos2 {
        self.page.unwrap().1.center_bottom() + vec2(0.0, 28.0)
    }

    fn back(&self) -> Pos2 {
        self.page.unwrap().1.center_top() - vec2(0.0, 36.0)
    }
}

#[test]
fn back_goes_up_one_menu_at_a_time() {
    let ctx = Context::default();
    om_ui::apply(&ctx);
    om_ui::use_touch();
    let mut p = Phone { ctx, time: 0.0, page: None };
    p.frame(vec![]);
    p.tap(pos2(60.0, 80.0), PointerButton::Secondary);
    assert_eq!(p.name(), "main");
    p.tap(p.below(), PointerButton::Primary);
    assert_eq!(p.name(), "power");
    p.tap(p.below(), PointerButton::Primary);
    assert_eq!(p.name(), "sleep");
    p.tap(p.back(), PointerButton::Primary);
    assert_eq!(p.name(), "power");
    p.tap(p.back(), PointerButton::Primary);
    assert_eq!(p.name(), "main");
}
