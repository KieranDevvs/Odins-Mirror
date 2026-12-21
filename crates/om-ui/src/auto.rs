//! What's on screen, for scripts: each themed control notes where it drew
//! itself and what it says. The desktop app's `automation` serves it. Does
//! nothing unless `enable` was called.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use egui::{Rect, Ui, ViewportId};

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Record widgets from now on.
pub fn enable() {
    ENABLED.store(true, Ordering::Relaxed);
}

/// Whether the app was started with automation on.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------- registry

/// A widget as last drawn.
#[derive(Clone)]
pub struct Rec {
    pub viewport: ViewportId,
    pub kind: &'static str,
    pub label: String,
    pub value: String,
    pub rect: Rect,
    pub enabled: bool,
    pub visible: bool,
}

type Frames = HashMap<ViewportId, (u64, Vec<Rec>)>;

fn registry() -> &'static Mutex<Frames> {
    static R: OnceLock<Mutex<Frames>> = OnceLock::new();
    R.get_or_init(Default::default)
}

fn names() -> &'static Mutex<HashMap<ViewportId, &'static str>> {
    static N: OnceLock<Mutex<HashMap<ViewportId, &'static str>>> = OnceLock::new();
    N.get_or_init(Default::default)
}

/// Give a window a name scripts can use (`--in popup`). The main window is "main".
pub fn name_viewport(id: ViewportId, name: &'static str) {
    names().lock().unwrap().insert(id, name);
}

/// Every window with a name, besides "main".
pub fn viewport_names() -> Vec<String> {
    names().lock().unwrap().values().map(|s| s.to_string()).collect()
}

pub fn viewport_name(id: ViewportId) -> &'static str {
    if id == ViewportId::ROOT {
        "main"
    } else {
        names().lock().unwrap().get(&id).copied().unwrap_or("window")
    }
}

pub fn viewport_by_name(name: &str) -> Option<ViewportId> {
    if name == "main" {
        return Some(ViewportId::ROOT);
    }
    names().lock().unwrap().iter().find(|(_, n)| **n == name).map(|(id, _)| *id)
}

thread_local! {
    /// The last settings label drawn, which names the control after it.
    static LAST_LABEL: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// A settings label: the next control recorded takes it as its name.
pub fn label_for_next(text: &str) {
    if enabled() {
        LAST_LABEL.with(|l| *l.borrow_mut() = Some(text.to_string()));
    }
}

/// Record a widget drawn this frame. `label` empty means "use the settings
/// label before it, if any".
pub fn record(ui: &Ui, kind: &'static str, label: &str, value: &str, rect: Rect) {
    if !enabled() {
        return;
    }
    let pending = LAST_LABEL.with(|l| l.borrow_mut().take());
    let label = if label.is_empty() { pending.unwrap_or_default() } else { label.to_string() };
    push(ui, kind, label, value, rect);
}

/// Record a control named by the settings label before it, or by `fallback`
/// (e.g. a text box's hint) if there is none.
pub fn record_labelled(ui: &Ui, kind: &'static str, fallback: &str, value: &str, rect: Rect) {
    if !enabled() {
        return;
    }
    let label = LAST_LABEL.with(|l| l.borrow_mut().take()).unwrap_or_else(|| fallback.to_string());
    push(ui, kind, label, value, rect);
}

fn push(ui: &Ui, kind: &'static str, label: String, value: &str, rect: Rect) {
    let ctx = ui.ctx();
    let viewport = ctx.viewport_id();
    let pass = ctx.cumulative_pass_nr_for(viewport);
    let rec = Rec {
        viewport,
        kind,
        label,
        value: value.to_string(),
        rect,
        enabled: ui.is_enabled(),
        visible: ui.is_rect_visible(rect) && ui.clip_rect().contains(rect.center()),
    };
    let mut reg = registry().lock().unwrap();
    let frame = reg.entry(viewport).or_insert((pass, Vec::new()));
    if frame.0 != pass {
        *frame = (pass, Vec::new());
    }
    frame.1.push(rec);
}

/// Widgets from each window's last frame. A window that has drawn a frame
/// since without recording anything (hidden, closed) shows nothing.
pub fn snapshot(ctx: &egui::Context) -> Vec<Rec> {
    let reg = registry().lock().unwrap();
    let current = |id: &ViewportId, pass: u64| ctx.cumulative_pass_nr_for(*id) <= pass + 1;
    let mut out: Vec<Rec> = Vec::new();
    // Main window first, then the others.
    if let Some((pass, v)) = reg.get(&ViewportId::ROOT) {
        if current(&ViewportId::ROOT, *pass) {
            out.extend(v.iter().cloned());
        }
    }
    for (id, (pass, v)) in reg.iter() {
        if *id != ViewportId::ROOT && current(id, *pass) {
            out.extend(v.iter().cloned());
        }
    }
    out
}
