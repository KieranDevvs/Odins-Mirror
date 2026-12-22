//! Cut, Copy, Paste and Select all for text boxes: right-click one, hold a
//! finger on it, or tap an empty one that's already being typed in. The theme's
//! boxes all have it.

use std::sync::{Arc, Mutex};

use egui::text::{CCursor, CCursorRange};
use egui::text_edit::TextEditState;
use egui::{pos2, Context, Event, Id, Pos2, Response, ViewportCommand};

use crate::menu::{self, Item, NOTE};
use crate::{safe_area, touch, TOUCH_H};

type Give = Box<dyn FnOnce(String) + Send>;
type Read = Arc<dyn Fn(Give) + Send + Sync>;
/// Text on its way to a box, from whatever thread read the clipboard.
type Pasted = Arc<Mutex<Option<(Id, String)>>>;

/// Where Paste gets its text, on systems whose clipboard egui can't read
/// (Android). An empty text: the clipboard has none.
pub fn paste_from(ctx: &Context, read: impl Fn(Give) + Send + Sync + 'static) {
    ctx.data_mut(|d| d.insert_temp::<Read>(Id::unique("om-paste-from"), Arc::new(read)));
}

fn pasted(ctx: &Context) -> Pasted {
    ctx.data_mut(|d| d.get_temp_mut_or_default::<Pasted>(Id::unique("om-pasted")).clone())
}

/// What a menu asked of the box, which does it itself in the next frame.
fn asked() -> Id {
    Id::unique("om-edit-asked")
}

/// Put the clipboard's text in box `id`, where its cursor is.
pub fn paste(ctx: &Context, id: Id) {
    ctx.memory_mut(|m| m.request_focus(id));
    let Some(read) = ctx.data(|d| d.get_temp::<Read>(Id::unique("om-paste-from"))) else {
        ctx.send_viewport_cmd(ViewportCommand::RequestPaste);
        return;
    };
    let (to, again) = (pasted(ctx), ctx.clone());
    read(Box::new(move |text| {
        *to.lock().unwrap() = Some((id, text));
        again.request_repaint();
    }));
}

/// Before a box is drawn: hand the one being typed in what's meant for it.
pub(crate) fn before(ctx: &Context) {
    let Some(focused) = ctx.memory(|m| m.focused()) else { return };
    let text = pasted(ctx).lock().unwrap().take_if(|(id, text)| *id == focused && !text.is_empty());
    if let Some((_, text)) = text {
        // A line end copied along with a password isn't part of it.
        let text = text.trim_end_matches(['\r', '\n']).to_string();
        ctx.input_mut(|i| i.events.push(Event::Paste(text)));
    }
    let event = ctx.data(|d| d.get_temp::<(Id, Event)>(asked())).filter(|(id, _)| *id == focused);
    if let Some((_, event)) = event {
        ctx.data_mut(|d| d.remove::<(Id, Event)>(asked()));
        ctx.input_mut(|i| i.events.push(event));
    }
}

/// How a box was before a finger or button went down on it, which moves its cursor.
#[derive(Clone, Copy, Default)]
struct Seen {
    focused: bool,
    selected: Option<CCursorRange>,
    /// What the open menu is about. (Boxes forget their selection without the focus.)
    chosen: Option<CCursorRange>,
    at: Pos2,
    /// Paste found nothing.
    nothing: bool,
}

/// After a box is drawn: its menu. `whole` is the box around the `text`.
pub(crate) fn menu(whole: &Response, text: &Response, empty: bool, password: bool) {
    let (ctx, id) = (&text.ctx, text.id);
    // A box in a menu can't have one: there's only one menu at a time.
    if !text.enabled() || (menu::any_open(ctx) && !menu::is_open(ctx, id)) {
        return;
    }
    let key = id.with("om-edit");
    let mut seen: Seen = ctx.data(|d| d.get_temp(key)).unwrap_or_default();
    let range = || TextEditState::load(ctx, id).and_then(|s| s.cursor.char_range());
    let select = |r: CCursorRange| {
        let mut s = TextEditState::load(ctx, id).unwrap_or_default();
        s.cursor.set_char_range(Some(r));
        s.store(ctx, id);
    };

    let held = whole.secondary_clicked() || text.secondary_clicked();
    let tapped = touch() && empty && seen.focused && (whole.clicked() || text.clicked());
    if let Some(p) = ctx.input(|i| i.pointer.interact_pos()).filter(|_| held || tapped) {
        // On the selection: that's what the menu is for.
        if let (Some(was), Some(now)) = (seen.selected, range()) {
            let was_at = was.as_sorted_char_range();
            if now.is_empty() && (was_at.start..=was_at.end).contains(&now.primary.index) {
                select(was);
            }
        }
        // With a finger, clear of the box: below it, or above it if there's no room.
        let (r, bottom) = (whole.rect, safe_area(ctx).bottom());
        let tall = 4.0 * TOUCH_H + 12.0;
        let clear = if r.bottom() + 4.0 + tall < bottom { r.bottom() + 4.0 } else { r.top() - 4.0 - tall };
        seen.at = if touch() { pos2(p.x, clear) } else { p };
        (seen.nothing, seen.chosen) = (false, range());
        menu::open(ctx, id, seen.at);
    }
    if pasted(ctx).lock().unwrap().take_if(|(to, text)| *to == id && text.is_empty()).is_some() {
        seen.nothing = true;
        menu::open(ctx, id, seen.at);
    }

    if text.changed() {
        menu::close(ctx); // Typing goes on.
    }
    if !menu::is_open(ctx, id) {
        seen.chosen = range(); // For Shift+F10, which opens it below.
    }
    let mut all = false;
    let again = || {
        if let Some(r) = seen.chosen {
            select(r);
        }
    };
    let ask = |event| {
        again();
        ctx.memory_mut(|m| m.request_focus(id));
        ctx.data_mut(|d| d.insert_temp(asked(), (id, event)));
        ctx.request_repaint();
    };
    let rows = |m: &mut menu::Menu| {
        if seen.nothing {
            m.note("There's no text on the clipboard.", NOTE);
        }
        let can = seen.chosen.is_some_and(|r| !r.is_empty()) && !password;
        if m.item(Item::new("Cut").enabled(can)) {
            ask(Event::Cut);
        }
        if m.item(Item::new("Copy").enabled(can)) {
            ask(Event::Copy);
        }
        if m.item("Paste") {
            again();
            paste(ctx, id);
        }
        all = m.item(Item::new("Select all").enabled(!empty));
    };
    // With a mouse it also opens by Shift+F10.
    let open = if touch() { menu::show(ctx, id, rows) } else { menu::context(text, rows) };
    if all {
        let whole = CCursorRange::two(CCursor::default(), CCursor::new(usize::MAX));
        select(whole);
        seen.chosen = Some(whole);
        ctx.memory_mut(|m| m.request_focus(id));
        // With a finger there's no other way to then say what to do with it.
        if touch() {
            menu::open(ctx, id, seen.at);
        }
    }
    // The phone's keyboard stays up, so nothing moves under the finger.
    if touch() && (open || all) && !ctx.memory(|m| m.has_focus(id)) {
        ctx.memory_mut(|m| m.request_focus(id));
    }

    if !open && !ctx.input(|i| i.pointer.any_down()) {
        (seen.focused, seen.selected) = (text.has_focus(), range().filter(|r| !r.is_empty()));
    }
    ctx.data_mut(|d| d.insert_temp(key, seen));
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{vec2, Modifiers, PointerButton, RawInput, Rect};

    struct Window {
        ctx: Context,
        time: f64,
        text: String,
        password: bool,
        rect: Rect,
        copied: Vec<String>,
        /// The text on screen.
        seen: String,
    }

    impl Window {
        fn new(text: &str, password: bool, clipboard: &'static str) -> Self {
            let ctx = Context::default();
            crate::apply(&ctx);
            paste_from(&ctx, move |give| give(clipboard.into()));
            let mut w = Self { ctx, time: 0.0, text: text.into(), password, rect: Rect::NOTHING, copied: vec![], seen: String::new() };
            w.frame(vec![]);
            w.frame(vec![]);
            w
        }

        fn frame(&mut self, events: Vec<Event>) {
            self.time += 1.0 / 60.0;
            let screen = Rect::from_min_size(Pos2::ZERO, vec2(500.0, 400.0));
            let raw = RawInput { screen_rect: Some(screen), time: Some(self.time), events, focused: true, ..Default::default() };
            let (text, password, rect) = (&mut self.text, self.password, &mut self.rect);
            let mut out = self.ctx.clone().run_ui(raw, |ui| {
                let field = if password { crate::password_field } else { crate::text_field };
                *rect = field(ui, text, "hint", 200.0).rect;
            });
            out.textures_delta.clear();
            self.seen = out.shapes.iter().filter_map(|s| if let egui::Shape::Text(t) = &s.shape { Some(t.galley.text()) } else { None }).collect();
            self.copied.extend(out.platform_output.commands.into_iter().filter_map(|c| match c {
                egui::OutputCommand::CopyText(t) => Some(t),
                _ => None,
            }));
        }

        fn click(&mut self, p: Pos2, button: PointerButton) {
            let ev = |pressed| Event::PointerButton { pos: p, button, pressed, modifiers: Modifiers::NONE };
            self.frame(vec![Event::PointerMoved(p)]);
            self.frame(vec![ev(true)]);
            self.frame(vec![ev(false)]);
            for _ in 0..30 {
                self.frame(vec![]);
            }
        }

        /// Open the menu and choose its `n`th row.
        fn choose(&mut self, n: usize) {
            let at = self.rect.left_center() + vec2(4.0, 0.0);
            self.click(at, PointerButton::Secondary);
            assert!(menu::any_open(&self.ctx));
            self.click(at + vec2(30.0, 4.0 + 24.0 * (n as f32 + 0.5)), PointerButton::Primary);
        }
    }

    const COPY: usize = 1;
    const PASTE: usize = 2;
    const ALL: usize = 3;

    #[test]
    fn pastes_into_a_password_without_its_line_end() {
        let mut w = Window::new("", true, "made up\r\n");
        w.choose(PASTE);
        assert_eq!(w.text, "made up");
        assert!(!menu::any_open(&w.ctx));
    }

    #[test]
    fn copies_and_replaces_what_is_selected() {
        let mut w = Window::new("one two", false, "three");
        w.choose(COPY);
        assert!(w.copied.is_empty(), "nothing is selected");
        menu::close(&w.ctx);
        w.choose(ALL);
        w.choose(COPY);
        assert_eq!(w.copied, ["one two"]);
        w.choose(PASTE);
        assert_eq!(w.text, "three");
    }

    #[test]
    fn never_copies_a_password() {
        let mut w = Window::new("made up", true, "");
        w.choose(ALL);
        w.choose(COPY);
        assert!(w.copied.is_empty());
    }

    #[test]
    fn shows_a_password_while_its_eye_is_held() {
        let mut w = Window::new("made up", true, "");
        w.click(w.rect.left_center() + vec2(4.0, 0.0), PointerButton::Primary);
        let focused = w.ctx.memory(|m| m.focused());
        assert!(focused.is_some() && !w.seen.contains("made up"));
        let eye = w.rect.right_center() + vec2(12.0, 0.0);
        let press = |pressed| Event::PointerButton { pos: eye, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
        w.frame(vec![Event::PointerMoved(eye)]);
        assert!(!w.seen.contains("made up"), "pointing at it isn't enough");
        let touch = |phase| Event::Touch { device_id: egui::TouchDeviceId(0), id: egui::TouchId(0), phase, pos: eye, force: None };
        // With the mouse, then with a finger, which egui treats as asking for a menu after a while.
        for finger in [false, true] {
            let with = |phase, e| if finger { vec![touch(phase), e] } else { vec![e] };
            w.frame(with(egui::TouchPhase::Start, press(true)));
            for _ in 0..180 {
                w.frame(vec![]);
                assert!(w.seen.contains("made up"), "finger: {finger}");
                assert!(!menu::any_open(&w.ctx));
            }
            w.frame(with(egui::TouchPhase::End, press(false)));
            w.frame(vec![]);
            assert!(!w.seen.contains("made up"));
            assert_eq!(w.ctx.memory(|m| m.focused()), focused, "typing goes on");
        }
    }

    #[test]
    fn says_when_there_is_nothing_to_paste() {
        let mut w = Window::new("kept", false, "");
        w.choose(PASTE);
        assert!(menu::any_open(&w.ctx), "open again, with the reason");
        assert_eq!(w.text, "kept");
    }
}
