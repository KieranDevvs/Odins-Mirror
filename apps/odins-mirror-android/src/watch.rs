//! The screen that shows a computer and controls it: the picture is a
//! trackpad (see `touch`), under a floating button that opens the menu. Keys
//! are on a panel that stays, to use along with the picture.

use std::sync::{Arc, Mutex};

use egui::{pos2, vec2, Color32, Event, Key, Pos2, Rect, RichText, Sense, Ui, UiBuilder, Vec2};
use om_input::keymap::char_to_hid;
use om_input::shortcuts as keys;
use om_proto::{HidKey, InputEvent, PhoneButton};
use om_remote::fleet::Ask;
use om_ui::computer::{power_and_displays, About, Picked};
use om_ui::icon::{self, icon_button, Icon};
use om_ui::menu::{self, Item};
use om_ui::modal::Question;
use om_ui::{self as t, pill, BACK, BAD, GOOD, MUTED, WARN};

use crate::clip::{self, Sending};
use crate::model::Model;
use crate::picture::Screen;
use crate::touch::{Act, Fingers};
use crate::typing::{self, Typing};
use crate::ui::System;
use crate::viewer::{Phase, Viewer};

const MAX_ZOOM: f32 = 8.0;
/// Finger travel that scrolls as far as one notch of a wheel, in points.
const NOTCH: f32 = 45.0;
/// The floating button's width, and the gap between things, in points.
const BUTTON: f32 = 54.0;
const GAP: f32 = 6.0;
/// Around the text box, and its "clear" cross.
const SLIM: f32 = 3.0;
const CLEAR: f32 = 16.0;
/// The most the text box takes: about a minute's typing.
const LONGEST: usize = 20_000;
/// After moving the pointer, how long its place on the host may still lag.
const SETTLE: f64 = 0.7;

/// Buttons for keys, on two pages.
const KEYS: &[(&str, u16)] = &[
    ("Esc", keys::HID_ESCAPE),
    ("Tab", keys::HID_TAB),
    ("Ctrl", keys::HID_LCTRL),
    ("Alt", keys::HID_LALT),
    ("Shift", keys::HID_LSHIFT),
    ("Win", keys::HID_LGUI),
    ("Left", 0x50),
    ("Right", 0x4F),
    ("Up", 0x52),
    ("Down", 0x51),
    ("Del", 0x4C),
    ("Enter", 0x28),
];
const MORE_KEYS: &[(&str, u16)] = &[
    ("Home", 0x4A),
    ("End", 0x4D),
    ("Pg Up", 0x4B),
    ("Pg Dn", 0x4E),
    ("Ins", 0x49),
    ("Prt Sc", 0x46),
    ("F1", 0x3A),
    ("F2", 0x3B),
    ("F3", 0x3C),
    ("F4", 0x3D),
    ("F5", 0x3E),
    ("F6", 0x3F),
    ("F7", 0x40),
    ("F8", 0x41),
    ("F9", 0x42),
    ("F10", 0x43),
    ("F11", 0x44),
    ("F12", 0x45),
];
/// All there is a use for on a phone.
const PHONE_KEYS: &[(&str, u16)] = &[
    ("Esc", keys::HID_ESCAPE),
    ("Tab", keys::HID_TAB),
    ("Ctrl", keys::HID_LCTRL),
    ("Shift", keys::HID_LSHIFT),
    ("Left", 0x50),
    ("Right", 0x4F),
    ("Up", 0x52),
    ("Down", 0x51),
    ("Del", 0x4C),
    ("Enter", 0x28),
    ("Line start", 0x4A),
    ("Line end", 0x4D),
];
const PHONE_BUTTONS: &[(&str, PhoneButton)] =
    &[("Back", PhoneButton::Back), ("Home", PhoneButton::Home), ("Recent apps", PhoneButton::Recents), ("Notifications", PhoneButton::Notifications)];

fn is_modifier(k: u16) -> bool {
    (keys::HID_LCTRL..=keys::HID_RGUI).contains(&k)
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    None,
    Keys,
    More,
}

/// The box to write or paste in, sent as a whole.
#[derive(Default)]
struct TextBox {
    open: bool,
    text: String,
    /// On its way to the computer.
    sending: Option<Typing>,
    /// From the clipboard, for the next frame.
    pasted: Arc<Mutex<Option<String>>>,
    note: &'static str,
    height: f32,
    focused: bool,
}

pub struct Watch {
    /// Something else is over it, and has the touches.
    pub covered: bool,
    /// Whether it could only be watched, last time we looked.
    view_only: bool,
    viewer: Viewer,
    screen: Screen,
    fingers: Fingers,
    /// 1 = the whole picture fits.
    zoom: f32,
    /// The point of the picture (0..1) in the middle of the screen.
    centre: Vec2,
    /// Where we have the pointer (0..1), and when we last moved it.
    at: Vec2,
    moved: f64,
    /// Ctrl, Alt… held down until the next key.
    held: Vec<u16>,
    /// Height of the panel of keys.
    panel_h: f32,
    /// Height of the cards about files.
    files_h: f32,
    /// Force programs to close (while the menu asking about it is open).
    force: bool,
    /// Move the mouse itself, whatever the pointer there is doing.
    game: bool,
    open_menu: bool,
    /// Waiting for Yes or No.
    asking: Option<(Question, Ask)>,
    /// The floating button: its middle in the room (0..1), and its picture.
    button: Vec2,
    icon: Option<egui::TextureId>,
    /// Where the floating button was last drawn.
    spot: Rect,
    /// Places touches don't reach the picture: the button, keys and menu.
    covers: Vec<Rect>,
    /// The picture's area when last drawn.
    area: Vec2,
    page: Page,
    /// The on-screen keyboard is wanted; whether it has come up yet.
    typing: bool,
    typing_seen: bool,
    text_box: TextBox,
    /// Space below the app without the keyboard, in points.
    below: f32,
    cursor: Option<(u64, egui::TextureHandle)>,
}

/// Where the picture goes in `area`: `size` is it at the current zoom. The
/// centre is pulled back so no edge comes away from the area's.
fn place(area: Rect, size: Vec2, centre: &mut Vec2) -> Rect {
    let mut min = area.min;
    for i in 0..2 {
        let (room, s, mid) = (area.size()[i], size[i].max(1.0), area.center()[i]);
        if s <= room {
            min[i] = mid - s / 2.0;
            centre[i] = 0.5;
        } else {
            min[i] = (mid - centre[i] * s).clamp(area.max[i] - s, area.min[i]);
            centre[i] = (mid - min[i]) / s;
        }
    }
    Rect::from_min_size(min, size)
}

/// Move the view just enough to keep the pointer away from the edges.
fn follow(area: Rect, size: Vec2, at: Vec2, centre: &mut Vec2) {
    for i in 0..2 {
        let s = size[i].max(1.0);
        let reach = area.size()[i] * 0.35 / s;
        centre[i] = centre[i].clamp(at[i] - reach, at[i] + reach);
    }
}

fn fit(room: Vec2, picture: Vec2) -> Vec2 {
    picture * (room.x / picture.x).min(room.y / picture.y).max(0.01)
}

/// Equal buttons, as many to a row as fit; which was pressed.
fn grid(ui: &mut Ui, buttons: &[(&str, bool, Option<Color32>)]) -> Option<usize> {
    const LEAST: f32 = 72.0;
    let gap = 4.0;
    let fits = (((ui.available_width() + gap) / (LEAST + gap)) as usize).max(1);
    // Even rows: 7 buttons where 6 fit go 4 and 3, not 6 and 1.
    let across = buttons.len().div_ceil(buttons.len().div_ceil(fits).max(1)).max(1);
    let w = (ui.available_width() - gap * (across - 1) as f32) / across as f32;
    let mut pressed = None;
    ui.spacing_mut().item_spacing = vec2(gap, gap);
    for (row, line) in buttons.chunks(across).enumerate() {
        ui.horizontal(|ui| {
            for (i, (text, on, color)) in line.iter().enumerate() {
                if t::touch_button(ui, text, w, *on, *color).clicked() {
                    pressed = Some(row * across + i);
                }
            }
        });
    }
    pressed
}

/// Keys that arrive as keys rather than text.
fn special(k: Key) -> Option<u16> {
    Some(match k {
        Key::Enter => 0x28,
        Key::Escape => keys::HID_ESCAPE,
        Key::Backspace => 0x2A,
        Key::Tab => keys::HID_TAB,
        Key::Insert => 0x49,
        Key::Home => 0x4A,
        Key::PageUp => 0x4B,
        Key::Delete => 0x4C,
        Key::End => 0x4D,
        Key::PageDown => 0x4E,
        Key::ArrowRight => 0x4F,
        Key::ArrowLeft => 0x50,
        Key::ArrowDown => 0x51,
        Key::ArrowUp => 0x52,
        Key::F1 => 0x3A,
        Key::F2 => 0x3B,
        Key::F3 => 0x3C,
        Key::F4 => 0x3D,
        Key::F5 => 0x3E,
        Key::F6 => 0x3F,
        Key::F7 => 0x40,
        Key::F8 => 0x41,
        Key::F9 => 0x42,
        Key::F10 => 0x43,
        Key::F11 => 0x44,
        Key::F12 => 0x45,
        _ => return None,
    })
}

impl Watch {
    /// Its fingerprint, once known, and whether it's a phone.
    pub fn what(&self) -> (Option<String>, bool) {
        let s = self.viewer.state();
        (s.fingerprint.clone(), s.phone)
    }

    /// Has it just begun or stopped letting us control it?
    pub fn control_changed(&mut self) -> bool {
        let now = self.viewer.state().view_only;
        std::mem::replace(&mut self.view_only, now) != now
    }

    pub fn new(viewer: Viewer, icon: Option<egui::TextureId>, button: Option<[f32; 2]>) -> Self {
        Self {
            covered: false,
            view_only: false,
            viewer,
            screen: Screen::default(),
            fingers: Fingers::default(),
            zoom: 1.0,
            centre: Vec2::splat(0.5),
            at: Vec2::splat(0.5),
            moved: -SETTLE,
            held: Vec::new(),
            panel_h: t::TOUCH_H * 3.0,
            files_h: 0.0,
            force: false,
            game: false,
            open_menu: false,
            asking: None,
            button: button.map_or(vec2(1.0, 0.75), |[x, y]| vec2(x, y)),
            icon,
            spot: Rect::NOTHING,
            covers: Vec::new(),
            area: Vec2::ZERO,
            page: Page::None,
            typing: false,
            typing_seen: false,
            text_box: TextBox::default(),
            below: 0.0,
            cursor: None,
        }
    }

    fn key(&self, k: u16, pressed: bool) {
        self.viewer.input(InputEvent::Key { key: HidKey(k), pressed });
    }

    /// Press and release `k`, then let go of held Ctrl, Alt…
    fn tap_key(&mut self, k: u16) {
        self.key(k, true);
        self.key(k, false);
        self.let_go();
    }

    fn let_go(&mut self) {
        for k in std::mem::take(&mut self.held).into_iter().rev() {
            self.key(k, false);
        }
    }

    /// A key button: Ctrl, Alt… stay down for the next key (or until pressed again).
    fn button_key(&mut self, k: u16) {
        if !is_modifier(k) {
            self.tap_key(k);
        } else if self.held.contains(&k) {
            self.held.retain(|h| *h != k);
            self.key(k, false);
        } else {
            self.held.push(k);
            self.key(k, true);
        }
    }

    fn type_text(&mut self, text: &str) {
        for c in text.chars().filter(|c| !c.is_control()) {
            match char_to_hid(c) {
                // Ctrl+C and the like need the key, not the letter.
                Some((k, _)) if !self.held.is_empty() => self.tap_key(k.0),
                _ => self.viewer.input(InputEvent::Text(c)),
            }
        }
    }

    fn shortcut(&mut self, letter: char) {
        if let Some((k, _)) = char_to_hid(letter) {
            self.key(keys::HID_LCTRL, true);
            self.tap_key(k.0);
            self.key(keys::HID_LCTRL, false);
        }
    }

    /// The phone's keyboard, on screen or plugged in.
    fn keyboard(&mut self, ui: &Ui) {
        let events: Vec<Event> = ui.input(|i| i.events.clone());
        for e in events {
            match e {
                Event::Text(s) => self.type_text(&s),
                Event::Ime(egui::ImeEvent::Commit(s)) => self.type_text(&s),
                Event::Copy => self.shortcut('c'),
                Event::Cut => self.shortcut('x'),
                Event::Paste(_) => self.shortcut('v'),
                Event::Key { key, pressed: true, modifiers: m, .. } => {
                    let with = [(m.ctrl, keys::HID_LCTRL), (m.alt, keys::HID_LALT), (m.shift, keys::HID_LSHIFT)];
                    let letter = key.name().chars().next().filter(|_| key.name().len() == 1 && (m.ctrl || m.alt));
                    let Some(k) = special(key).or_else(|| char_to_hid(letter?.to_ascii_lowercase()).map(|(k, _)| k.0)) else { continue };
                    let with: Vec<u16> = with.into_iter().filter(|(on, _)| *on).map(|(_, k)| k).collect();
                    with.iter().for_each(|m| self.key(*m, true));
                    self.tap_key(k);
                    with.iter().rev().for_each(|m| self.key(*m, false));
                }
                _ => {}
            }
        }
    }

    /// Draws everything; true when the user is done with it.
    pub fn show(&mut self, ui: &mut Ui, model: &Model, system: &System, insets: [f32; 4], back: bool) -> bool {
        let ctx = ui.ctx().clone();
        self.viewer.drawing();
        ctx.request_repaint_after(std::time::Duration::from_secs(1));
        self.viewer.apply();
        let phase = self.viewer.state().phase.clone();
        if phase == Phase::Away {
            // Back from the background: pick up where it was.
            self.restart(model);
        }

        // The keyboard covers the bottom of the screen; whether it's up shows
        // in how much is covered.
        let all = ui.max_rect();
        let covered = insets[3] > all.height() * 0.2;
        if !covered {
            self.below = insets[3];
        }
        if covered {
            self.typing_seen = true;
        } else if self.typing_seen {
            // It was put away with the phone's own button.
            (self.typing, self.typing_seen) = (false, false);
        }
        if back {
            if self.asking.take().is_some() || menu::back(&ctx) {
            } else if self.typing {
                self.typing = false;
            } else if self.text_box.open {
                self.text_box.open = false;
            } else if self.page != Page::None {
                self.close_keys();
            } else {
                // Leaving is in the menu: swiping by a screen's edge shouldn't.
                self.open_menu = true;
            }
        }

        let room = Rect::from_min_max(all.min + vec2(insets[0], insets[1]), all.max - vec2(insets[2], insets[3]));
        ui.painter().rect_filled(all, 0.0, Color32::BLACK);
        if let Phase::Connecting | Phase::Waiting(_) | Phase::Ended(_) = &phase {
            self.asking = None;
            return self.not_connected(ui, model, room, &phase);
        }

        // The text box takes its place from the picture and the button.
        let (whole, mut room) = (room, room);
        if self.text_box.open {
            room.max.y = (room.max.y - self.text_box.height).max(room.min.y);
        }
        self.picture(ui, room, all.height() - insets[1] - self.below);
        self.covers.clear();
        self.files(ui, room);
        let leave = self.menu(ui, model, room);
        let busy = menu::any_open(&ctx) || self.asking.is_some();
        if self.text_box.open {
            self.text_box(ui, system, whole, busy);
        } else if !busy {
            self.keyboard(ui);
        }
        // (A focused text box asks for the keyboard itself.)
        if self.typing && ctx.output(|o| o.ime.is_none()) {
            let r = Rect::from_min_size(room.left_bottom(), vec2(1.0, 1.0));
            let ime = egui::output::IMEOutput {
                purpose: egui::IMEPurpose::Terminal,
                rect: r,
                cursor_rect: r,
                should_interrupt_composition: false,
            };
            ctx.output_mut(|o| o.ime = Some(ime));
        }
        leave
    }

    /// Files copied there, to save here; and how sending some is going.
    fn files(&mut self, ui: &mut Ui, room: Rect) {
        let items = self.viewer.transfers.list();
        let said = match clip::sending() {
            Sending::Reading => Some(("Getting the files ready...".to_string(), MUTED)),
            Sending::Offered(n, _) => {
                let (what, them) = if n == 1 { ("1 file".into(), "it") } else { (format!("{n} files"), "them") };
                let to = self.viewer.title();
                let how = if self.viewer.state().phone { format!("Save {them} there in Odin's Mirror.") } else { format!("Paste {them} in a folder there, or save {them} in its Odin's Mirror.") };
                Some((format!("{what} offered to {to}. {how} Stay connected until that's done."), GOOD))
            }
            Sending::Failed(why, _) => Some((format!("Not sent: {why}"), BAD)),
            Sending::No | Sending::Choosing(_) => None,
        };
        if items.is_empty() && said.is_none() {
            self.files_h = 0.0;
            return;
        }
        if self.viewer.transfers.busy() || said.is_some() {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
        }
        let size = vec2((room.width() - 2.0 * GAP).min(420.0), self.files_h.min(room.height() - 2.0 * GAP));
        let panel = Rect::from_min_size(pos2(room.center().x - size.x / 2.0, room.max.y - GAP - size.y), size);
        self.covers.push(panel);
        ui.interact(panel, ui.scope_id().with("files"), Sense::click_and_drag());
        let used = ui.scope_builder(UiBuilder::new().max_rect(panel), |ui| {
            let scroll = egui::ScrollArea::vertical().id_salt("files").max_height(panel.height()).auto_shrink(false);
            let scrolled = scroll.show(ui, |ui| {
                if let Some((text, color)) = said {
                    t::card(ui, "Sending files", |ui| ui.add(egui::Label::new(RichText::new(text).color(color)).wrap()));
                }
                for i in &items {
                    t::card(ui, &format!("Files from {}", i.from), |ui| t::transfers::show(ui, &self.viewer.transfers, i));
                }
            });
            scrolled.content_size.y
        });
        if (used.inner - self.files_h).abs() > 0.5 {
            self.files_h = used.inner;
            ui.ctx().request_repaint();
        }
    }

    fn close_keys(&mut self) {
        self.page = Page::None;
        self.let_go();
    }

    /// The floating button, the keys, and the menu when it's open; true to leave.
    fn menu(&mut self, ui: &mut Ui, model: &Model, room: Rect) -> bool {
        let ctx = ui.ctx().clone();
        // Where its middle can be. It stays put as the room changes (when the
        // keyboard comes up), but always inside.
        let reach = room.shrink(BUTTON / 2.0 + 2.0);
        let mut at = reach.lerp_inside(self.button);
        let spot = Rect::from_center_size(at, Vec2::splat(BUTTON));

        if self.page != Page::None {
            let w = (room.width() - 2.0 * GAP).min(if room.width() > room.height() { 560.0 } else { 400.0 });
            let h = self.panel_h.min(room.height() - 2.0 * GAP);
            let panel = beside(room.shrink(GAP), spot, vec2(w, h));
            self.covers.push(panel);
            // Touches on it stay on it.
            ui.interact(panel, ui.scope_id().with("panel"), Sense::click_and_drag());
            ui.painter().rect_filled(panel, 6.0, BACK.gamma_multiply(0.94));
            ui.painter().rect_stroke(panel, 6.0, (1.0, Color32::from_gray(70)), egui::StrokeKind::Inside);
            let inner = panel.shrink(8.0);
            let used = ui.scope_builder(UiBuilder::new().max_rect(inner), |ui| {
                let scroll = egui::ScrollArea::vertical().max_height(inner.height()).auto_shrink(false);
                scroll.show(ui, |ui| self.keys(ui)).content_size.y
            });
            let h = used.inner + 16.0;
            if (h - self.panel_h).abs() > 0.5 {
                self.panel_h = h;
                ctx.request_repaint();
            }
        }

        let r = ui.interact(spot, ui.scope_id().with("button"), Sense::click_and_drag());
        self.covers.push(spot.expand(4.0));
        if r.dragged() {
            at = reach.clamp(at + r.drag_delta());
            self.button = (at - reach.min) / reach.size().max(Vec2::splat(1.0));
        }
        if r.drag_stopped() {
            model.place_button(self.button.into());
        }
        if r.clicked() || std::mem::take(&mut self.open_menu) {
            menu::open(&ctx, r.id, spot.left_top());
        }
        let mut leave = false;
        let open = menu::show(&ctx, r.id, |m| leave = self.items(m, model));
        if let Some((q, ask)) = &mut self.asking {
            if let Some(yes) = q.show(&ctx) {
                if yes {
                    if let Some(to) = self.viewer.target(model) {
                        model.fleet.send(&to, *ask);
                    }
                }
                self.asking = None;
            }
        }
        if open || self.asking.is_some() || self.covered {
            // Not even the touch that puts the menu away reaches the picture.
            self.covers.push(Rect::EVERYTHING);
        }
        self.spot = Rect::from_center_size(at, Vec2::splat(BUTTON));
        self.draw_button(ui, at, r.is_pointer_button_down_on() || open);
        leave
    }

    fn draw_button(&self, ui: &Ui, at: Pos2, lit: bool) {
        // (Asked first: it looks at the same state.)
        let controller = self.viewer.controller().is_some_and(|(_, works)| !works) && !self.viewer.state().phone;
        let warn = controller || {
            let s = self.viewer.state();
            s.locked || s.view_only || s.allowed.is_some_and(|(k, m)| !k || !m)
        };
        let fade = if lit { 1.0 } else { 0.75 };
        // The menu says what the colour is about.
        let ring = if warn {
            WARN
        } else if self.held.is_empty() {
            Color32::from_gray(if lit { 200 } else { 110 })
        } else {
            GOOD
        };
        let p = ui.painter();
        p.circle_filled(at, BUTTON / 2.0, Color32::from_gray(if lit { 40 } else { 20 }).gamma_multiply(fade));
        p.circle_stroke(at, BUTTON / 2.0 - 1.0, (2.0, ring.gamma_multiply(fade)));
        let whole = Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0));
        let r = Rect::from_center_size(at, Vec2::splat(BUTTON * 0.62));
        if let Some(icon) = self.icon {
            p.image(icon, r, whole, Color32::WHITE.gamma_multiply(fade));
        }
    }

    fn restart(&mut self, model: &Model) {
        self.viewer = model.watch(self.viewer.place());
        self.held.clear();
        self.fingers = Fingers::default();
        self.moved = -SETTLE;
    }

    fn not_connected(&mut self, ui: &mut Ui, model: &Model, room: Rect, phase: &Phase) -> bool {
        let mut leave = false;
        self.typing = false;
        ui.painter().rect_filled(ui.max_rect(), 0.0, BACK);
        let name = self.viewer.title().to_string();
        ui.scope_builder(UiBuilder::new().max_rect(room.shrink(8.0)), |ui| {
            let note = |ui: &mut Ui, text: String, color| ui.add(egui::Label::new(RichText::new(text).color(color)).wrap());
            t::card(ui, &name, |ui| match phase {
                Phase::Waiting(code) => {
                    note(ui, "Someone there has to let you in. It shows this code:".into(), t::TEXT);
                    ui.vertical_centered(|ui| ui.label(RichText::new(code).size(48.0).color(t::TEXT)));
                }
                Phase::Ended(e) => {
                    note(ui, e.to_string(), BAD);
                }
                _ => {
                    note(ui, "Connecting...".into(), MUTED);
                }
            });
            let ended = matches!(phase, Phase::Ended(_));
            let buttons: &[_] = if ended { &[("Back", false, None), ("Connect again", false, None)] } else { &[("Cancel", false, None)] };
            match grid(ui, buttons) {
                Some(0) => leave = true,
                Some(_) => self.restart(model),
                None => {}
            }
        });
        leave
    }

    /// Keys to use along with the picture, so they stay until closed.
    fn keys(&mut self, ui: &mut Ui) {
        let (win, cad, phone) = {
            let s = self.viewer.state();
            (s.system_keys, s.ctrl_alt_del, s.phone)
        };
        if phone {
            self.page = Page::Keys;
        }
        let mut page: Vec<(&str, u16)> = match self.page {
            _ if phone => PHONE_KEYS,
            Page::Keys => KEYS,
            _ => MORE_KEYS,
        }
        .to_vec();
        if !win {
            page.retain(|(_, k)| !keys::is_gui(*k));
        }
        let mut b: Vec<_> = page.iter().map(|(name, k)| (*name, self.held.contains(k), None)).collect();
        if cad {
            b.push(("Ctrl Alt Del", false, None));
        }
        if !phone {
            b.push((if self.page == Page::Keys { "More" } else { "Less" }, false, Some(MUTED)));
        }
        b.push(("Close", false, Some(MUTED)));
        let Some(i) = grid(ui, &b) else { return };
        if let Some((_, k)) = page.get(i) {
            self.button_key(*k);
        } else if i + 1 == b.len() {
            self.close_keys();
        } else if i + 2 == b.len() && !phone {
            self.page = if self.page == Page::Keys { Page::More } else { Page::Keys };
        } else {
            self.viewer.ctrl_alt_del();
        }
    }

    /// Write or paste here; nothing goes to the computer until Send.
    fn text_box(&mut self, ui: &mut Ui, system: &System, room: Rect, busy: bool) {
        let ctx = ui.ctx().clone();
        let allowed = {
            let s = self.viewer.state();
            !s.view_only && s.allowed.is_none_or(|(keyboard, _)| keyboard)
        };
        let b = &mut self.text_box;
        let panel = Rect::from_min_max(pos2(room.min.x, room.max.y - b.height), room.max);
        self.covers.push(panel);
        ui.interact(panel, ui.scope_id().with("text box"), Sense::click_and_drag());
        ui.painter().rect_filled(panel, 0.0, BACK);

        // Goes in where the cursor is, once the box has it.
        let pasted = b.pasted.lock().unwrap().take_if(|_| b.focused);
        if let Some(new) = pasted {
            let new = typing::tidy(&new);
            b.note = if new.is_empty() { "There's no text on the clipboard." } else { "" };
            ctx.input_mut(|i| i.events.push(Event::Paste(new)));
        }
        if let Some((sent, all)) = b.sending.as_ref().map(Typing::progress) {
            if sent >= all {
                b.sending = None;
                b.text.clear();
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
            }
        }

        let used = ui.scope_builder(UiBuilder::new().max_rect(panel.shrink(SLIM)), |ui| {
            let note = if allowed { b.note } else { "The other end has turned your keyboard off." };
            if !note.is_empty() {
                ui.add(egui::Label::new(RichText::new(note).small().color(if allowed { MUTED } else { WARN })).wrap());
            }
            ui.spacing_mut().item_spacing.x = SLIM;
            ui.horizontal(|ui| {
                // The buttons, then the text in what's left.
                let field = ui.available_width() - 2.0 * (icon::SIZE.x + SLIM);
                if let Some((sent, all)) = b.sending.as_ref().map(Typing::progress) {
                    let (r, _) = ui.allocate_exact_size(vec2(field + icon::SIZE.x + SLIM, icon::SIZE.y), Sense::hover());
                    let done = Rect::from_min_max(pos2(r.min.x, r.max.y - 2.0), pos2(r.min.x + r.width() * sent as f32 / all.max(1) as f32, r.max.y));
                    ui.painter().rect_filled(done, 0.0, GOOD);
                    let font = egui::TextStyle::Body.resolve(ui.style());
                    ui.painter().text(r.left_center() + vec2(8.0, 0.0), egui::Align2::LEFT_CENTER, format!("Typing {sent} of {all}"), font, MUTED);
                    if icon_button(ui, Icon::Stop, "Stop", true, Some(WARN)).clicked() {
                        b.text = b.sending.take().map(Typing::stop).unwrap_or_default();
                    }
                    return;
                }
                let clear = if b.text.is_empty() { 0.0 } else { CLEAR };
                let r = ui.push_id("text to send", |ui| t::text_area(ui, &mut b.text, "Write or paste, then send", field - 16.0 - clear, clear, 3)).inner;
                if clear > 0.0 {
                    // Inside the box, at its end.
                    let x = Rect::from_center_size(pos2(ui.min_rect().right() - CLEAR / 2.0 - 4.0, ui.min_rect().center().y), Vec2::splat(CLEAR + 8.0));
                    if ui.interact(x, ui.scope_id().with("clear"), Sense::click()).clicked() {
                        (b.text, b.note) = (String::new(), "");
                    }
                    icon::draw(ui, Icon::Close, Rect::from_center_size(x.center(), Vec2::splat(12.0)), MUTED);
                }
                if b.text.chars().count() > LONGEST {
                    b.text = b.text.chars().take(LONGEST).collect();
                    b.note = "Cut to 20,000 characters: send the rest after.";
                } else if r.changed() && !b.text.is_empty() {
                    b.note = "";
                }
                if r.clicked() || (!self.typing && r.gained_focus()) {
                    (self.typing, self.typing_seen) = (true, false);
                }
                // Moving the pointer or pressing Paste doesn't put the keyboard away.
                if self.typing && !busy && !r.has_focus() {
                    r.request_focus();
                } else if !self.typing && r.has_focus() {
                    r.surrender_focus();
                }
                b.focused = r.has_focus();
                if icon_button(ui, Icon::Paste, "Paste", true, None).clicked() {
                    let (to, ctx) = (b.pasted.clone(), ctx.clone());
                    (system.paste)(Box::new(move |text| {
                        *to.lock().unwrap() = Some(text);
                        ctx.request_repaint();
                    }));
                    (self.typing, self.typing_seen) = (true, false);
                }
                if icon_button(ui, Icon::Send, "Send", allowed && !b.text.is_empty(), Some(GOOD)).clicked() {
                    b.note = "";
                    b.sending = Some(self.viewer.type_out(&b.text));
                }
            });
            ui.min_rect().height()
        });
        let h = used.inner + 2.0 * SLIM;
        if (h - self.text_box.height).abs() > 0.5 {
            self.text_box.height = h;
            ctx.request_repaint();
        }

        // Above it, over the picture: the plain keyboard instead, and close. On
        // the right, unless the floating button is there.
        let size = vec2(2.0 * icon::SIZE.x + SLIM, icon::SIZE.y);
        let at = |x: f32| Rect::from_min_size(pos2(x, panel.min.y - SLIM - size.y), size);
        let right = at(room.max.x - SLIM - size.x);
        let over = right.expand(SLIM).intersects(self.spot);
        let corner = if over { at(room.min.x + SLIM) } else { right };
        self.covers.push(corner);
        ui.scope_builder(UiBuilder::new().max_rect(corner), |ui| {
            ui.spacing_mut().item_spacing.x = SLIM;
            ui.horizontal(|ui| {
                if icon_button(ui, Icon::Keyboard, "Keyboard without the text box", true, None).clicked() {
                    self.text_box.open = false;
                    (self.typing, self.typing_seen) = (true, false);
                }
                if icon_button(ui, Icon::Close, "Close", true, None).clicked() {
                    (self.text_box.open, self.typing) = (false, false);
                }
            });
        });
    }

    /// What's in the menu; true to leave.
    fn items(&mut self, m: &mut menu::Menu, model: &Model) -> bool {
        let (screens, now, sound, locked, allowed, cad, phone, view_only) = {
            let s = self.viewer.state();
            let screens: Vec<u32> = s.monitors.iter().map(|m| m.index).collect();
            (screens, s.stream.map(|x| x.0), s.sound, s.locked, s.allowed, s.ctrl_alt_del, s.phone, s.view_only)
        };
        let title = self.viewer.title().to_string();
        // For what can be done to it.
        let live = self.viewer.target(model).map(|to| {
            model.fleet.look(&to);
            model.fleet.get(&to.key())
        });

        m.custom(0.0, |ui| {
            ui.horizontal(|ui| {
                let ms = self.viewer.round_trip_ms().map_or("Connected".into(), |ms| format!("{ms} ms"));
                pill(ui, &ms, GOOD);
                let off = match allowed {
                    Some((false, false)) => "Keyboard and mouse off",
                    Some((false, true)) => "Keyboard off",
                    Some((true, false)) => "Mouse off",
                    _ => "",
                };
                if view_only {
                    pill(ui, "View only", WARN);
                } else if !off.is_empty() {
                    pill(ui, off, WARN);
                } else if locked {
                    pill(ui, if phone { "In use there" } else { "In use at the computer" }, WARN);
                }
            });
        });
        match live.as_ref().map(|l| (l.busy, l.news())) {
            Some((true, _)) => m.note("Sending...", MUTED),
            Some((_, Some(Ok(done)))) => m.note(done, GOOD),
            Some((_, Some(Err(e)))) => m.note(e, BAD),
            _ => {}
        }
        let controller = self.viewer.controller();
        if let Some((says, works)) = controller {
            m.note(says, if works { MUTED } else { WARN });
        }
        if view_only {
            m.note("Its user can let you touch and type there: under This phone in the app.", MUTED);
        } else if phone {
            let can = allowed.is_none_or(|(_, mouse)| mouse);
            let picked = m.custom(0.0, |ui| {
                let b: Vec<_> = PHONE_BUTTONS.iter().map(|(n, _)| (*n, false, None)).collect();
                ui.add_enabled_ui(can, |ui| grid(ui, &b)).inner
            });
            if let Some(i) = picked.flatten() {
                self.viewer.press(PHONE_BUTTONS[i].1);
                m.close();
            }
        }
        if screens.len() > 1 {
            let names: Vec<String> = (1..=screens.len()).map(|n| format!("Screen {n}")).collect();
            let picked = m.custom(0.0, |ui| {
                let b: Vec<_> = names.iter().zip(&screens).map(|(n, i)| (n.as_str(), now == Some(*i), None)).collect();
                grid(ui, &b)
            });
            if let Some(i) = picked.flatten() {
                self.viewer.select_monitor(screens[i]);
                self.viewer.memory().set(|k| k.screen = Some(screens[i]));
                (self.zoom, self.centre) = (1.0, Vec2::splat(0.5));
                m.close();
            }
        }
        let plain = self.typing && !self.text_box.open;
        if m.item(Item::new(if plain { "Hide the keyboard" } else { "Keyboard" }).enabled(plain || !view_only)) {
            self.typing = !plain;
            self.text_box.open = false;
            self.typing_seen = false;
            if self.typing {
                // Out of the way, keeping Ctrl and the like held for what's typed.
                self.page = Page::None;
            }
        }
        if m.item(Item::new(if self.text_box.open { "Hide the text box" } else { "Keyboard with a text box" }).enabled(self.text_box.open || !view_only)) {
            self.text_box.open = !self.text_box.open;
            (self.typing, self.typing_seen) = (self.text_box.open, false);
            if self.typing {
                self.close_keys();
            }
        }
        if m.item(Item::new(if self.page == Page::None { "Keys" } else { "Hide the keys" }).enabled(self.page != Page::None || !view_only)) {
            if self.page == Page::None {
                self.page = Page::Keys;
            } else {
                self.close_keys();
            }
        }
        let takes_files = {
            let s = self.viewer.state();
            s.clipboard.send && s.clipboard.files
        };
        if m.item(Item::new("Send files").enabled(takes_files && matches!(clip::sending(), Sending::No | Sending::Offered(..) | Sending::Failed(..)))) {
            clip::send();
        }
        if sound {
            let mut on = !self.viewer.memory().get().muted;
            m.check("Sound", &mut on);
            self.viewer.memory().set(|k| k.muted = !on);
            if on {
                let mut v = self.viewer.memory().get().volume() * 100.0;
                let changed = m.custom(200.0, |ui| {
                    let w = ui.available_width() - 60.0;
                    t::slider(ui, &mut v, 0.0..=150.0, 5.0, w, |v| format!("{v:.0}%")).changed()
                });
                if changed == Some(true) {
                    self.viewer.memory().set(|k| k.volume = Some(v / 100.0).filter(|v| (v - 1.0).abs() > 0.001));
                }
            }
        }
        if !phone && !view_only {
            m.check("Game mode", &mut self.game);
            if self.game {
                m.note("Fingers turn the view instead of moving a pointer. It comes on by itself when a game hides the pointer.", MUTED);
            }
        }
        m.submenu("Picture", |m| {
            if m.item(Item::new("Whole screen").enabled(self.zoom != 1.0)) {
                (self.zoom, self.centre) = (1.0, Vec2::splat(0.5));
            }
            let mut on = self.viewer.memory().get().readings;
            m.check("Speed readings", &mut on);
            self.viewer.memory().set(|k| k.readings = on);
            let mut on = self.viewer.smooth();
            if m.check("Smooth video", &mut on) {
                let usual = self.viewer.smooth;
                self.viewer.memory().set(|k| k.smooth_video = Some(on).filter(|on| *on != usual));
            }
            m.note("Frames evenly spaced, so an uneven connection doesn't judder. Adds about one frame of delay.", MUTED);
        });
        self.viewer.memory().save();
        m.separator();
        let about = About { name: &title, known: true, can_wake: false, this: "this phone", phone, can_ask: false };
        if let Some(Picked::Do(ask)) = power_and_displays(m, &about, live.as_ref(), &mut self.force) {
            self.asking = Some((t::computer::question(&title, &ask), ask));
        }
        if cad && m.item("Send Ctrl+Alt+Del") {
            self.viewer.ctrl_alt_del();
        }
        m.separator();
        m.item(Item::new("Disconnect").bad())
    }

    /// The picture, the pointer on it, and fingers. `tall`: the height there
    /// is without the on-screen keyboard, so the picture keeps its size (and
    /// follows the pointer) while typing.
    fn picture(&mut self, ui: &mut Ui, area: Rect, tall: f32) {
        let now = ui.input(|i| i.time);
        let (stream, pointer, locked, problem, phone) = {
            let s = self.viewer.state();
            // A phone has no pointer: fingers touch it directly.
            (s.stream, s.pointer.filter(|_| !s.phone), s.locked, s.problem.clone(), s.phone)
        };
        self.fingers.direct = phone;
        let Some((_, sw, sh)) = stream.filter(|_| problem.is_none() && area.height() > 1.0) else {
            let text = problem.unwrap_or_else(|| "Waiting for the picture...".into());
            ui.scope_builder(UiBuilder::new().max_rect(area.shrink(12.0)), |ui| {
                ui.add(egui::Label::new(RichText::new(text).color(MUTED)).wrap());
            });
            return;
        };
        // Another phone is as tall as this one: show all of it above the keyboard.
        let tall = if phone { area.height() } else { tall };
        let base = fit(vec2(area.width(), tall.max(area.height())), vec2(sw as f32, sh as f32));

        if area.size() != self.area {
            // The keyboard came up, the phone was turned: keep the pointer in view.
            self.area = area.size();
            follow(area, base * self.zoom, self.at, &mut self.centre);
        }

        // The host says where its pointer is; while we move it, we know sooner.
        if let Some(p) = pointer.filter(|p| p.visible) {
            let here = (0.0..=1.0).contains(&p.x) && (0.0..=1.0).contains(&p.y);
            if here && (self.game || !self.fingers.any() && now - self.moved > SETTLE) {
                let at = vec2(p.x, p.y);
                if at != self.at {
                    self.at = at;
                    follow(area, base * self.zoom, self.at, &mut self.centre);
                }
            }
        }
        let game = !phone && (self.game || pointer.is_some_and(|p| !p.visible));
        self.fingers.rests = game;

        for act in self.read_fingers(ui, area, now) {
            let size = base * self.zoom;
            match act {
                Act::At(at) => {
                    let r = place(area, size, &mut self.centre);
                    self.at = ((at - r.min) / size).clamp(Vec2::ZERO, Vec2::splat(1.0));
                    self.viewer.move_to(self.at.x, self.at.y);
                }
                Act::Move(by) if game => {
                    let by = by / size * vec2(sw as f32, sh as f32);
                    self.viewer.move_by(by.x, by.y);
                }
                Act::Move(by) => {
                    self.at = (self.at + by / size).clamp(Vec2::ZERO, Vec2::splat(1.0));
                    self.moved = now;
                    self.viewer.move_to(self.at.x, self.at.y);
                    follow(area, size, self.at, &mut self.centre);
                }
                Act::Held => {
                    crate::phone::call(crate::phone::Do::Buzz);
                }
                Act::Button(button, pressed) => {
                    // Click where the pointer shows, wherever it last was for us.
                    if pressed && !game && pointer.is_some() {
                        self.moved = now;
                        self.viewer.move_to(self.at.x, self.at.y);
                    }
                    self.viewer.input(InputEvent::MouseButton { button, pressed });
                    if !pressed {
                        self.let_go();
                    }
                }
                Act::Scroll(by) => self.viewer.input(InputEvent::Scroll { dx: -by.x / NOTCH, dy: by.y / NOTCH }),
                Act::Zoom { factor, at, by } => {
                    let r = place(area, size, &mut self.centre);
                    let under = (at - by - r.min) / size;
                    self.zoom = (self.zoom * factor).clamp(1.0, MAX_ZOOM);
                    // Keep what's under the fingers under them.
                    self.centre = under + (area.center() - at) / (base * self.zoom);
                }
            }
        }

        let size = base * self.zoom;
        let r = place(area, size, &mut self.centre);
        let shown = r.intersect(area);
        let part = Rect::from_min_max(((shown.min - r.min) / size).to_pos2(), ((shown.max - r.min) / size).to_pos2());
        self.screen.draw(ui, &self.viewer.slot, shown, part);
        if let Some(wait) = self.viewer.slot.wait() {
            ui.ctx().request_repaint_after(wait);
        }
        if !self.viewer.slot.showing() {
            ui.scope_builder(UiBuilder::new().max_rect(area.shrink(12.0)), |ui| {
                let text = format!("Waiting for the picture...\n{sw}x{sh}, {}", self.viewer.report());
                ui.add(egui::Label::new(RichText::new(text).color(MUTED).background_color(BACK)).wrap().selectable(false));
            });
        }

        if self.viewer.memory().get().readings {
            self.readings(ui, area, (sw, sh));
        }

        // The video leaves the pointer out, except while the host's own user
        // has the mouse.
        if let Some(p) = pointer.filter(|p| p.visible && !locked) {
            self.draw_pointer(ui, shown, r.min + self.at * size, p.shape, size.x / sw as f32);
        }
    }

    /// How the connection is doing, over the picture.
    fn readings(&self, ui: &mut Ui, area: Rect, (w, h): (u32, u32)) {
        let r = self.viewer.readings();
        let (sound, mouse, meant) = {
            let s = self.viewer.state();
            (s.sound, s.mouse, s.fps)
        };
        let at_least = |v: f32, good: f32| if v < good { GOOD } else { WARN };
        let mut say = vec![(format!("{w}x{h}"), MUTED)];
        // (A still screen sends few frames, and that's fine.)
        say.push((format!("{:.0} of {meant} fps", r.fps), MUTED));
        say.push((format!("{:.1} Mbit/s", r.mbps), MUTED));
        if let Some(ms) = self.viewer.round_trip_ms() {
            say.push((format!("{ms} ms RTT"), at_least(ms as f32, 30.0)));
        }
        if let Some(ms) = r.latency_ms {
            say.push((format!("{ms:.0} ms latency"), at_least(ms, 60.0)));
        }
        say.push(if r.hitches == 0 { ("Video smooth".into(), GOOD) } else { (format!("{} video hitches", r.hitches), WARN) });
        if r.repaired > 0 {
            say.push((format!("{} frames repaired", r.repaired), MUTED));
        }
        if let Some((delay, stalls, worst)) = mouse {
            if delay > 0 {
                let ms = delay as f32 / 1000.0;
                say.push((format!("Mouse {ms:.0} ms to host"), at_least(ms, 25.0)));
            }
            if stalls > 0 {
                say.push((format!("{stalls} mouse hold-ups, worst {worst} ms"), WARN));
            }
        }
        if let Some(ms) = self.viewer.sound_buffered_ms().filter(|_| sound) {
            say.push((format!("Audio buffer {ms:.0} ms"), MUTED));
        }
        ui.scope_builder(UiBuilder::new().max_rect(area.shrink(8.0)), |ui| {
            ui.spacing_mut().item_spacing = Vec2::splat(4.0);
            ui.horizontal_wrapped(|ui| {
                for (text, color) in &say {
                    pill(ui, text, *color);
                }
            });
        });
    }

    fn draw_pointer(&mut self, ui: &Ui, clip: Rect, tip: Pos2, shape: u64, scale: f32) {
        let s = self.viewer.state();
        let Some(c) = s.shapes.get(&shape) else { return };
        let (w, h) = (c.width as usize, c.height as usize);
        if c.rgba.len() != w * h * 4 || w * h == 0 {
            return;
        }
        if self.cursor.as_ref().is_none_or(|(id, _)| *id != shape) {
            let image = egui::ColorImage::from_rgba_unmultiplied([w, h], &c.rgba);
            self.cursor = Some((shape, ui.ctx().load_texture("pointer", image, egui::TextureOptions::LINEAR)));
        }
        let Some((_, texture)) = &self.cursor else { return };
        // Big enough to see when the whole screen is squeezed onto a phone.
        let scale = scale.max(0.6);
        let r = Rect::from_min_size(tip - vec2(c.hot_x as f32, c.hot_y as f32) * scale, vec2(w as f32, h as f32) * scale);
        let whole = Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0));
        ui.painter().with_clip_rect(clip).image(texture.id(), r, whole, Color32::WHITE);
    }

    fn read_fingers(&mut self, ui: &Ui, area: Rect, now: f64) -> Vec<Act> {
        let events: Vec<Event> = ui.input(|i| i.events.clone());
        let covers = std::mem::take(&mut self.covers);
        let ours = |p: Pos2| area.contains(p) && !covers.iter().any(|c| c.contains(p));
        let mut out = Vec::new();
        for e in &events {
            if let Event::Touch { id, phase, pos, .. } = e {
                if self.fingers.has(id.0) || (*phase == egui::TouchPhase::Start && ours(*pos)) {
                    out.extend(self.fingers.touch(id.0, *phase, *pos, now));
                }
            }
            if let Event::WindowFocused(false) = e {
                out.extend(self.fingers.cancel());
            }
            #[cfg(not(target_os = "android"))]
            out.extend(self.mouse(e, &ours, now));
        }
        out.extend(self.fingers.resting(now));
        if let Some(left) = self.fingers.undecided(now) {
            ui.ctx().request_repaint_after_secs(left as f32 + 0.005);
        }
        out
    }

    /// In the desktop test window: the mouse stands in for a finger.
    #[cfg(not(target_os = "android"))]
    fn mouse(&mut self, e: &Event, ours: &dyn Fn(Pos2) -> bool, now: f64) -> Vec<Act> {
        use egui::{PointerButton, TouchPhase};
        const ID: u64 = u64::MAX;
        match e {
            Event::PointerButton { pos, button: PointerButton::Primary, pressed: true, .. } if ours(*pos) => {
                self.fingers.touch(ID, TouchPhase::Start, *pos, now)
            }
            Event::PointerButton { pos, button: PointerButton::Primary, pressed: false, .. } if self.fingers.has(ID) => {
                self.fingers.touch(ID, TouchPhase::End, *pos, now)
            }
            Event::PointerButton { pos, button: PointerButton::Secondary, pressed, .. } if ours(*pos) => {
                vec![Act::Button(om_proto::MouseButton::Right, *pressed)]
            }
            Event::PointerMoved(pos) if self.fingers.has(ID) => self.fingers.touch(ID, TouchPhase::Move, *pos, now),
            Event::MouseWheel { delta, .. } => vec![Act::Scroll(*delta * NOTCH)],
            _ => Vec::new(),
        }
    }
}

/// Where the keys go: next to the button without covering it if it can, else
/// at the top.
fn beside(room: Rect, button: Rect, size: Vec2) -> Rect {
    let mid = button.center() - size / 2.0;
    let places = [
        pos2(mid.x, button.top() - GAP - size.y),
        pos2(mid.x, button.bottom() + GAP),
        pos2(button.left() - GAP - size.x, mid.y),
        pos2(button.right() + GAP, mid.y),
    ];
    let inside = |p: Pos2| Rect::from_min_size(p.clamp(room.min, (room.max - size).max(room.min)), size);
    let fits = places.into_iter().map(inside).find(|r| !r.intersects(button));
    fits.unwrap_or_else(|| inside(pos2(mid.x, room.top())))
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: Rect = Rect { min: Pos2 { x: 0.0, y: 100.0 }, max: Pos2 { x: 400.0, y: 600.0 } };

    #[test]
    fn small_pictures_are_centred_and_big_ones_fill() {
        let mut c = vec2(0.9, 0.9);
        let r = place(AREA, vec2(400.0, 200.0), &mut c);
        assert_eq!((r.min, c), (pos2(0.0, 250.0), Vec2::splat(0.5)));
        // Zoomed right in on a corner: its edges stay on the area's.
        let mut c = vec2(1.0, 0.0);
        let r = place(AREA, vec2(1600.0, 900.0), &mut c);
        assert_eq!((r.max.x, r.min.y), (400.0, 100.0));
        assert!(c.x < 1.0 && c.y > 0.0);
    }

    #[test]
    fn menu_keeps_clear_of_the_button() {
        let size = vec2(380.0, 200.0);
        for x in [100.0, 200.0, 370.0] {
            for y in [130.0, 300.0, 350.0, 570.0] {
                let b = Rect::from_center_size(pos2(x, y), Vec2::splat(BUTTON));
                let r = beside(AREA, b, size);
                assert!(AREA.contains_rect(r) && (!r.intersects(b) || y == 350.0 || y == 300.0), "{x} {y}: {r:?}");
            }
        }
        // Too tall for above or below: to the side.
        let wide = Rect::from_min_size(Pos2::ZERO, vec2(900.0, 360.0));
        let b = Rect::from_center_size(pos2(870.0, 180.0), Vec2::splat(BUTTON));
        assert!(!beside(wide, b, vec2(560.0, 340.0)).intersects(b));
    }

    #[test]
    fn view_follows_the_pointer() {
        let size = vec2(1600.0, 900.0);
        let mut c = Vec2::splat(0.5);
        follow(AREA, size, vec2(0.52, 0.5), &mut c);
        assert_eq!(c, Vec2::splat(0.5), "still well inside");
        for at in [vec2(0.0, 0.0), vec2(1.0, 1.0), vec2(0.3, 0.9)] {
            follow(AREA, size, at, &mut c);
            let r = place(AREA, size, &mut c);
            assert!(AREA.expand(0.1).contains(r.min + at * size), "{at:?}");
        }
    }

    #[test]
    fn whole_picture_fits() {
        assert_eq!(fit(vec2(400.0, 500.0), vec2(1920.0, 1080.0)), vec2(400.0, 225.0));
        assert_eq!(fit(vec2(800.0, 360.0), vec2(1920.0, 1080.0)), vec2(640.0, 360.0));
    }
}
