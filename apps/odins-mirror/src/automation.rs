//! Driving the app window from scripts, for testing (`odins-mirror ui …`).
//!
//! Off unless the app is started with `ODINS_MIRROR_AUTOMATION=1`. Then:
//! - every themed widget records its kind, label, value and rectangle each
//!   frame (see `record`), so a script can list what's on screen;
//! - a local TCP port (127.0.0.1 only) takes one command per connection,
//!   guarded by a random token. The port and token are written to
//!   `<config dir>/automation.txt`, which `odins-mirror ui` reads;
//! - commands become real egui input events (pointer moves, button presses,
//!   keys, text, wheel), fed in through eframe's raw input hook one frame at
//!   a time, so widgets behave exactly as with a mouse; or screenshots of a
//!   window, saved as PNG.
//!
//! It never touches the OS cursor or keyboard, so it works with the window in
//! the background (not while minimised: eframe skips the UI then).

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{bail, Context as _, Result};
use egui::{Event, Modifiers, PointerButton, Pos2, Rect, RawInput, Ui, ViewportId};

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Whether the app was started with automation on.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------- registry

#[derive(Clone)]
struct Rec {
    viewport: ViewportId,
    kind: &'static str,
    label: String,
    value: String,
    rect: Rect,
    enabled: bool,
    visible: bool,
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

fn viewport_name(id: ViewportId) -> &'static str {
    if id == ViewportId::ROOT {
        "main"
    } else {
        names().lock().unwrap().get(&id).copied().unwrap_or("window")
    }
}

fn viewport_by_name(name: &str) -> Option<ViewportId> {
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
fn snapshot(ctx: &egui::Context) -> Vec<Rec> {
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

// ---------------------------------------------------------------- server

struct Request {
    line: String,
    reply: mpsc::Sender<String>,
}

/// Where `odins-mirror ui` finds a running app.
pub fn info_path(config_dir: &Path) -> PathBuf {
    config_dir.join("automation.txt")
}

/// The app's side: owns the command queue and runs commands frame by frame.
pub struct Automation {
    rx: mpsc::Receiver<Request>,
    running: Option<Running>,
}

struct Running {
    steps: VecDeque<Step>,
    reply: mpsc::Sender<String>,
    done: String,
}

enum Step {
    /// Feed these events to this window in one frame.
    Input(ViewportId, Vec<Event>),
    /// Wait until a widget matching the query is (or isn't) on screen.
    WaitFor { query: Query, gone: bool, deadline: Instant },
    /// A screenshot was requested; the reply comes from its callback.
    Shot,
}

impl Automation {
    /// Start listening if `ODINS_MIRROR_AUTOMATION=1`.
    pub fn start_if_enabled(ctx: &egui::Context, config_dir: &Path) -> Option<Self> {
        if std::env::var("ODINS_MIRROR_AUTOMATION").ok().as_deref() != Some("1") {
            return None;
        }
        match Self::start(ctx, config_dir) {
            Ok(a) => Some(a),
            Err(e) => {
                tracing::warn!("automation unavailable: {e:#}");
                None
            }
        }
    }

    fn start(ctx: &egui::Context, config_dir: &Path) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").context("listen")?;
        let port = listener.local_addr()?.port();
        let mut raw = [0u8; 16];
        getrandom::fill(&mut raw).map_err(|e| anyhow::anyhow!("random token: {e}"))?;
        let token: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        std::fs::create_dir_all(config_dir)?;
        let path = info_path(config_dir);
        std::fs::write(&path, format!("127.0.0.1:{port}\n{token}\n")).with_context(|| format!("write {}", path.display()))?;
        ENABLED.store(true, Ordering::Relaxed);
        tracing::warn!("automation is ON: scripts can control this window (port {port}, details in {})", path.display());

        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::Builder::new().name("om-automation".into()).spawn(move || {
            for stream in listener.incoming().flatten() {
                if let Err(e) = serve(stream, &token, &tx, &ctx) {
                    tracing::debug!("automation client: {e:#}");
                }
            }
        })?;
        Ok(Self { rx, running: None })
    }

    /// Called before every frame of every window (eframe's raw input hook).
    pub fn on_input(&mut self, ctx: &egui::Context, raw: &mut RawInput) {
        if self.running.is_none() {
            if let Ok(req) = self.rx.try_recv() {
                match plan(ctx, &req.line, &req.reply) {
                    Ok(Plan::Reply(text)) => {
                        let _ = req.reply.send(text);
                    }
                    Ok(Plan::Steps(steps, done)) => self.running = Some(Running { steps: steps.into(), reply: req.reply, done }),
                    Err(e) => {
                        let _ = req.reply.send(format!("error: {e:#}"));
                    }
                }
            }
        }
        let Some(run) = &mut self.running else { return };
        let this = raw.viewport_id;
        match run.steps.front_mut() {
            Some(Step::Input(vp, events)) if *vp == this => {
                tracing::debug!("automation: into {}: {events:?}", viewport_name(this));
                raw.events.append(events);
                raw.focused = true;
                run.steps.pop_front();
            }
            Some(Step::Input(vp, _)) => ctx.request_repaint_of(*vp),
            Some(Step::WaitFor { query, gone, deadline }) => {
                let found = find(ctx, query).is_ok();
                if found != *gone {
                    run.steps.pop_front();
                } else if Instant::now() > *deadline {
                    let what = if *gone { "still there" } else { "not found" };
                    let _ = run.reply.send(format!("error: timed out: '{}' {what}", query.text));
                    self.running = None;
                    return;
                }
                ctx.request_repaint_after(Duration::from_millis(50));
            }
            Some(Step::Shot) => {
                // The screenshot callback replies; nothing more to do here.
                self.running = None;
                return;
            }
            None => {
                let _ = run.reply.send(std::mem::take(&mut run.done));
                self.running = None;
                return;
            }
        }
        // Keep frames coming until the command is done.
        ctx.request_repaint_of(this);
        ctx.request_repaint();
    }
}

/// One command per connection: "<token> <command line>\n" → one reply line.
fn serve(stream: TcpStream, token: &str, tx: &mpsc::Sender<Request>, ctx: &egui::Context) -> Result<()> {
    no_inherit(&stream);
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let line = line.trim_end();
    let (given, cmd) = line.split_once(' ').unwrap_or((line, ""));
    let mut out = stream;
    // Compare without stopping at the first difference.
    let ok = given.len() == token.len() && given.bytes().zip(token.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0;
    if !ok {
        writeln!(out, "error: bad token")?;
        return Ok(());
    }
    let (reply_tx, reply_rx) = mpsc::channel();
    tx.send(Request { line: cmd.to_string(), reply: reply_tx })?;
    ctx.request_repaint();
    let reply = reply_rx.recv_timeout(Duration::from_secs(120)).unwrap_or_else(|_| "error: the window didn't respond (minimised?)".into());
    // The reply, then a line with only "." (replies can span lines).
    write!(out, "{reply}\n.\n")?;
    out.flush()?;
    Ok(())
}

/// Keep viewer processes started while a command runs from inheriting the
/// connection (they would hold it open after we're done with it).
#[cfg(windows)]
fn no_inherit(s: &TcpStream) {
    use std::os::windows::io::AsRawSocket;
    use windows::Win32::Foundation::{SetHandleInformation, HANDLE, HANDLE_FLAGS, HANDLE_FLAG_INHERIT};
    unsafe {
        let _ = SetHandleInformation(HANDLE(s.as_raw_socket() as *mut _), HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0));
    }
}

#[cfg(not(windows))]
fn no_inherit(_: &TcpStream) {}

// ---------------------------------------------------------------- commands

enum Plan {
    Reply(String),
    Steps(Vec<Step>, String),
}

#[derive(Clone)]
struct Query {
    text: String,
    kind: Option<String>,
    nth: Option<usize>,
    viewport: Option<ViewportId>,
}

pub const HELP: &str = "\
commands (labels match exactly, else as a substring; case doesn't matter):
  list [text] [--kind K] [--in WINDOW]  widgets on screen: window, kind, label, value, rect
  click LABEL [--kind K] [--nth N] [--in WINDOW] [--right]
  click-at X Y [--in WINDOW] [--right]   (points, from the window's top-left)
  type TEXT                              into the focused text box
  key KEY                                e.g. Enter, Escape, Tab, Backspace, ctrl+A
  scroll AMOUNT [--at LABEL] [--in WINDOW]  positive scrolls down (points)
  wait-for LABEL [--gone] [--timeout SECS] [--kind K] [--in WINDOW]
  screenshot FILE.png [--in WINDOW]
  windows                                 window names for --in
kinds: button tab checkbox radio slider dropdown option text number row status card window-button scroll
windows: main, popup (the connection-request notification)";

fn plan(ctx: &egui::Context, line: &str, reply: &mpsc::Sender<String>) -> Result<Plan> {
    let args = split_args(line);
    let Some((cmd, rest)) = args.split_first() else { return Ok(Plan::Reply(HELP.into())) };
    let mut opts = Opts::parse(rest)?;
    match cmd.as_str() {
        "help" => Ok(Plan::Reply(HELP.into())),
        "windows" => {
            let mut v = vec!["main".to_string()];
            v.extend(names().lock().unwrap().values().map(|s| s.to_string()));
            Ok(Plan::Reply(v.join("\n")))
        }
        "list" => {
            let filter = opts.positional.first().map(|s| s.to_lowercase());
            let lines: Vec<String> = snapshot(ctx)
                .iter()
                .filter(|r| opts.viewport.is_none_or(|v| v == r.viewport))
                .filter(|r| opts.kind.as_deref().is_none_or(|k| k == r.kind))
                .filter(|r| filter.as_deref().is_none_or(|f| r.label.to_lowercase().contains(f) || r.value.to_lowercase().contains(f)))
                .map(describe)
                .collect();
            Ok(Plan::Reply(if lines.is_empty() { "(nothing)".into() } else { lines.join("\n") }))
        }
        "click" => {
            let q = opts.query()?;
            let r = find(ctx, &q)?;
            if !r.visible {
                bail!("'{}' is scrolled out of view; scroll first", r.label);
            }
            if !r.enabled {
                bail!("'{}' is disabled", r.label);
            }
            let done = format!("clicked {}", describe(&r));
            Ok(Plan::Steps(click_steps(r.viewport, r.rect.center(), opts.right), done))
        }
        "click-at" => {
            let [x, y] = [opts.positional.first(), opts.positional.get(1)].map(|v| v.and_then(|s| s.parse::<f32>().ok()));
            let (Some(x), Some(y)) = (x, y) else { bail!("usage: click-at X Y") };
            let vp = opts.viewport.unwrap_or(ViewportId::ROOT);
            Ok(Plan::Steps(click_steps(vp, Pos2::new(x, y), opts.right), format!("clicked at {x},{y}")))
        }
        "type" => {
            let text = opts.positional.join(" ");
            let vp = focused_viewport(ctx);
            Ok(Plan::Steps(vec![Step::Input(vp, vec![Event::Text(text.clone())]), Step::Input(vp, vec![])], format!("typed {text:?}")))
        }
        "key" => {
            let combo = opts.positional.first().context("usage: key KEY")?;
            let (modifiers, key) = parse_key(combo)?;
            let vp = focused_viewport(ctx);
            let ev = |pressed| Event::Key { key, physical_key: None, pressed, repeat: false, modifiers };
            Ok(Plan::Steps(vec![Step::Input(vp, vec![ev(true)]), Step::Input(vp, vec![ev(false)]), Step::Input(vp, vec![])], format!("pressed {combo}")))
        }
        "scroll" => {
            let amount: f32 = opts.positional.first().and_then(|s| s.parse().ok()).context("usage: scroll AMOUNT")?;
            let (vp, at) = match opts.at.take() {
                Some(label) => {
                    let r = find(ctx, &Query { text: label, kind: None, nth: None, viewport: opts.viewport })?;
                    (r.viewport, r.rect.center())
                }
                None => {
                    let vp = opts.viewport.unwrap_or(ViewportId::ROOT);
                    (vp, ctx.input_for(vp, |i| i.content_rect()).center())
                }
            };
            let wheel = Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -amount),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                modifiers: Modifiers::NONE,
            };
            let steps = vec![Step::Input(vp, vec![Event::PointerMoved(at)]), Step::Input(vp, vec![wheel]), Step::Input(vp, vec![]), Step::Input(vp, vec![])];
            Ok(Plan::Steps(steps, format!("scrolled {amount}")))
        }
        "wait-for" => {
            let q = opts.query()?;
            let deadline = Instant::now() + Duration::from_secs_f32(opts.timeout.unwrap_or(10.0));
            let done = format!("{} '{}'", if opts.gone { "gone:" } else { "found:" }, q.text);
            Ok(Plan::Steps(vec![Step::WaitFor { query: q, gone: opts.gone, deadline }], done))
        }
        "screenshot" => {
            let path = PathBuf::from(opts.positional.first().context("usage: screenshot FILE.png")?);
            let vp = opts.viewport.unwrap_or(ViewportId::ROOT);
            let reply = reply.clone();
            let cb = egui::ScreenshotCallback::new(move |img: std::sync::Arc<egui::ColorImage>| {
                let _ = reply.send(match save_png(&img, &path) {
                    Ok(()) => format!("saved {} ({}x{})", path.display(), img.size[0], img.size[1]),
                    Err(e) => format!("error: {e:#}"),
                });
            });
            ctx.send_viewport_cmd_to(vp, egui::ViewportCommand::Screenshot(cb));
            ctx.request_repaint_of(vp);
            Ok(Plan::Steps(vec![Step::Shot], String::new()))
        }
        other => bail!("unknown command '{other}'\n{HELP}"),
    }
}

fn click_steps(vp: ViewportId, at: Pos2, right: bool) -> Vec<Step> {
    let button = if right { PointerButton::Secondary } else { PointerButton::Primary };
    let press = |pressed| Event::PointerButton { pos: at, button, pressed, modifiers: Modifiers::NONE };
    vec![
        Step::Input(vp, vec![Event::PointerMoved(at)]),
        Step::Input(vp, vec![press(true)]),
        Step::Input(vp, vec![press(false)]),
        // One more frame so the click's effects are on screen before we reply.
        Step::Input(vp, vec![]),
    ]
}

/// Typing goes to the window with a focused text box, else the main window.
fn focused_viewport(ctx: &egui::Context) -> ViewportId {
    snapshot(ctx).iter().find(|r| r.kind == "text" && r.value.ends_with("[focused]")).map_or(ViewportId::ROOT, |r| r.viewport)
}

fn describe(r: &Rec) -> String {
    let mut s = format!("[{}] {} {:?}", viewport_name(r.viewport), r.kind, r.label);
    if !r.value.is_empty() {
        s += &format!(" = {:?}", r.value);
    }
    s += &format!(" @ {:.0},{:.0} {:.0}x{:.0}", r.rect.left(), r.rect.top(), r.rect.width(), r.rect.height());
    if !r.enabled {
        s += " (disabled)";
    }
    if !r.visible {
        s += " (out of view)";
    }
    s
}

fn find(ctx: &egui::Context, q: &Query) -> Result<Rec> {
    let all: Vec<Rec> = snapshot(ctx)
        .into_iter()
        .filter(|r| q.viewport.is_none_or(|v| v == r.viewport))
        .filter(|r| q.kind.as_deref().is_none_or(|k| k == r.kind))
        .collect();
    let want = q.text.to_lowercase();
    let exact: Vec<&Rec> = all.iter().filter(|r| r.label.to_lowercase() == want).collect();
    let matches: Vec<&Rec> = if exact.is_empty() { all.iter().filter(|r| r.label.to_lowercase().contains(&want)).collect() } else { exact };
    match (matches.len(), q.nth) {
        (0, _) => bail!("nothing labelled '{}' on screen", q.text),
        (_, Some(n)) => matches.get(n.saturating_sub(1)).map(|r| (*r).clone()).with_context(|| format!("only {} match(es) for '{}'", matches.len(), q.text)),
        (1, None) => Ok(matches[0].clone()),
        (n, None) => {
            let list: Vec<String> = matches.iter().map(|r| format!("  {}", describe(r))).collect();
            bail!("{n} widgets match '{}'; add --nth N or --kind K:\n{}", q.text, list.join("\n"))
        }
    }
}

struct Opts {
    positional: Vec<String>,
    kind: Option<String>,
    nth: Option<usize>,
    viewport: Option<ViewportId>,
    right: bool,
    gone: bool,
    timeout: Option<f32>,
    at: Option<String>,
}

impl Opts {
    fn parse(args: &[String]) -> Result<Self> {
        let mut o = Opts { positional: vec![], kind: None, nth: None, viewport: None, right: false, gone: false, timeout: None, at: None };
        let mut it = args.iter();
        while let Some(a) = it.next() {
            let mut val = |name: &str| it.next().cloned().with_context(|| format!("{name} needs a value"));
            match a.as_str() {
                "--kind" => o.kind = Some(val("--kind")?),
                "--nth" => o.nth = Some(val("--nth")?.parse().context("--nth takes a number")?),
                "--in" => {
                    let n = val("--in")?;
                    o.viewport = Some(viewport_by_name(&n).with_context(|| format!("no window called '{n}' (see: windows)"))?);
                }
                "--right" => o.right = true,
                "--gone" => o.gone = true,
                "--timeout" => o.timeout = Some(val("--timeout")?.parse().context("--timeout takes seconds")?),
                "--at" => o.at = Some(val("--at")?),
                _ => o.positional.push(a.clone()),
            }
        }
        Ok(o)
    }

    fn query(&self) -> Result<Query> {
        let text = self.positional.join(" ");
        if text.is_empty() {
            bail!("which widget? give its label");
        }
        Ok(Query { text, kind: self.kind.clone(), nth: self.nth, viewport: self.viewport })
    }
}

/// Split a command line on spaces, keeping "double quoted" parts together.
pub fn split_args(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut quoted, mut any) = (false, false);
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' if quoted => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            c => cur.push(c),
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Quote arguments for `split_args`.
pub fn join_args(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if a.is_empty() || a.chars().any(|c| c.is_whitespace() || c == '"') {
                format!("\"{}\"", a.replace('\\', "\\\\").replace('"', "\\\""))
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_key(combo: &str) -> Result<(Modifiers, egui::Key)> {
    let mut m = Modifiers::NONE;
    let parts: Vec<&str> = combo.split('+').collect();
    let (last, mods) = parts.split_last().context("empty key")?;
    for p in mods {
        match p.to_lowercase().as_str() {
            "ctrl" | "control" => {
                m.ctrl = true;
                m.command = true;
            }
            "shift" => m.shift = true,
            "alt" => m.alt = true,
            other => bail!("unknown modifier '{other}'"),
        }
    }
    let key = egui::Key::from_name(last)
        .or_else(|| {
            // Accept any case: "enter", "ESCAPE", "a".
            let mut c = last.chars();
            let title: String = c.next().map(|f| f.to_uppercase().chain(c.flat_map(|x| x.to_lowercase())).collect()).unwrap_or_default();
            egui::Key::from_name(&title)
        })
        .with_context(|| format!("unknown key '{last}'"))?;
    Ok((m, key))
}

fn save_png(img: &egui::ColorImage, path: &Path) -> Result<()> {
    let [w, h] = img.size;
    let mut buf = Vec::with_capacity(w * h * 4);
    for p in &img.pixels {
        buf.extend_from_slice(&p.to_srgba_unmultiplied());
    }
    let out = image::RgbaImage::from_raw(w as u32, h as u32, buf).context("image size")?;
    out.save(path).with_context(|| format!("save {}", path.display()))?;
    Ok(())
}

// ---------------------------------------------------------------- client

/// `odins-mirror ui <command…>`: send one command to the running app.
pub fn client(config_dir: &Path, args: &[String]) -> Result<String> {
    let path = info_path(config_dir);
    let info = std::fs::read_to_string(&path)
        .with_context(|| format!("no running app with automation on ({} missing; start the app with ODINS_MIRROR_AUTOMATION=1)", path.display()))?;
    let mut lines = info.lines();
    let (Some(addr), Some(token)) = (lines.next(), lines.next()) else { bail!("{} is malformed", path.display()) };
    let mut s = TcpStream::connect(addr).with_context(|| format!("connect to the app at {addr} (is it still running?)"))?;
    writeln!(s, "{token} {}", join_args(args))?;
    // Lines up to the "." that ends the reply.
    let mut lines = Vec::new();
    for line in BufReader::new(s).lines() {
        let line = line.context("read the app's reply")?;
        if line == "." {
            return Ok(lines.join("\n"));
        }
        lines.push(line);
    }
    bail!("the app closed the connection without replying")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_round_trip() {
        let args: Vec<String> = ["click", "Copy invite", "--nth", "2", "say \"hi\"", ""].iter().map(|s| s.to_string()).collect();
        assert_eq!(split_args(&join_args(&args)), args);
    }

    #[test]
    fn keys() {
        assert_eq!(parse_key("enter").unwrap().1, egui::Key::Enter);
        assert_eq!(parse_key("Escape").unwrap().1, egui::Key::Escape);
        let (m, k) = parse_key("ctrl+a").unwrap();
        assert!(m.ctrl && k == egui::Key::A);
    }
}
