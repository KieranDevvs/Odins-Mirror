//! One open connection to a computer's screen: what it has told us, and the
//! threads that decode its video and play its sound.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use om_audio::playback::PlayerControls;
use om_clip::transfers::Transfers;
use om_clip::Policy;
use om_net::Identity;
use om_proto::{ClientMsg, ControllerState, CursorShape, HostKind, InputEvent, MonitorDesc, PhoneButton};
use om_remote::media::{Frame, Hitches};
use om_remote::remember::Memory;
use om_remote::fleet::Target;
use om_remote::view::{self, Controls, Event, To};
use om_remote::Error;

use crate::clip;
use crate::decode::{Decoder, Format, Route};
use crate::model::{At, Place};
use crate::pads;
use crate::picture::Slot;
use crate::typing::Typing;

/// Not drawn for this long: the app isn't on screen, so stop the video.
const AWAY: Duration = Duration::from_secs(4);
/// Undecoded frames that may wait before skipping to a fresh keyframe.
const BACKLOG: usize = 12;
/// A decoder that has given no picture for this long is swapped for the next
/// kind, if it has had a few frames to work with.
const NO_PICTURE: Duration = Duration::from_millis(1500);
const FEW: u32 = 3;
/// The kind of decoder that works on this phone (an index in `Route::ALL`).
static ROUTE: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Clone, PartialEq, Default)]
pub enum Phase {
    #[default]
    Connecting,
    /// The computer is asking its user; the code to compare.
    Waiting(String),
    On,
    /// The app went into the background.
    Away,
    Ended(Error),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pointer {
    pub visible: bool,
    pub shape: u64,
    pub x: f32,
    pub y: f32,
}

#[derive(Default)]
pub struct State {
    pub phase: Phase,
    /// Who it is, once it has let us in.
    pub fingerprint: Option<String>,
    pub monitors: Vec<MonitorDesc>,
    /// The monitor being shown and the video's size.
    pub stream: Option<(u32, u32, u32)>,
    /// Its frames in a second.
    pub fps: u32,
    /// Our mouse's way there: the delay in microseconds, hold-ups, and the worst in ms.
    pub mouse: Option<(u32, u32, u32)>,
    pub sound: bool,
    pub locked: bool,
    /// What the computer lets us use: (keyboard, mouse).
    pub allowed: Option<(bool, bool)>,
    /// How our controllers are doing there, once it has said.
    pub controller: Option<ControllerState>,
    /// When it let us in.
    pub since: Option<Instant>,
    pub system_keys: bool,
    pub ctrl_alt_del: bool,
    /// Which way copies go.
    pub clipboard: Policy,
    /// It's a phone, and one that only lets us watch.
    pub phone: bool,
    pub view_only: bool,
    pub shapes: HashMap<u64, CursorShape>,
    pub pointer: Option<Pointer>,
    /// Why there's no picture.
    pub problem: Option<String>,
}

/// How the video is arriving.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Readings {
    pub fps: f32,
    pub mbps: f32,
    /// From the screen there to the screen here.
    pub latency_ms: Option<f32>,
    /// Frames held up on the way, and rebuilt from repair data, lately.
    pub hitches: u64,
    pub repaired: u64,
}

/// What has arrived since the start.
#[derive(Default)]
struct Arrived {
    frames: AtomicUsize,
    bytes: AtomicU64,
    hitches: AtomicU64,
    repaired: AtomicU64,
}

/// Works out the readings, once a second.
struct Meter {
    since: Instant,
    /// Pictures and bytes there were then.
    before: (u64, u64),
    /// Hitches and repairs there were in each of the last seconds.
    lately: VecDeque<(u64, u64)>,
    now: Readings,
}

pub struct Viewer {
    /// Smooth video, unless this computer was set otherwise.
    pub smooth: bool,
    place: Place,
    /// How this computer was left last time (once it's known which it is).
    memory: Arc<Mutex<Memory>>,
    state: Arc<Mutex<State>>,
    controls: Controls,
    pub slot: Arc<Slot>,
    /// Files copied there, to save here.
    pub transfers: Arc<Transfers>,
    arrived: Arc<Arrived>,
    meter: Mutex<Meter>,
    audio: Arc<Mutex<Option<PlayerControls>>>,
    drawn: Arc<Mutex<Instant>>,
    task: tokio::task::JoinHandle<()>,
    rt: tokio::runtime::Handle,
}

enum Job {
    Stream(u32, Format),
    Frame(Frame),
}

impl Viewer {
    /// `learn` is told who it is (its name and fingerprint) and returns how it
    /// was left.
    pub fn open(
        rt: &tokio::runtime::Runtime,
        id: Arc<Identity>,
        place: Place,
        to: To,
        name: String,
        learn: impl Fn(&str, &str) -> Memory + Send + Sync + 'static,
        ctx: egui::Context,
    ) -> Self {
        let (controls, outbox) = Controls::new();
        let state: Arc<Mutex<State>> = Arc::default();
        let slot = Arc::new(Slot::new(controls.clock.clone()));
        let audio: Arc<Mutex<Option<PlayerControls>>> = Arc::default();
        let drawn = Arc::new(Mutex::new(Instant::now()));
        let transfers = {
            let ctx = ctx.clone();
            Transfers::new(clip::DOWNLOADS, move || ctx.request_repaint())
        };

        let queued = Arc::new(AtomicUsize::new(0));
        let jobs = decoder_thread(controls.clone(), state.clone(), slot.clone(), queued.clone(), ctx.clone());
        let memory: Arc<Mutex<Memory>> = Arc::default();
        // Once it's connected: the player, and the screen that was on last time.
        let sound: OnceLock<mpsc::Sender<Vec<u8>>> = OnceLock::new();
        let screen = Mutex::new(None);
        let arrived: Arc<Arrived> = Arc::default();
        let held_up = Mutex::new(Hitches::default());
        let on = {
            let (state, ctx, arrived, controls) = (state.clone(), ctx.clone(), arrived.clone(), controls.clone());
            let (memory, audio, transfers, title) = (memory.clone(), audio.clone(), transfers.clone(), place.title.clone());
            move |e: Event| {
                // The busy ones first, without waiting on the screen's lock.
                let e = match e {
                    Event::Frame(f) => {
                        queued.fetch_add(1, Ordering::Relaxed);
                        arrived.frames.fetch_add(1, Ordering::Relaxed);
                        arrived.bytes.fetch_add(f.data.len() as u64, Ordering::Relaxed);
                        arrived.repaired.fetch_add(f.repaired as u64, Ordering::Relaxed);
                        let late = held_up.lock().unwrap().held_up(f.capture_us, Instant::now());
                        arrived.hitches.fetch_add(late as u64, Ordering::Relaxed);
                        let _ = jobs.send(Job::Frame(f));
                        return;
                    }
                    Event::Sound(d) => {
                        if let Some(tx) = sound.get() {
                            let _ = tx.send(d.to_vec());
                        }
                        return;
                    }
                    e => e,
                };
                if let Event::Copied(mut offer, fetch) = e {
                    if !clip::can_save() {
                        offer.files.clear();
                    }
                    // (With no files it takes away what was offered before.)
                    transfers.offer(0, &title, &offer, fetch.clone());
                    clip::put(offer, fetch);
                    return;
                }
                if let Event::Rumble { pad, strong, weak } = e {
                    pads::shake(pad, strong, weak);
                    return;
                }
                if let Event::Connected { host_name, fingerprint, kind } = &e {
                    // Android has no way to be given a controller.
                    if *kind == HostKind::Computer {
                        pads::look();
                        pads::give(&controls.pads);
                    }
                    let m = learn(host_name, fingerprint);
                    *screen.lock().unwrap() = m.get().screen;
                    if let Ok(tx) = om_audio::playback::spawn(audio.clone(), m.get().volume(), m.get().muted) {
                        let _ = sound.set(tx);
                    }
                    *memory.lock().unwrap() = m;
                }
                let mut s = state.lock().unwrap();
                match e {
                    Event::Frame(_) | Event::Sound(_) | Event::Copied(..) | Event::Rumble { .. } => {}
                    Event::Controller(c) => s.controller = Some(c),
                    Event::Clipboard(p) => s.clipboard = p,
                    Event::Stream { stream_id, monitor, codec, color, width, height, fps } => {
                        tracing::info!("stream {stream_id}: monitor {monitor}, {width}x{height}, {codec:?}, {color:?}");
                        s.stream = Some((monitor, width, height));
                        s.fps = fps;
                        if let Some(index) = screen.lock().unwrap().take().filter(|i| *i != monitor) {
                            controls.send(ClientMsg::SelectMonitor { index });
                        }
                        s.problem = None;
                        let _ = jobs.send(Job::Stream(stream_id, Format { codec, color, width, height }));
                    }
                    Event::Waiting(code) => s.phase = Phase::Waiting(code),
                    Event::Connected { host_name, kind, fingerprint } => {
                        s.fingerprint = Some(fingerprint);
                        s.phone = kind == HostKind::Phone;
                        tracing::info!("watching {host_name}");
                        s.phase = Phase::On;
                        s.since = Some(Instant::now());
                    }
                    Event::Monitors(m) => s.monitors = m,
                    Event::Audio(on) => s.sound = on,
                    Event::Locked(l) => s.locked = l,
                    Event::Mouse { delay_us, stalls, worst_stall_ms } => s.mouse = Some((delay_us, stalls, worst_stall_ms)),
                    Event::Allowed { keyboard, mouse } => s.allowed = Some((keyboard, mouse)),
                    Event::Access { system_keys, ctrl_alt_del, view_only } => {
                        (s.system_keys, s.ctrl_alt_del, s.view_only) = (system_keys, ctrl_alt_del, view_only);
                    }
                    Event::CursorShape(c) => {
                        if s.shapes.len() > 64 {
                            s.shapes.clear();
                        }
                        s.shapes.insert(c.id, c);
                    }
                    Event::Cursor { visible, shape, x, y } => s.pointer = Some(Pointer { visible, shape, x, y }),
                }
                drop(s);
                ctx.request_repaint();
            }
        };
        let task = {
            let (state, drawn, transfers, controls) = (state.clone(), drawn.clone(), transfers.clone(), controls.clone());
            rt.spawn(async move {
                let away = async {
                    while drawn.lock().unwrap().elapsed() < AWAY {
                        // Out of sight, but not done with it.
                        if clip::choosing() || om_clip::leaving() || transfers.busy() {
                            *drawn.lock().unwrap() = Instant::now();
                        }
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                };
                // Android shows apps what's copied only while they're in front.
                let look = clip::look(|| state.lock().unwrap().clipboard.send && drawn.lock().unwrap().elapsed() < AWAY / 2);
                let phase = tokio::select! {
                    e = view::run(&id, &to, &name, outbox, clip::copies(), on) => Phase::Ended(e),
                    _ = away => Phase::Away,
                    _ = look => Phase::Away,
                };
                transfers.owner_gone(0);
                pads::take_back(&controls.pads);
                tracing::info!("stopped watching: {phase:?}");
                state.lock().unwrap().phase = phase;
                ctx.request_repaint();
            })
        };
        let meter = Mutex::new(Meter { since: Instant::now(), before: (0, 0), lately: VecDeque::new(), now: Readings::default() });
        Self { smooth: false, place, memory, state, controls, slot, transfers, arrived, meter, audio, drawn, task, rt: rt.handle().clone() }
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Where it is, to open it again.
    pub fn place(&self) -> Place {
        let mut p = self.place.clone();
        if let At::Address { fingerprint, .. } = &mut p.at {
            // Whoever it was has to be there again.
            *fingerprint = fingerprint.take().or_else(|| self.state().fingerprint.clone());
        }
        p
    }

    /// What to know about the controller connected to this phone, if there is
    /// one, and whether it works there.
    pub fn controller(&self) -> Option<(&'static str, bool)> {
        if pads::count() == 0 {
            return None;
        }
        let s = self.state();
        let since = s.since?;
        Some(match s.controller {
            _ if s.phone => ("Your controller works with computers, not with phones.", false),
            Some(ControllerState::Ready) => ("Your controller is connected to it, as an Xbox controller.", true),
            Some(ControllerState::TurnedOff) => ("Its user has turned your controller off.", false),
            Some(ControllerState::NoDriver) => ("Your controller needs a driver there. On that PC, Odin's Mirror has it under Settings, Sharing.", false),
            Some(ControllerState::Unsupported) => ("Your controller can't be used on this kind of computer.", false),
            Some(ControllerState::Full) => ("Your controller can't be used: four are connected to it already.", false),
            Some(ControllerState::Failed) => ("Your controller couldn't be connected there. The log on that computer says why.", false),
            // It answers as soon as it hears about one.
            None if since.elapsed() > Duration::from_secs(3) => ("Your controller needs a newer Odin's Mirror on that computer.", false),
            None => return None,
        })
    }

    pub fn title(&self) -> &str {
        &self.place.title
    }

    /// For what can be done to it, once it's known who it is.
    pub fn target(&self, model: &crate::model::Model) -> Option<Target> {
        let fingerprint = self.state().fingerprint.clone();
        Some(match self.place().at {
            At::Address { address, fingerprint } => Target { address: Some(address), fingerprint: Some(fingerprint?), through: None },
            At::Friend { friend, machine } => Target { fingerprint: Some(fingerprint?), ..model.shared_target(&friend, &machine) },
        })
    }

    /// How this computer was left last time.
    pub fn memory(&self) -> MutexGuard<'_, Memory> {
        self.memory.lock().unwrap()
    }

    /// The screen is being drawn: keep the video coming.
    pub fn drawing(&self) {
        *self.drawn.lock().unwrap() = Instant::now();
    }

    /// Type a whole text there, key by key.
    pub fn type_out(&self, text: &str) -> Typing {
        Typing::start(&self.rt, self.controls.clone(), text)
    }

    pub fn input(&self, ev: InputEvent) {
        self.controls.input(ev);
    }

    /// Put the pointer at a place on the picture (0..1).
    pub fn move_to(&self, x: f32, y: f32) {
        self.controls.pointer.set_abs(x, y);
    }

    /// Move the mouse, for games that have taken the pointer.
    pub fn move_by(&self, dx: f32, dy: f32) {
        self.controls.pointer.add_rel(dx as f64, dy as f64);
    }

    pub fn select_monitor(&self, index: u32) {
        self.controls.send(ClientMsg::SelectMonitor { index });
    }

    pub fn ctrl_alt_del(&self) {
        self.controls.send(ClientMsg::SecureAttention);
    }

    /// Press one of a phone's own buttons.
    pub fn press(&self, b: PhoneButton) {
        self.controls.send(ClientMsg::PhoneButton(b));
    }

    /// How the video is doing, for when there's no picture.
    pub fn report(&self) -> String {
        format!("{} frames received, {}", self.arrived.frames.load(Ordering::Relaxed), self.slot.report())
    }

    pub fn round_trip_ms(&self) -> Option<u64> {
        Some(self.controls.clock.rtt_us()).filter(|r| *r > 0).map(|r| r.div_ceil(1000))
    }

    /// Call at least once a second while they show.
    pub fn readings(&self) -> Readings {
        let mut m = self.meter.lock().unwrap();
        let secs = m.since.elapsed().as_secs_f32();
        if secs >= 1.0 {
            let load = |n: &AtomicU64| n.load(Ordering::Relaxed);
            let (pictures, bytes) = (self.slot.count(), load(&self.arrived.bytes));
            let bad = (load(&self.arrived.hitches), load(&self.arrived.repaired));
            m.lately.push_back(bad);
            if m.lately.len() > 6 {
                m.lately.pop_front();
            }
            let first = m.lately.front().copied().unwrap_or(bad);
            m.now = Readings {
                fps: (pictures - m.before.0) as f32 / secs,
                mbps: (bytes - m.before.1) as f32 * 8.0 / 1e6 / secs,
                latency_ms: self.slot.latency_ms(),
                hitches: bad.0 - first.0,
                repaired: bad.1 - first.1,
            };
            (m.since, m.before) = (Instant::now(), (pictures, bytes));
        }
        m.now
    }

    /// Whether frames are evenly spaced.
    pub fn smooth(&self) -> bool {
        self.memory().get().smooth_video.unwrap_or(self.smooth)
    }

    /// Call every time it's drawn, for what's been changed: the player only
    /// starts with the first sound.
    pub fn apply(&self) {
        let fps = self.state().fps.clamp(1, 240);
        self.slot.space(self.smooth().then(|| Duration::from_secs(1) / fps));
        let m = self.memory();
        if let Some(a) = self.audio.lock().unwrap().as_ref() {
            a.set_muted(m.get().muted);
            a.set_volume(m.get().volume());
        }
    }

    pub fn sound_buffered_ms(&self) -> Option<f32> {
        self.audio.lock().unwrap().as_ref().map(PlayerControls::buffered_ms)
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        // Disconnects; the computer lets go of anything still held down.
        self.task.abort();
        pads::take_back(&self.controls.pads);
        clip::let_go();
    }
}

/// Decodes on its own thread until the connection is gone.
fn decoder_thread(
    controls: Controls,
    state: Arc<Mutex<State>>,
    slot: Arc<Slot>,
    queued: Arc<AtomicUsize>,
    ctx: egui::Context,
) -> mpsc::Sender<Job> {
    let (tx, rx) = mpsc::channel::<Job>();
    let work = move || {
        let mut now: Option<(u32, Format, Decoder)> = None;
        // Skipping everything until a keyframe, last asked for at this time.
        let mut need_key = true;
        let mut asked: Option<Instant> = None;
        let (mut since, mut shown0) = (Instant::now(), 0);
        let shown: Arc<dyn Fn() + Send + Sync> = {
            let ctx = ctx.clone();
            Arc::new(move || ctx.request_repaint())
        };
        // Pictures there were when this decoder began, when, and frames it's had.
        let (mut had, mut began, mut fed) = (0, Instant::now(), 0);
        let open = |f: Format| {
            let route = Route::ALL[ROUTE.load(Ordering::Relaxed) % Route::ALL.len()];
            Decoder::open(f, route, slot.clone(), shown.clone())
                .map_err(|e| {
                    slot.note(format!("{route:?}: {e:#}"));
                    state.lock().unwrap().problem = Some(e.to_string());
                    ctx.request_repaint();
                })
                .ok()
        };
        loop {
            let job = match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(j) => Some(j),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            // Nothing to see yet? A still screen sends nothing more by itself, so
            // ask for more; then try another way of decoding.
            if let Some((id, f, _)) = now.as_ref().filter(|_| slot.count() == had) {
                if began.elapsed() > NO_PICTURE && fed >= FEW {
                    let (id, f) = (*id, *f);
                    drop(now.take());
                    let next = ROUTE.fetch_add(1, Ordering::Relaxed) + 1;
                    tracing::warn!("no picture; trying {:?}", Route::ALL[next % Route::ALL.len()]);
                    now = open(f).map(|d| (id, f, d));
                    (had, began, fed, need_key, asked) = (slot.count(), Instant::now(), 0, true, None);
                }
                if asked.is_none_or(|t| t.elapsed() > Duration::from_millis(400)) {
                    asked = Some(Instant::now());
                    controls.send(ClientMsg::RequestKeyframe);
                }
            }
            let Some(job) = job else { continue };
            let frame = match job {
                Job::Stream(id, f) => {
                    // The old one first: phones have few decoders.
                    drop(now.take());
                    now = open(f).map(|d| (id, f, d));
                    (had, began, fed, need_key, asked) = (slot.count(), Instant::now(), 0, true, Some(Instant::now()));
                    continue;
                }
                Job::Frame(f) => f,
            };
            let waiting = queued.fetch_sub(1, Ordering::Relaxed) - 1;
            let Some((id, format, dec)) = now.as_mut().filter(|n| n.0 == frame.stream_id) else { continue };
            need_key |= waiting > BACKLOG;
            need_key &= !frame.keyframe;
            if need_key {
                if asked.is_none_or(|t| t.elapsed() > Duration::from_millis(500)) {
                    asked = Some(Instant::now());
                    controls.send(ClientMsg::RequestKeyframe);
                }
                continue;
            }
            fed += 1;
            if let Err(e) = dec.decode(&frame.data, frame.capture_us) {
                slot.note(format!("decoding: {e:#}"));
                let (id, f) = (*id, *format);
                drop(now.take());
                now = open(f).map(|d| (id, f, d));
                (need_key, asked) = (true, None);
            }
            if since.elapsed() > Duration::from_secs(5) {
                let n = slot.count();
                let fps = (n - shown0) as f32 / since.elapsed().as_secs_f32();
                tracing::info!("video {fps:.1} fps, round trip {} ms", controls.clock.rtt_us() / 1000);
                (since, shown0) = (Instant::now(), n);
            }
        }
    };
    if let Err(e) = std::thread::Builder::new().name("om-decode".into()).spawn(work) {
        tracing::error!("decoder thread: {e}");
    }
    tx
}
