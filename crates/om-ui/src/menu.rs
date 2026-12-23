//! Context menus in the theme: right-click (or hold a finger on) something to
//! open its menu.
//!
//! ```ignore
//! menu::context(&row, |m| {
//!     if m.item("Copy address") { ... }
//!     m.submenu("Power", |m| { ... });          // as deep as you like
//!     m.custom(180.0, |ui| text_field(ui, ...)); // any control
//! });
//! ```
//!
//! The closure runs every frame while the menu is open, so what it shows is
//! always current. Items close the menu; checks and controls leave it open.
//! With a mouse, submenus open beside their row when it's pointed at; on a
//! phone (`use_touch`) they take the menu's place, with a Back row. Menus
//! taller than the window scroll. Arrows, Enter and Escape work too, and
//! Shift+F10 opens the menu of what has the keyboard focus.

use egui::{pos2, vec2, Align, Area, Color32, Context, CursorIcon, Id, Key, Modifiers, Order, Pos2, Rect, Response, RichText, Sense, Shape, Stroke, Ui};

use crate::{auto, black, g, layout, paint_lit_row, paint_menu_panel, safe_area, scroll_area_sized, shadow_text, text_top, touch, white, Canvas, BAD, BODY, GOOD, MUTED, OUTLINE, TEXT, TOUCH_H, WARN};

/// Space between a menu's edge and its rows.
const PAD: f32 = 4.0;
/// Room left of the text (ticks and Back's arrow) and right of it (submenu arrows).
const LEFT: f32 = 20.0;
const RIGHT: f32 = 22.0;
const ROW: f32 = 24.0;
const MIN_W: f32 = 160.0;
const MAX_W: f32 = 300.0;
const TOUCH_W: f32 = 264.0;
/// Room kept between a menu and the window's edge.
const EDGE_GAP: f32 = 4.0;
/// How long the mouse rests on a row before its submenu opens, and before an
/// open one gives way to another row (so passing over rows doesn't flicker).
const OPEN_AFTER: f64 = 0.12;
const SWITCH_AFTER: f64 = 0.25;

/// A row's text and looks. A plain `&str` will do for most.
pub struct Item<'a> {
    text: &'a str,
    color: Option<Color32>,
    enabled: bool,
    current: bool,
}

impl<'a> Item<'a> {
    pub fn new(text: &'a str) -> Self {
        Self { text, color: None, enabled: true, current: false }
    }
    pub fn good(self) -> Self {
        Self { color: Some(GOOD), ..self }
    }
    pub fn warn(self) -> Self {
        Self { color: Some(WARN), ..self }
    }
    pub fn bad(self) -> Self {
        Self { color: Some(BAD), ..self }
    }
    pub fn enabled(self, enabled: bool) -> Self {
        Self { enabled, ..self }
    }
    /// Marked as the one of several that's in use now.
    pub fn current(self, current: bool) -> Self {
        Self { current, ..self }
    }
}

impl<'a> From<&'a str> for Item<'a> {
    fn from(text: &'a str) -> Self {
        Self::new(text)
    }
}

// ---------------------------------------------------------------- state

/// One open menu: the first, or a submenu.
#[derive(Clone)]
struct Level {
    key: Id,
    title: String,
    /// The parent's row it belongs to.
    anchor: Rect,
    /// Where it was drawn, and the size its content wants.
    rect: Rect,
    want: egui::Vec2,
    /// Opened to the left of its parent.
    left: bool,
    /// The lit row, and how many can be.
    cursor: Option<usize>,
    count: usize,
    /// Row the mouse rests on, about to change which submenu is open.
    pending: Option<(Id, f64)>,
    opened: f64,
}

impl Level {
    fn new(key: Id, title: &str, anchor: Rect, cursor: Option<usize>, now: f64) -> Self {
        Self { key, title: title.into(), anchor, rect: Rect::NOTHING, want: egui::Vec2::ZERO, left: false, cursor, count: 0, pending: None, opened: now }
    }
}

#[derive(Clone)]
struct State {
    owner: Id,
    /// Makes each opening's ids its own (scroll offsets start at the top).
    serial: u64,
    at: Pos2,
    levels: Vec<Level>,
    /// The last pass it was drawn in: what it belongs to may be gone.
    drawn: u64,
    /// Opened with the keyboard: the focus goes back when it closes.
    refocus: bool,
}

/// One menu per window.
fn slot(ctx: &Context) -> Id {
    Id::unique(("om-menu", ctx.viewport_id()))
}

fn store(ctx: &Context, s: State) {
    let id = slot(ctx);
    ctx.data_mut(|d| d.insert_temp(id, s));
}

fn load(ctx: &Context) -> Option<State> {
    // (Asked for first: the store is locked inside `data`.)
    let id = slot(ctx);
    let s: State = ctx.data(|d| d.get_temp(id))?;
    (s.drawn + 3 > ctx.cumulative_pass_nr()).then_some(s)
}

/// Whether any menu is open in this window.
pub fn any_open(ctx: &Context) -> bool {
    load(ctx).is_some()
}

/// Whether the menu of the widget `owner` is open (to keep it lit).
pub fn is_open(ctx: &Context, owner: Id) -> bool {
    load(ctx).is_some_and(|s| s.owner == owner)
}

pub fn close(ctx: &Context) {
    let id = slot(ctx);
    ctx.data_mut(|d| d.remove::<State>(id));
}

/// The phone's Back: leave a submenu, or close the menu. False if none was open.
pub fn back(ctx: &Context) -> bool {
    let Some(mut s) = load(ctx) else { return false };
    if s.levels.len() > 1 {
        s.levels.pop();
        store(ctx, s);
    } else {
        close(ctx);
    }
    ctx.request_repaint();
    true
}

/// Open the menu of the widget `owner` at `at`. Its `context` or `show` must
/// run every frame.
pub fn open(ctx: &Context, owner: Id, at: Pos2) {
    open_with(ctx, owner, at, false);
}

fn open_with(ctx: &Context, owner: Id, at: Pos2, keyboard: bool) {
    let now = ctx.input(|i| i.time);
    let pass = ctx.cumulative_pass_nr();
    // Keys belong to the menu now, not to what had the focus.
    ctx.memory_mut(|m| {
        if let Some(f) = m.focused() {
            m.surrender_focus(f);
        }
    });
    let first = Level::new(owner, "", Rect::from_min_size(at, egui::Vec2::ZERO), keyboard.then_some(0), now);
    let s = State { owner, serial: pass, at, levels: vec![first], drawn: pass, refocus: keyboard };
    store(ctx, s);
    ctx.request_repaint();
}

// ---------------------------------------------------------------- opening

/// Give a widget a context menu: opened by a right-click, a held finger, or
/// Shift+F10 while it has the focus. True while it's open. (The widget must
/// sense clicks.)
pub fn context(resp: &Response, add: impl FnOnce(&mut Menu)) -> bool {
    let ctx = &resp.ctx;
    let mut at = None;
    if resp.enabled() {
        if resp.secondary_clicked() {
            at = resp.interact_pointer_pos().or_else(|| ctx.input(|i| i.pointer.interact_pos()));
        }
        // A right-click that closed another menu opens this one: the press
        // went to the sheet behind that menu, so it isn't a click of ours.
        let through = slot(ctx).with("through");
        if let Some(p) = ctx.data(|d| d.get_temp::<Pos2>(through)) {
            if ctx.input(|i| i.pointer.secondary_released()) && resp.interact_rect.contains(p) {
                ctx.data_mut(|d| d.remove::<Pos2>(through));
                at = Some(p);
            }
        }
        if resp.has_focus() && ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::F10)) {
            open_with(ctx, resp.id, resp.rect.left_bottom() + vec2(LEFT, 0.0), true);
        }
    }
    if let Some(p) = at {
        open(ctx, resp.id, p);
    }
    show(ctx, resp.id, add)
}

/// Draw the menu of `owner` if it's open (see `open`). True while it is.
pub fn show(ctx: &Context, owner: Id, add: impl FnOnce(&mut Menu)) -> bool {
    let Some(st) = load(ctx).filter(|s| s.owner == owner) else { return false };
    let fresh = st.serial == ctx.cumulative_pass_nr() || st.levels[0].want == egui::Vec2::ZERO;
    let screen = ctx.content_rect();

    // A sheet over the whole window: what's behind the menu doesn't react,
    // so the click or tap that dismisses a menu does nothing else.
    let sheet = Area::new(slot(ctx).with("sheet")).order(Order::Foreground).fixed_pos(screen.min).constrain(false).fade_in(false).show(ctx, |ui| {
        ui.allocate_exact_size(screen.size(), Sense::CLICK);
    });
    ctx.move_to_top(sheet.response.layer_id);

    // Keys, unless a control in the menu is using them.
    let mut key = None;
    if ctx.memory(|m| m.focused()).is_none() {
        ctx.input_mut(|i| {
            for k in [Key::ArrowDown, Key::ArrowUp, Key::ArrowLeft, Key::ArrowRight, Key::Enter, Key::Space, Key::Escape] {
                if i.consume_key(Modifiers::NONE, k) {
                    key = Some(k);
                }
            }
        });
    } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
        key = Some(Key::Escape);
    }

    let mut sh = Shared { ctx: ctx.clone(), active: st.levels.len() - 1, st, key, close: false, now: ctx.input(|i| i.time) };
    match key {
        Some(Key::Escape) => {
            sh.st.levels.pop();
            sh.close = sh.st.levels.is_empty();
        }
        Some(Key::ArrowLeft) if sh.active > 0 => {
            sh.st.levels.pop();
        }
        _ => {}
    }
    if !sh.close {
        level(&mut sh, 0, add);
    }

    // A press outside closes it.
    let outside = !fresh && ctx.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| !sh.st.shown().any(|l| l.rect.contains(p))));
    if outside {
        sh.close = true;
        if let Some(p) = ctx.input(|i| i.pointer.interact_pos().filter(|_| i.pointer.secondary_pressed())) {
            let through = slot(ctx).with("through");
            ctx.data_mut(|d| d.insert_temp(through, p));
        }
    }
    if sh.close {
        close(ctx);
        if sh.st.refocus && !outside {
            ctx.memory_mut(|m| m.request_focus(owner));
        }
        ctx.request_repaint();
        return false;
    }
    sh.st.drawn = ctx.cumulative_pass_nr();
    store(ctx, sh.st);
    true
}

impl State {
    /// The menus on screen: all of them, or on a phone the last.
    fn shown(&self) -> impl Iterator<Item = &Level> {
        self.levels.iter().skip(if touch() { self.levels.len() - 1 } else { 0 })
    }
}

// ---------------------------------------------------------------- drawing

struct Shared {
    ctx: Context,
    st: State,
    /// The level the keys go to.
    active: usize,
    key: Option<Key>,
    close: bool,
    now: f64,
}

impl Shared {
    fn is_open(&self, depth: usize, key: Id) -> bool {
        self.st.levels.get(depth).is_some_and(|l| l.key == key)
    }

    fn open(&mut self, depth: usize, key: Id, title: &str, anchor: Rect, cursor: Option<usize>) {
        self.st.levels.truncate(depth);
        self.st.levels.push(Level::new(key, title, anchor, cursor, self.now));
        // Drawn from the next pass on, this one unseen.
        self.ctx.request_discard("submenu opened");
        self.ctx.request_repaint();
    }
}

/// The layer of the menu `key`. On a phone, which shows one at a time, they
/// share it: egui would put a parent that comes back under the sheet, which
/// stayed on screen, and it would ignore every tap.
fn layer_of(ctx: &Context, serial: u64, key: Id) -> Id {
    let id = slot(ctx).with(serial);
    if touch() { id } else { id.with(key) }
}

/// Draw one menu, and through `add` the submenus open from it.
fn level(sh: &mut Shared, depth: usize, add: impl FnOnce(&mut Menu)) {
    // On a phone a submenu takes its parent's place: only find the way to it.
    if touch() && depth + 1 < sh.st.levels.len() {
        add(&mut Menu { ui: None, sh, depth, index: 0, want: 0.0, hot: false });
        return;
    }
    let ctx = sh.ctx.clone();
    let screen = safe_area(&ctx).shrink(EDGE_GAP);
    let parent = depth.checked_sub(1).map(|d| (sh.st.levels[d].rect, sh.st.levels[d].left));
    let at = sh.st.at;
    let l = &mut sh.st.levels[depth];
    let width = if touch() { TOUCH_W } else { l.want.x.clamp(MIN_W, MAX_W) }.min(screen.width());
    // Not known in the first pass (which is thrown away).
    let height = if l.want.y > 0.0 { l.want.y.min(screen.height()) } else { screen.height() };
    let (pos, left) = match parent {
        Some((p, l_left)) if !touch() => beside(p, l_left, l.anchor.top() - PAD, vec2(width, height), screen),
        Some((p, _)) => (within(p.min, vec2(width, height), screen), false),
        None => (at_pointer(at, vec2(width, height), screen), false),
    };
    l.left = left;
    l.rect = Rect::from_min_size(pos, vec2(width, height));
    let panel = l.rect;

    // The mouse takes the lit row over from the keys when it moves.
    let moved = ctx.input(|i| i.pointer.delta() != egui::Vec2::ZERO && i.pointer.hover_pos().is_some_and(|p| panel.contains(p)));
    if moved {
        l.cursor = None;
    }
    if depth == sh.active && l.count > 0 {
        let n = l.count;
        match sh.key {
            Some(Key::ArrowDown) => l.cursor = Some(l.cursor.map_or(0, |c| (c + 1) % n)),
            Some(Key::ArrowUp) => l.cursor = Some(l.cursor.map_or(n - 1, |c| (c + n - 1) % n)),
            _ => {}
        }
    }

    let (key, id) = (l.key, layer_of(&ctx, sh.st.serial, l.key));
    let title = l.title.clone();
    let area = Area::new(id).order(Order::Foreground).fixed_pos(pos).constrain(false).fade_in(false);
    let out = area.show(&ctx, |ui| {
        ui.allocate_rect(panel, Sense::hover());
        let mut cv = Canvas::new(ui);
        paint_menu_panel(&mut cv, panel);
        cv.paint(ui.painter());
        let inner = panel.shrink(PAD);
        let mut child = ui.new_child(egui::UiBuilder::new().id_salt(key).max_rect(inner).layout(egui::Layout::top_down(Align::Min)));
        child.set_clip_rect(inner);
        child.visuals_mut().panel_fill = g(10);
        scroll_area_sized(&mut child, "menu", |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let mut m = Menu { ui: Some(ui), sh, depth, index: 0, want: 0.0, hot: false };
            if depth > 0 && touch() {
                m.back_row(&title);
            }
            // (Back may just have closed it.)
            if m.sh.st.levels.len() > depth {
                add(&mut m);
            }
            (m.index, m.want, m.hot)
        })
    });
    ctx.move_to_top(out.response.layer_id);
    let ((count, want_w, hot), content_h) = out.inner;
    // Submenus go above it.
    for l in &sh.st.levels[(depth + 1).min(sh.st.levels.len())..] {
        ctx.move_to_top(egui::LayerId::new(Order::Foreground, layer_of(&ctx, sh.st.serial, l.key)));
    }
    if let Some(l) = sh.st.levels.get_mut(depth) {
        l.count = count;
        if !hot {
            l.pending = None;
        }
        let want = vec2(want_w + 2.0 * PAD, content_h + 2.0 * PAD).ceil();
        if want != l.want {
            l.want = want;
            ctx.request_discard("menu sized to its content");
            ctx.request_repaint();
        }
    }
}

/// What a menu holds. Methods return true when the thing was used.
pub struct Menu<'a> {
    /// None while only looking for the submenu that's on screen.
    ui: Option<&'a mut Ui>,
    sh: &'a mut Shared,
    depth: usize,
    /// Rows that can be chosen so far, and the widest thing.
    index: usize,
    want: f32,
    /// The mouse is on one of the rows.
    hot: bool,
}

impl Menu<'_> {
    pub fn ctx(&self) -> Context {
        self.sh.ctx.clone()
    }

    /// Something to do. Closes the menu.
    pub fn item<'i>(&mut self, item: impl Into<Item<'i>>) -> bool {
        let used = self.row(&item.into(), Kind::Item).0;
        self.sh.close |= used;
        used
    }

    /// A tick box. The menu stays open.
    pub fn check(&mut self, text: &str, on: &mut bool) -> bool {
        self.check_item(text, on)
    }

    /// `check`, with a colour or greyed out.
    pub fn check_item<'i>(&mut self, item: impl Into<Item<'i>>, on: &mut bool) -> bool {
        let used = self.row(&item.into(), Kind::Check(*on)).0;
        *on ^= used;
        used
    }

    /// A menu in the menu.
    pub fn submenu<'i>(&mut self, item: impl Into<Item<'i>>, add: impl FnOnce(&mut Menu)) {
        let item = item.into();
        let key = self.sh.st.levels[self.depth].key.with(item.text);
        if self.ui.is_some() {
            let (used, rect) = self.row(&item, Kind::Sub(key));
            if used && !self.sh.is_open(self.depth + 1, key) {
                // Opened with the keys: light its first row.
                let by_key = matches!(self.sh.key, Some(Key::Enter | Key::Space | Key::ArrowRight));
                self.sh.open(self.depth + 1, key, item.text, rect, by_key.then_some(0));
                return;
            }
            if let Some(l) = self.sh.st.levels.get_mut(self.depth + 1).filter(|l| l.key == key) {
                l.anchor = rect;
            }
        }
        if item.enabled && self.sh.is_open(self.depth + 1, key) {
            level(self.sh, self.depth + 1, add);
        }
    }

    pub fn separator(&mut self) {
        let Some(ui) = self.ui.as_deref_mut() else { return };
        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 9.0), Sense::hover());
        let mut cv = Canvas::new(ui);
        let one = cv.one;
        cv.hline(r.left() + 2.0, r.right() - 2.0, r.top() + 4.0, OUTLINE);
        cv.hline(r.left() + 2.0, r.right() - 2.0, r.top() + 4.0 + one, g(40));
        cv.paint(ui.painter());
    }

    /// A line or two of text.
    pub fn note(&mut self, text: &str, color: Color32) {
        self.custom(0.0, |ui| {
            ui.add(egui::Label::new(RichText::new(text).color(color)).wrap());
        });
    }

    /// Any controls, in at least `width` points if there's room. Using them
    /// leaves the menu open; call `close` to close it.
    pub fn custom<R>(&mut self, width: f32, add: impl FnOnce(&mut Ui) -> R) -> Option<R> {
        let ui = self.ui.as_deref_mut()?;
        self.want = self.want.max(width + 16.0);
        let margin = egui::Margin::symmetric(8, if touch() { 6 } else { 4 });
        let out = egui::Frame::NONE.inner_margin(margin).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
            add(ui)
        });
        Some(out.inner)
    }

    /// What a submenu for something risky holds: the question, what to know
    /// about it, maybe a choice (`extra`), and the button. True when it was
    /// pressed; ask with a `modal::Question` before doing anything.
    pub fn ask(&mut self, question: &str, detail: &str, button: &str, color: Option<Color32>, extra: impl FnOnce(&mut Ui)) -> bool {
        let used = self.custom(190.0, |ui| {
            ui.add(egui::Label::new(RichText::new(question).color(TEXT)).wrap());
            if !detail.is_empty() {
                ui.add(egui::Label::new(RichText::new(detail).color(MUTED)).wrap());
            }
            extra(ui);
            let w = ui.available_width();
            crate::wide_button(ui, button, w, color).clicked()
        });
        // On a phone it comes up where the finger just was.
        let used = used == Some(true) && (!touch() || self.age() > 0.4);
        self.sh.close |= used;
        used
    }

    pub fn close(&mut self) {
        self.sh.close = true;
    }

    /// Seconds since this menu (or submenu) opened: a second tap where the
    /// first opened a question isn't an answer to it.
    pub fn age(&self) -> f64 {
        self.sh.now - self.sh.st.levels[self.depth].opened
    }

    fn back_row(&mut self, title: &str) {
        if self.row(&Item::new(title), Kind::Back).0 {
            self.sh.st.levels.truncate(self.depth);
            self.sh.ctx.request_discard("submenu closed");
            self.sh.ctx.request_repaint();
        }
        self.separator();
    }

    /// Returns whether it was chosen, and where it is.
    fn row(&mut self, item: &Item, kind: Kind) -> (bool, Rect) {
        let Some(ui) = self.ui.as_deref_mut() else { return (false, Rect::NOTHING) };
        // Back may have closed this menu a moment ago.
        let Some(l) = self.sh.st.levels.get(self.depth) else { return (false, Rect::NOTHING) };
        let tw = layout(ui, item.text, BODY, TEXT).size().x;
        self.want = self.want.max(LEFT + tw + RIGHT);
        let h = if touch() { TOUCH_H - 2.0 } else { ROW };
        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::hover());
        // No keyboard focus of its own: the arrows move the lit row instead.
        let sense = if item.enabled { Sense::CLICK } else { Sense::hover() };
        let id = l.key.with(("row", item.text, kind.name()));
        let resp = ui.interact(r, id, sense);

        let opens = match kind {
            Kind::Sub(key) => Some(key),
            _ => None,
        };
        let open = opens.is_some_and(|k| self.sh.is_open(self.depth + 1, k));
        let mut used = resp.clicked();
        let mut lit = open;
        if item.enabled {
            let i = self.index;
            self.index += 1;
            let l = &mut self.sh.st.levels[self.depth];
            if resp.hovered() && ui.input(|i| i.pointer.delta() != egui::Vec2::ZERO) {
                l.cursor = Some(i);
            }
            let cursor = l.cursor == Some(i);
            lit |= if touch() { resp.is_pointer_button_down_on() } else { cursor };
            if cursor && self.depth == self.sh.active {
                match self.sh.key {
                    Some(Key::Enter | Key::Space) => used = true,
                    Some(Key::ArrowRight) if opens.is_some() => used = true,
                    Some(Key::ArrowDown | Key::ArrowUp) => ui.scroll_to_rect(r, None),
                    _ => {}
                }
            }
            if resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
        }
        if resp.hovered() && !touch() {
            self.hot = true;
            used |= self.rest(id, opens.filter(|_| item.enabled));
        }

        let ui = self.ui.as_deref_mut().expect("drawing");
        let (what, value) = match kind {
            Kind::Item => ("menuitem", if item.current { "current" } else { "" }),
            Kind::Check(on) => ("menucheck", if on { "checked" } else { "unchecked" }),
            Kind::Sub(_) => ("submenu", if open { "open" } else if item.current { "current" } else { "" }),
            Kind::Back => ("menuback", ""),
        };
        ui.add_enabled_ui(item.enabled, |ui| auto::record(ui, what, item.text, value, r));
        if !ui.is_rect_visible(r) {
            return (used, r);
        }
        let mut cv = Canvas::new(ui);
        if lit {
            paint_lit_row(&mut cv, r);
        }
        let color = match item.color {
            _ if !item.enabled => g(95),
            Some(c) => c,
            None if lit || matches!(kind, Kind::Back) => TEXT,
            None => g(195),
        };
        let mark = pos2(r.left() + 9.0, r.center().y.round());
        match kind {
            Kind::Check(on) => {
                let b = Rect::from_center_size(mark, vec2(12.0, 12.0));
                cv.fill(b, g(6));
                cv.border(b, g(48), 1.0);
                cv.border(b, OUTLINE, 0.0);
                if on {
                    cv.fill(b.shrink(3.0), white(170));
                }
            }
            Kind::Back => arrow(&mut cv, mark, -1.0, color),
            _ if item.current => {
                let b = Rect::from_center_size(mark, vec2(4.0, 4.0));
                cv.fill(b.expand(cv.one), OUTLINE);
                cv.fill(b, white(170));
            }
            _ => {}
        }
        if opens.is_some() {
            arrow(&mut cv, pos2(r.right() - 9.0, r.center().y.round()), 1.0, color);
        }
        let shown = crate::elide(ui, item.text, BODY, r.width() - LEFT - if opens.is_some() { RIGHT } else { 4.0 });
        shadow_text(&mut cv, ui, pos2(r.left() + LEFT, text_top(r.top(), r.bottom(), BODY)), &shown, BODY, color);
        cv.paint(ui.painter());
        (used, r)
    }

    /// The mouse is on row `id`: after a moment, open its submenu (true), or
    /// close another row's. Not while it's on its way into the open one.
    fn rest(&mut self, id: Id, opens: Option<Id>) -> bool {
        let (vel, moved, pos) = self.sh.ctx.input(|i| (i.pointer.velocity(), i.pointer.delta() != egui::Vec2::ZERO, i.pointer.hover_pos()));
        let child = self.sh.st.levels.get(self.depth + 1).map(|c| (c.key, c.rect));
        let now = self.sh.now;
        let l = &mut self.sh.st.levels[self.depth];
        if child.map(|c| c.0) == opens {
            l.pending = None;
            return false;
        }
        let since = match l.pending {
            Some((row, since)) if row == id => since,
            // Only a moving mouse starts it: the keys may have opened a
            // submenu while the mouse lies on another row.
            _ if moved => {
                l.pending = Some((id, now));
                now
            }
            _ => {
                return false;
            }
        };
        if let (Some((_, rect)), Some(p)) = (child, pos) {
            if heading_for(p, vel, rect) {
                l.pending = Some((id, now));
                self.sh.ctx.request_repaint_after_secs(0.05);
                return false;
            }
        }
        let wait = if child.is_some() { SWITCH_AFTER } else { OPEN_AFTER } - (now - since);
        if wait > 0.0 {
            self.sh.ctx.request_repaint_after_secs(wait as f32 + 0.005);
            return false;
        }
        l.pending = None;
        if opens.is_none() {
            self.sh.st.levels.truncate(self.depth + 1);
            self.sh.ctx.request_repaint();
        }
        opens.is_some()
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Item,
    Check(bool),
    Sub(Id),
    Back,
}

impl Kind {
    fn name(&self) -> &'static str {
        match self {
            Kind::Item => "item",
            Kind::Check(_) => "check",
            Kind::Sub(_) => "sub",
            Kind::Back => "back",
        }
    }
}

fn arrow(cv: &mut Canvas, c: Pos2, dir: f32, color: Color32) {
    let tri = |c: Pos2| vec![c + vec2(-2.0 * dir, -4.0), c + vec2(2.0 * dir, 0.0), c + vec2(-2.0 * dir, 4.0)];
    cv.add(Shape::convex_polygon(tri(c + vec2(1.0, 1.0)), black(255), Stroke::NONE));
    cv.add(Shape::convex_polygon(tri(c), color, Stroke::NONE));
}

// ---------------------------------------------------------------- placing

/// Moved as little as needed to be inside `screen`.
fn within(p: Pos2, size: egui::Vec2, screen: Rect) -> Pos2 {
    let fit = |v: f32, size: f32, lo: f32, hi: f32| v.min(hi - size).max(lo).round();
    pos2(fit(p.x, size.x, screen.left(), screen.right()), fit(p.y, size.y, screen.top(), screen.bottom()))
}

/// Below and right of the pointer; left of it if there's no room.
fn at_pointer(p: Pos2, size: egui::Vec2, screen: Rect) -> Pos2 {
    let x = if p.x + size.x > screen.right() { p.x - size.x } else { p.x };
    within(pos2(x, p.y), size, screen)
}

/// Beside its parent, on the side the menus are already going if there's
/// room. Returns whether that's the left.
fn beside(parent: Rect, parent_left: bool, top: f32, size: egui::Vec2, screen: Rect) -> (Pos2, bool) {
    let (l, r) = (parent.left() - size.x + 2.0, parent.right() - 2.0);
    let (fits_l, fits_r) = (l >= screen.left(), r + size.x <= screen.right());
    let left = match (fits_l, fits_r) {
        (true, true) => parent_left,
        (false, false) => parent.left() - screen.left() > screen.right() - parent.right(),
        (l, _) => l,
    };
    (within(pos2(if left { l } else { r }, top), size, screen), left)
}

/// Whether a mouse at `p` moving at `v` will reach the near edge of `target`:
/// it's cutting the corner to a submenu, across other rows.
fn heading_for(p: Pos2, v: egui::Vec2, target: Rect) -> bool {
    let edge = if target.center().x > p.x { target.left() } else { target.right() };
    let dx = edge - p.x;
    if v.length() < 40.0 || dx * v.x <= 0.0 {
        return false;
    }
    let y = p.y + v.y * dx / v.x;
    (target.top() - 12.0..=target.bottom() + 12.0).contains(&y)
}

/// A labelled text box in a menu, e.g. for a name. True when it was changed.
pub fn text_box(m: &mut Menu, label: &str, text: &mut String, hint: &str) -> bool {
    m.custom(150.0, |ui| {
        crate::setting_label(ui, label);
        let w = ui.available_width() - 14.0;
        let edit = crate::text_field(ui, text, hint, w);
        // It can't have a menu of its own in here, and a phone has no Ctrl+V.
        if touch() && crate::wide_button(ui, "Paste", w + 14.0, None).clicked() {
            crate::edit::paste(ui.ctx(), edit.id);
        }
        edit.changed()
    })
    .unwrap_or(false)
}

/// Muted text for `Menu::note`.
pub const NOTE: Color32 = MUTED;

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, PointerButton, RawInput};

    const SCREEN: Rect = Rect { min: pos2(0.0, 0.0), max: pos2(580.0, 500.0) };

    /// A window with one row that has a menu, driven by made-up input.
    struct Window {
        ctx: Context,
        time: f64,
        done: Vec<&'static str>,
        tick: bool,
        name: String,
        rows: usize,
        row_clicked: usize,
    }

    impl Window {
        fn new() -> Self {
            let ctx = Context::default();
            crate::apply(&ctx);
            ctx.options_mut(|o| o.input_options.max_click_duration = 0.5);
            let mut w = Self { ctx, time: 0.0, done: vec![], tick: false, name: "Office".into(), rows: 3, row_clicked: 0 };
            w.frame(vec![]);
            w.frame(vec![]);
            w
        }

        fn frame(&mut self, events: Vec<Event>) {
            self.time += 1.0 / 60.0;
            let raw = RawInput { screen_rect: Some(SCREEN), time: Some(self.time), events, focused: true, ..Default::default() };
            let (done, tick, name, rows, clicks) = (&mut self.done, &mut self.tick, &mut self.name, self.rows, &mut self.row_clicked);
            let mut out = self.ctx.clone().run_ui(raw, |ui| {
                let r = ui.interact(Rect::from_min_size(pos2(20.0, 20.0), vec2(500.0, 30.0)), Id::unique("a row"), Sense::click());
                *clicks += r.clicked() as usize;
                context(&r, |m| {
                    if m.item("First") {
                        done.push("first");
                    }
                    m.submenu("More", |m| {
                        if m.item("Inner") {
                            done.push("inner");
                        }
                        m.submenu("Deeper", |m| {
                            if m.item("Deepest") {
                                done.push("deepest");
                            }
                        });
                    });
                    m.check("Tick", tick);
                    m.item(Item::new("Greyed").enabled(false));
                    text_box(m, "Name", name, "");
                    for _ in 3..rows {
                        m.separator();
                    }
                    if m.item("Last") {
                        done.push("last");
                    }
                });
            });
            out.textures_delta.clear();
        }

        fn wait(&mut self, secs: f64) {
            for _ in 0..(secs * 60.0) as usize {
                self.frame(vec![]);
            }
        }

        fn to(&mut self, p: Pos2) {
            self.frame(vec![Event::PointerMoved(p)]);
        }

        fn click(&mut self, p: Pos2, button: PointerButton) {
            let ev = |pressed| Event::PointerButton { pos: p, button, pressed, modifiers: Modifiers::NONE };
            self.to(p);
            self.frame(vec![ev(true)]);
            self.frame(vec![ev(false)]);
            self.wait(0.05);
        }

        fn key(&mut self, key: Key) {
            let ev = |pressed| Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: Modifiers::NONE };
            self.frame(vec![ev(true)]);
            self.frame(vec![ev(false)]);
        }

        fn levels(&self) -> Vec<Rect> {
            load(&self.ctx).map(|s| s.levels.iter().map(|l| l.rect).collect()).unwrap_or_default()
        }

        /// The middle of the `n`th row of menu `depth`.
        fn row(&self, depth: usize, n: usize) -> Pos2 {
            let r = self.levels()[depth];
            pos2(r.center().x, r.top() + PAD + ROW * (n as f32 + 0.5))
        }

        fn open(&mut self) {
            self.click(pos2(60.0, 35.0), PointerButton::Secondary);
            assert_eq!(self.levels().len(), 1);
        }
    }

    #[test]
    fn right_click_opens_and_an_item_closes() {
        let mut w = Window::new();
        w.open();
        let r = w.levels()[0];
        assert!(SCREEN.contains_rect(r) && r.height() < 300.0, "{r:?}");
        w.click(w.row(0, 0), PointerButton::Primary);
        assert_eq!(w.done, ["first"]);
        assert!(w.levels().is_empty());
        assert_eq!(w.row_clicked, 0);
    }

    #[test]
    fn submenus_nest_by_hover_and_click() {
        let mut w = Window::new();
        w.open();
        w.to(w.row(0, 1));
        w.wait(1.5);
        assert_eq!(w.levels().len(), 2);
        w.click(w.row(1, 1), PointerButton::Primary);
        assert_eq!(w.levels().len(), 3);
        assert!(w.levels().iter().all(|r| SCREEN.contains_rect(*r)));
        w.click(w.row(2, 0), PointerButton::Primary);
        assert_eq!(w.done, ["deepest"]);
        assert!(w.levels().is_empty());
    }

    #[test]
    fn resting_on_another_row_closes_the_submenu() {
        let mut w = Window::new();
        w.open();
        w.to(w.row(0, 1));
        w.wait(1.5);
        w.to(w.row(0, 0));
        w.wait(0.1);
        assert_eq!(w.levels().len(), 2, "too soon");
        w.wait(0.5);
        assert_eq!(w.levels().len(), 1);
    }

    #[test]
    fn cutting_the_corner_keeps_the_submenu() {
        let mut w = Window::new();
        w.open();
        let from = w.row(0, 1);
        w.to(from);
        w.wait(1.5);
        // Down and across to the submenu's second row, over "Tick", slowly.
        let to = w.row(1, 1);
        for i in 1..=36 {
            w.to(from + (to - from) * (i as f32 / 36.0));
        }
        assert!(w.levels().len() >= 2);
    }

    #[test]
    fn ticks_and_greyed_rows_leave_it_open() {
        let mut w = Window::new();
        w.open();
        w.click(w.row(0, 2), PointerButton::Primary);
        assert!(w.tick);
        w.click(w.row(0, 3), PointerButton::Primary);
        assert_eq!(w.levels().len(), 1);
    }

    #[test]
    fn a_click_outside_only_closes_it() {
        let mut w = Window::new();
        w.open();
        w.click(pos2(500.0, 35.0), PointerButton::Primary);
        assert!(w.levels().is_empty());
        assert_eq!(w.row_clicked, 0, "the row behind was clicked");
        w.click(pos2(500.0, 35.0), PointerButton::Primary);
        assert_eq!(w.row_clicked, 1);
    }

    #[test]
    fn a_right_click_outside_moves_it() {
        let mut w = Window::new();
        w.open();
        w.click(pos2(400.0, 35.0), PointerButton::Secondary);
        assert_eq!(w.levels().len(), 1);
        assert!(w.levels()[0].left() > 200.0);
    }

    #[test]
    fn keys() {
        let mut w = Window::new();
        w.open();
        w.key(Key::ArrowDown);
        w.key(Key::ArrowDown);
        w.key(Key::ArrowRight);
        w.wait(0.05);
        assert_eq!(w.levels().len(), 2);
        w.key(Key::ArrowLeft);
        assert_eq!(w.levels().len(), 1);
        w.key(Key::ArrowRight);
        w.wait(0.05);
        w.key(Key::Enter);
        assert_eq!(w.done, ["inner"]);
        w.open();
        w.key(Key::Escape);
        w.wait(0.05);
        assert!(w.levels().is_empty());
    }

    #[test]
    fn a_text_box_works_and_keeps_its_keys() {
        let mut w = Window::new();
        w.open();
        let r = w.levels()[0];
        // Below the label, right of the middle: the end of the text.
        w.click(pos2(r.right() - 20.0, r.top() + PAD + ROW * 4.0 + 40.0), PointerButton::Primary);
        w.frame(vec![Event::Text(" laptop".into())]);
        w.key(Key::ArrowDown);
        w.wait(0.05);
        assert_eq!(w.name, "Office laptop");
        assert_eq!(w.levels().len(), 1);
        assert!(w.done.is_empty());
    }

    #[test]
    fn a_finger_scrolls_a_tall_menu() {
        let mut w = Window::new();
        w.rows = 80;
        w.open();
        w.wait(0.1);
        let r = w.levels()[0];
        let x = r.center().x;
        let touch = |phase, y: f32| Event::Touch { device_id: egui::TouchDeviceId(1), id: egui::TouchId(1), phase, pos: pos2(x, y), force: None };
        let press = |pressed, y: f32| Event::PointerButton { pos: pos2(x, y), button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
        // (The first touch ever is what tells it there's a touch screen.)
        for from in [r.top() + PAD + 1.5, r.top() + PAD + ROW * 0.5, r.top() + 300.0, r.top() + 400.0, r.top() + 400.0] {
            let mut y = from;
            w.frame(vec![touch(egui::TouchPhase::Start, y), Event::PointerMoved(pos2(x, y)), press(true, y)]);
            for _ in 0..20 {
                y -= 18.0;
                w.frame(vec![touch(egui::TouchPhase::Move, y), Event::PointerMoved(pos2(x, y))]);
            }
            w.frame(vec![touch(egui::TouchPhase::End, y), press(false, y), Event::PointerGone]);
            w.wait(1.5);
        }
        assert!(w.done.is_empty() && w.levels().len() == 1, "{:?}", w.done);
        w.click(pos2(x, r.bottom() - PAD - ROW / 2.0), PointerButton::Primary);
        assert_eq!(w.done, ["last"]);
    }

    #[test]
    fn a_tall_menu_fits_and_scrolls() {
        let mut w = Window::new();
        w.rows = 90;
        w.open();
        let r = w.levels()[0];
        assert!(SCREEN.contains_rect(r) && r.height() > 480.0, "{r:?}");
        // Up from nothing goes to the last row, and scrolls to it.
        w.key(Key::ArrowUp);
        w.wait(0.5);
        w.click(pos2(r.left() + 40.0, r.bottom() - PAD - ROW / 2.0), PointerButton::Primary);
        assert_eq!(w.done, ["last"]);
    }

    #[test]
    fn a_held_finger_opens_it() {
        let mut w = Window::new();
        let p = pos2(60.0, 35.0);
        let touch = |phase| Event::Touch { device_id: egui::TouchDeviceId(0), id: egui::TouchId(1), phase, pos: p, force: None };
        let button = |pressed| Event::PointerButton { pos: p, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
        w.frame(vec![touch(egui::TouchPhase::Start), Event::PointerMoved(p), button(true)]);
        w.wait(0.3);
        assert!(w.levels().is_empty(), "too soon");
        w.wait(0.4);
        assert_eq!(w.levels().len(), 1);
        w.frame(vec![touch(egui::TouchPhase::End), button(false), Event::PointerGone]);
        w.wait(0.1);
        assert_eq!(w.levels().len(), 1, "letting go closed it");
        assert_eq!(w.row_clicked, 0, "holding also clicked");
    }

    #[test]
    fn placed_where_there_is_room() {
        let size = vec2(170.0, 200.0);
        assert_eq!(at_pointer(pos2(100.0, 100.0), size, SCREEN), pos2(100.0, 100.0));
        assert_eq!(at_pointer(pos2(500.0, 400.0), size, SCREEN), pos2(330.0, 300.0));
        let parent = Rect::from_min_size(pos2(330.0, 100.0), size);
        let (p, left) = beside(parent, false, 120.0, size, SCREEN);
        assert!(left && p.x == 162.0);
        // And carries on that way.
        assert!(beside(Rect::from_min_size(p, size), true, 120.0, vec2(150.0, 90.0), SCREEN).1);
    }

    #[test]
    fn heading_for_a_submenu() {
        let sub = Rect::from_min_size(pos2(200.0, 100.0), vec2(150.0, 200.0));
        let p = pos2(100.0, 110.0);
        assert!(heading_for(p, vec2(300.0, 200.0), sub));
        assert!(!heading_for(p, vec2(0.0, 300.0), sub), "straight down");
        assert!(!heading_for(p, vec2(-300.0, 0.0), sub), "away");
        assert!(!heading_for(p, vec2(5.0, 0.0), sub), "as good as still");
    }
}
