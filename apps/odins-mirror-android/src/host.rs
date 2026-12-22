//! This phone as a host: others watch and control it, once its user has let
//! them in. Who gets in is `om_host::door`, the same as on a computer; what's
//! seen, heard and touched goes through Android (see `phone`).
//!
//! Android has its user agree to sharing the screen every time, so sharing is
//! switched on by hand and lasts until it's switched off, the app is closed or
//! Android ends it (it may when the phone locks). While it's on and its user is
//! signed in, their friends see the phone and can ask to connect.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc as std_mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use om_audio::{AudioFilter, FilterMode};
use om_clip::transfers::{Stage, Transfers};
use om_clip::{Policy, QuicFetch};
use om_host::door::{Commands, Door, Seat, Visitor};
use om_host::feed::{spawn_video_forwarder, Packet, RateLimits};
use om_host::input::{input_loop, Allowed, Arrival, InputCmd};
use om_host::trust::TrustStore;
use om_friends::account::SavedAccount;
use om_friends::presence::{self, PresenceStatus, Tickets};
use om_friends::upnp::{PortForward, UpnpStatus};
use om_input::{ArbiterConfig, HostActivity, Rect, ScreenMap};
use om_net::quinn::{Connection, Endpoint};
use om_net::Identity;
use om_proto::{Auth, ClientMsg, Codec, ColorInfo, ColorMatrix, FrameHeader, HostCommand, HostKind, HostMsg, HostStatus, MonitorDesc, PhoneButton, PROTOCOL_VERSION};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, watch};

use crate::clip;
use crate::hands::Hands;
use crate::phone::{self, Button, Do, News};

/// How often the encoder is asked for what viewers need.
const PUMP: Duration = Duration::from_millis(15);
/// One request for a keyframe serves everyone who asked within this.
const KEYFRAME_EVERY: Duration = Duration::from_millis(300);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub port: u16,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// H.265 rather than H.264, if the phone can.
    pub hevc: bool,
    pub sound: bool,
    pub sound_kbps: u32,
    /// Apps by package name.
    pub filter: AudioFilter,
    /// Text viewers copy goes on this phone's clipboard.
    pub clipboard: bool,
    /// And files they copy can be saved here.
    pub files: bool,
    /// Ask the router to forward the port while sharing.
    pub upnp: bool,
    /// Viewers' touches wait until this long after your own.
    pub cooldown_ms: u64,
    /// And what they type.
    pub block_keyboard: bool,
}

impl Default for Config {
    fn default() -> Self {
        let filter = AudioFilter { mode: FilterMode::Exclude, apps: vec!["com.discord".into()] };
        Self { port: om_remote::DEFAULT_PORT, fps: 60, bitrate_kbps: 10_000, hevc: false, sound: true, sound_kbps: 128, filter, clipboard: true, files: true, upnp: true, cooldown_ms: 500, block_keyboard: false }
    }
}

impl Config {
    /// Android lets no app in the background see what's copied, so copies only
    /// come in.
    fn copies(&self) -> Policy {
        Policy { send: false, receive: self.clipboard, files: self.files && clip::can_save() }
    }

    fn arbiter(&self) -> ArbiterConfig {
        ArbiterConfig { cooldown: Duration::from_millis(self.cooldown_ms), block_keyboard: self.block_keyboard, ..Default::default() }
    }

    fn load(path: &Path) -> Self {
        std::fs::read_to_string(path).ok().and_then(|s| toml::from_str(&s).ok()).unwrap_or_default()
    }

    fn save(&self, path: &Path) -> Result<()> {
        let tmp = path.with_extension("new");
        std::fs::write(&tmp, toml::to_string_pretty(self)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Sharing {
    Off,
    /// Android is asking its user.
    Starting,
    On(u16),
    Failed(String),
}

/// What the encoder is producing.
struct Stream {
    id: u32,
    codec: Codec,
    width: u32,
    height: u32,
    color: ColorInfo,
    head: Vec<u8>,
    seq: AtomicU64,
    frames: broadcast::Sender<Arc<Packet>>,
}

impl Stream {
    fn map(&self) -> ScreenMap {
        let r = Rect { x: 0.0, y: 0.0, w: self.width as f64, h: self.height as f64 };
        ScreenMap { monitor: r, desktop: r }
    }
}

struct Server {
    endpoint: Endpoint,
    task: tokio::task::JoinHandle<()>,
    presence: tokio::task::JoinHandle<()>,
    forward: Option<PortForward>,
}

pub struct Host {
    pub door: Arc<Door>,
    /// Someone is using the phone itself, so viewers' touches wait.
    pub locked: watch::Receiver<bool>,
    /// Proves to viewers that they reached this phone.
    pub fingerprint: String,
    /// The router's part in letting others in.
    pub upnp: Arc<Mutex<UpnpStatus>>,
    /// Whether friends see it.
    pub presence: Arc<Mutex<PresenceStatus>>,
    login: watch::Receiver<Option<SavedAccount>>,
    tickets: Arc<Tickets>,
    config: watch::Sender<Config>,
    path: PathBuf,
    sharing: watch::Sender<Sharing>,
    identity: Identity,
    rt: tokio::runtime::Handle,
    server: Mutex<Option<Server>>,
    stream: watch::Sender<Option<Arc<Stream>>>,
    streams: std::sync::atomic::AtomicU32,
    force_keyframe: Arc<AtomicBool>,
    rate: Arc<RateLimits>,
    input: std_mpsc::Sender<InputCmd>,
    sound: broadcast::Sender<Arc<Vec<u8>>>,
    encoder: Mutex<(om_audio::codec::OpusEncoder, u32)>,
    /// One change to who's watching at a time.
    watchers: Mutex<()>,
    /// The app was last on screen then.
    seen: Mutex<Option<Instant>>,
    /// What the notification about whoever asks says now (empty: there's none).
    said: Mutex<String>,
    /// Files viewers copied, to save here; and the notification about them.
    pub transfers: Arc<Transfers>,
    said_files: Mutex<String>,
    changed: Box<dyn Fn() + Send + Sync>,
}

impl Host {
    pub fn new(dir: &Path, name: String, rt: tokio::runtime::Handle, login: watch::Receiver<Option<SavedAccount>>, changed: impl Fn() + Send + Sync + 'static) -> Result<Arc<Self>> {
        let identity = Identity::load_or_generate(dir, Identity::HOST).context("this phone's key for sharing")?;
        let path = dir.join("sharing.toml");
        let config = Config::load(&path);
        let (input, input_rx) = std_mpsc::channel();
        let (lock_tx, locked) = watch::channel(false);
        let encoder = om_audio::codec::OpusEncoder::new(config.sound_kbps as i32 * 1000)?;
        let rules = config.arbiter();
        std::thread::Builder::new().name("om-input".into()).spawn(move || {
            let mut hands = Hands::new(|d| {
                phone::call(d);
            });
            input_loop(rules, false, input_rx, lock_tx, move |ev, map| hands.event(ev, map));
        })?;
        let host = Arc::new_cyclic(|me: &std::sync::Weak<Self>| Self {
            door: Arc::new(Door::new(name, TrustStore::load(&dir.join("trusted.toml")))),
            locked,
            fingerprint: identity.fingerprint(),
            upnp: Arc::new(Mutex::new(UpnpStatus::Off)),
            presence: Arc::default(),
            login,
            tickets: Arc::default(),
            rate: Arc::new(RateLimits::new(config.bitrate_kbps)),
            config: watch::channel(config).0,
            path,
            sharing: watch::channel(Sharing::Off).0,
            identity,
            rt,
            server: Mutex::new(None),
            stream: watch::channel(None).0,
            streams: Default::default(),
            force_keyframe: Arc::default(),
            input,
            sound: broadcast::channel(64).0,
            encoder: Mutex::new((encoder, 0)),
            watchers: Mutex::new(()),
            seen: Mutex::new(None),
            said: Mutex::default(),
            transfers: Transfers::new(clip::DOWNLOADS, {
                let me = me.clone();
                move || {
                    if let Some(h) = me.upgrade() {
                        h.say_files();
                        (h.changed)();
                    }
                }
            }),
            said_files: Mutex::default(),
            changed: Box::new(changed),
        });
        let h = Arc::downgrade(&host);
        *host.door.on_approvals_changed.lock().unwrap() = Some(Box::new(move |_| {
            let Some(h) = h.upgrade() else { return };
            (h.changed)();
            // For as long as someone waits: the app can go from view meanwhile.
            h.rt.clone().spawn(async move {
                h.say_who_asks();
                while !h.door.pending_approvals().is_empty() {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    h.say_who_asks();
                }
            });
        }));
        let h = host.clone();
        phone::listen(Box::new(move |n| h.news(n)));
        Ok(host)
    }

    pub fn config(&self) -> Config {
        self.config.borrow().clone()
    }

    pub fn configure(&self, change: impl FnOnce(&mut Config)) {
        let mut c = self.config();
        change(&mut c);
        if c == *self.config.borrow() {
            return;
        }
        if let Err(e) = c.save(&self.path) {
            tracing::warn!("save {}: {e:#}", self.path.display());
        }
        self.rate.set_configured(c.bitrate_kbps);
        let old = self.config.send_replace(c.clone());
        if (c.cooldown_ms, c.block_keyboard) != (old.cooldown_ms, old.block_keyboard) {
            let _ = self.input.send(InputCmd::Config(c.arbiter()));
        }
        if c.sound_kbps != old.sound_kbps {
            if let Err(e) = self.encoder.lock().unwrap().0.set_bitrate(c.sound_kbps as i32 * 1000) {
                tracing::warn!("sound bitrate: {e:#}");
            }
        }
        self.update_sound();
    }

    pub fn sharing(&self) -> Sharing {
        self.sharing.borrow().clone()
    }

    fn set_sharing(&self, s: Sharing) {
        self.sharing.send_replace(s);
        (self.changed)();
    }

    /// Android asks its user first.
    pub fn start(&self) {
        if !matches!(self.sharing(), Sharing::On(_)) {
            self.set_sharing(Sharing::Starting);
            phone::call(Do::Start);
        }
    }

    pub fn stop(&self) {
        phone::call(Do::Stop);
    }

    /// The app is on screen, where whoever asks to connect is shown.
    pub fn on_screen(&self) {
        *self.seen.lock().unwrap() = Some(Instant::now());
        if !self.said_files.lock().unwrap().is_empty() {
            self.say_files();
        }
    }

    fn seen(&self) -> bool {
        self.seen.lock().unwrap().is_some_and(|t| t.elapsed() < Duration::from_secs(2))
    }

    fn say_files(&self) {
        let offered = self.transfers.list().into_iter().rev().find(|i| i.stage() == Stage::Offered);
        let what = offered.filter(|_| !self.seen()).map(|i| format!("{} copied {}", i.from, i.summary())).unwrap_or_default();
        let mut said = self.said_files.lock().unwrap();
        if *said != what {
            phone::call(Do::Files(&what));
            *said = what;
        }
    }

    fn say_who_asks(&self) {
        let seen = self.seen();
        let who = match self.door.pending_approvals().as_slice() {
            [] => String::new(),
            _ if seen => String::new(),
            [r] if r.pairing => format!("{} asks this phone to trust it", r.name),
            [r] => format!("{} wants to see this phone", r.name),
            all => format!("{} devices want to connect", all.len()),
        };
        let mut said = self.said.lock().unwrap();
        if *said != who {
            phone::call(Do::Asking(&who));
            *said = who;
        }
    }

    /// What Android says. On its threads, so nothing here may take long.
    fn news(self: &Arc<Self>, n: News) {
        match n {
            News::On => {
                let c = self.config();
                self.rate.set_configured(c.bitrate_kbps);
                phone::call(Do::Video { kbps: self.rate.effective(), fps: c.fps, hevc: c.hevc });
                match self.listen(c.port) {
                    Ok(port) => self.set_sharing(Sharing::On(port)),
                    Err(e) => {
                        self.set_sharing(Sharing::Failed(format!("{e:#}")));
                        phone::call(Do::Stop);
                    }
                }
            }
            News::Off => {
                self.close();
                // Why it failed stays until the next try.
                if !matches!(self.sharing(), Sharing::Failed(_)) {
                    self.set_sharing(Sharing::Off);
                }
            }
            News::Failed(why) => {
                self.close();
                self.set_sharing(Sharing::Failed(why));
                phone::call(Do::Stop);
            }
            News::Touched => {
                let _ = self.input.send(InputCmd::Host(HostActivity::Button));
            }
            News::Stream { width, height, hevc, bt709, full, head } => {
                let matrix = if bt709 { ColorMatrix::Bt709 } else { ColorMatrix::Bt601 };
                let id = self.streams.fetch_add(1, Ordering::Relaxed) + 1;
                let codec = if hevc { Codec::H265 } else { Codec::H264 };
                tracing::info!("stream {id}: {codec:?} {width}x{height}, {matrix:?}, full range {full}");
                let color = ColorInfo { matrix, full_range: full };
                let s = Stream { id, codec, width, height, color, head, seq: AtomicU64::new(0), frames: broadcast::channel(16).0 };
                self.stream.send_replace(Some(Arc::new(s)));
            }
            News::Frame { data, keyframe, age_us } => {
                let Some(s) = self.stream.borrow().clone() else { return };
                let mut out = Vec::with_capacity(data.len() + if keyframe { s.head.len() } else { 0 });
                if keyframe {
                    out.extend_from_slice(&s.head);
                    // Before it goes out: whoever asks from now on missed it.
                    self.force_keyframe.store(false, Ordering::Relaxed);
                }
                out.extend_from_slice(data);
                let header = FrameHeader {
                    stream_id: s.id,
                    seq: s.seq.fetch_add(1, Ordering::Relaxed),
                    capture_us: om_host::clock_us().saturating_sub(age_us),
                    keyframe,
                    width: s.width,
                    height: s.height,
                };
                let _ = s.frames.send(Arc::new(Packet { header, data: out }));
            }
            News::Sound(samples) => {
                if self.sound.receiver_count() == 0 {
                    return;
                }
                let pcm: Vec<f32> = samples.iter().map(|s| *s as f32 / 32768.0).collect();
                let (enc, seq) = &mut *self.encoder.lock().unwrap();
                match enc.encode(&pcm) {
                    Ok(pkt) => {
                        let _ = self.sound.send(Arc::new(om_proto::audio_datagram(*seq, pkt)));
                        *seq = seq.wrapping_add(1);
                    }
                    Err(e) => tracing::debug!("opus encode: {e}"),
                }
            }
        }
    }

    fn listen(self: &Arc<Self>, port: u16) -> Result<u16> {
        self.close();
        let _rt = self.rt.enter();
        let bind = SocketAddr::from(([0, 0, 0, 0], port));
        let (endpoint, nat) = om_net::server_endpoint(bind, &self.identity).with_context(|| format!("listen on port {port}"))?;
        let port = endpoint.local_addr()?.port();
        let (accept, host) = (endpoint.clone(), self.clone());
        let task = self.rt.spawn(async move {
            // Ends with the server.
            let mut pump = tokio::task::JoinSet::new();
            pump.spawn(host.clone().pump());
            while let Some(incoming) = accept.accept().await {
                let host = host.clone();
                tokio::spawn(async move {
                    let addr = incoming.remote_address();
                    match incoming.await {
                        Ok(conn) => {
                            if let Err(e) = host.viewer(conn).await {
                                tracing::info!("{addr} disconnected: {e:#}");
                            }
                        }
                        Err(e) => tracing::warn!("handshake with {addr} failed: {e}"),
                    }
                });
            }
        });
        tracing::info!("sharing on port {port}");
        let door = self.door.clone();
        let device = presence::Device {
            name: Box::new(move || door.host_name.lock().unwrap().clone()),
            fingerprint: self.fingerprint.clone(),
            lan: Box::new(om_host::local_ip),
            tickets: self.tickets.clone(),
        };
        let presence = presence::spawn(&self.rt, nat, port, device, self.login.clone(), self.upnp.clone(), self.presence.clone());
        let lan = om_host::local_ip().filter(|_| self.config().upnp);
        let forward = lan.map(|ip| PortForward::start(&self.rt, SocketAddr::new(ip, port), self.upnp.clone()));
        *self.server.lock().unwrap() = Some(Server { endpoint, task, presence, forward });
        Ok(port)
    }

    fn close(&self) {
        if let Some(s) = self.server.lock().unwrap().take() {
            s.endpoint.close(0u32.into(), b"host stopped sharing");
            s.task.abort();
            s.presence.abort();
            if let Some(f) = s.forward {
                f.stop(&self.rt);
            }
            *self.upnp.lock().unwrap() = UpnpStatus::Off;
            *self.presence.lock().unwrap() = PresenceStatus::Off;
            tracing::info!("sharing stopped");
        }
        self.stream.send_replace(None);
    }

    /// Pass on to the encoder what viewers and the settings ask of it.
    async fn pump(self: Arc<Self>) {
        let (mut asked, mut sent) = (None::<Instant>, None);
        loop {
            if self.door.clients.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
            tokio::time::sleep(PUMP).await;
            let want = { let c = self.config.borrow(); (self.rate.effective(), c.fps, c.hevc) };
            let key = asked.is_none_or(|t| t.elapsed() > KEYFRAME_EVERY) && self.force_keyframe.swap(false, Ordering::Relaxed);
            if key {
                asked = Some(Instant::now());
            }
            let new = sent != Some(want);
            if key || new {
                sent = Some(want);
                let _ = tokio::task::spawn_blocking(move || {
                    if new {
                        phone::call(Do::Video { kbps: want.0, fps: want.1, hevc: want.2 });
                    }
                    if key {
                        phone::call(Do::Keyframe);
                    }
                })
                .await;
            }
        }
    }

    /// Someone started or stopped watching.
    fn watchers_changed(&self) {
        {
            let _one = self.watchers.lock().unwrap();
            let n = self.door.clients.lock().unwrap().len();
            if n == 0 {
                // The next viewer gets a new one.
                self.stream.send_replace(None);
            }
            phone::call(Do::Watchers(n));
        }
        self.update_sound();
        (self.changed)();
    }

    fn update_sound(&self) {
        let c = self.config();
        let on = c.sound && !self.door.clients.lock().unwrap().is_empty();
        phone::call(Do::Sound { on, only: c.filter.mode == FilterMode::Include, apps: &c.filter.apps.join(",") });
    }

    /// One connection, from the handshake to the end.
    async fn viewer(self: Arc<Self>, conn: Connection) -> Result<()> {
        let Some(mut v) = self.door.meet(&conn, Arc::new(Orders(self.clone()))).await? else { return Ok(()) };
        let friend = match &v.auth {
            Auth::Direct => None,
            // It proves who they are: the identity server vouches for them.
            Auth::Ticket(ticket) => match self.tickets.take(ticket).await {
                Some(me) if self.tickets.is_me(&me) => Some(me),
                Some(friend) => {
                    v.name = format!("{friend} ({})", v.name);
                    Some(friend)
                }
                None => {
                    om_host::door::refuse(&conn, &mut v.send, "the introduction expired; try connecting again").await?;
                    bail!("came with a friend's ticket that's no good");
                }
            },
        };
        let own = friend.as_ref().is_some_and(|f| self.tickets.is_me(f));
        self.door.admit(&conn, &mut v, friend, own).await?;
        let Visitor { mut send, mut recv, name, guard: _guard, .. } = v;
        tracing::info!("'{name}' connected from {}", conn.remote_address());

        let (ctl, mut ctl_rx) = mpsc::unbounded_channel::<HostMsg>();
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move {
            while let Some(msg) = ctl_rx.recv().await {
                if om_net::write_msg(&mut send, &msg).await.is_err() {
                    break;
                }
            }
        });
        // On its own: a message partly read must never be given up on.
        let (msg_tx, mut msgs) = mpsc::unbounded_channel::<Result<ClientMsg>>();
        tasks.spawn(async move {
            while let Some(m) = om_net::read_msg::<ClientMsg>(&mut recv).await.transpose() {
                let stop = m.is_err();
                if msg_tx.send(m).is_err() || stop {
                    break;
                }
            }
        });

        let _ = ctl.send(HostMsg::Welcome { version: PROTOCOL_VERSION, host_name: self.door.host_name.lock().unwrap().clone(), kind: HostKind::Phone });
        let shape = om_host::arrow(1);
        let _ = ctl.send(HostMsg::CursorShape((*shape).clone()));
        let _ = ctl.send(HostMsg::Cursor { visible: true, shape: 1, x: 0.5, y: 0.5 });

        // Takes them off the list however this ends.
        let Seat { id, kick, mut allowed, .. } = self.door.seat(&name, conn.remote_address(), 0);
        let _leave = Leave(self.clone(), id);
        self.watchers_changed();

        let map = watch::channel(None::<ScreenMap>).0;
        tasks.spawn(pointer(self.input.clone(), conn.clone(), ctl.clone(), id, map.subscribe()));
        tasks.spawn(sound(self.sound.subscribe(), conn.clone()));

        let mut stream = self.stream.subscribe();
        let mut control = phone::control();
        let mut config = self.config.subscribe();
        let mut locked = self.locked.clone();
        for w in [&mut control, &mut locked] {
            w.mark_changed();
        }
        (stream.mark_changed(), config.mark_changed());
        let mut video: Option<om_host::door::AbortOnDrop> = None;
        let (mut said_sound, mut said_clip) = (None, None);
        loop {
            tokio::select! {
                m = msgs.recv() => {
                    let Some(msg) = m else { break };
                    // Nothing already queued counts once they've been cut off.
                    if conn.close_reason().is_some() {
                        break;
                    }
                    match msg? {
                        ClientMsg::Input { ev, pointer } => {
                            if let Some(map) = *map.borrow() {
                                let _ = self.input.send(InputCmd::Remote { client: id, ev, pointer, map });
                            }
                        }
                        ClientMsg::RequestKeyframe => self.force_keyframe.store(true, Ordering::Relaxed),
                        ClientMsg::Ping { nonce } => {
                            let _ = ctl.send(HostMsg::Pong { nonce, host_us: om_host::clock_us() });
                        }
                        ClientMsg::PhoneButton(b) => {
                            // The same right as clicking on them, and it waits its turn as a click does.
                            if allowed.borrow().mouse && !*self.locked.borrow() {
                                let b = match b {
                                    PhoneButton::Back => Button::Back,
                                    PhoneButton::Home => Button::Home,
                                    PhoneButton::Recents => Button::Recents,
                                    PhoneButton::Notifications => Button::Notifications,
                                };
                                tokio::task::spawn_blocking(move || phone::call(Do::Press(b)));
                            }
                        }
                        ClientMsg::Clipboard(offer) => {
                            let offer = self.config.borrow().copies().incoming(offer);
                            if let Some(offer) = offer {
                                let fetch = Arc::new(QuicFetch { conn: conn.clone(), rt: self.rt.clone() });
                                self.transfers.offer(id, &name, &offer, fetch.clone());
                                clip::put(offer, fetch);
                            }
                        }
                        // One screen, no Ctrl+Alt+Del; the rest isn't for viewers.
                        ClientMsg::SelectMonitor { .. } | ClientMsg::SecureAttention | ClientMsg::Hello { .. } | ClientMsg::Pair { .. }
                        | ClientMsg::Control | ClientMsg::Command(_) => {}
                    }
                }
                _ = stream.changed() => {
                    let Some(s) = stream.borrow_and_update().clone() else { continue };
                    let screen = MonitorDesc { index: 0, name: "Phone screen".into(), width: s.width, height: s.height, primary: true };
                    let _ = ctl.send(HostMsg::Monitors { list: vec![screen] });
                    let _ = ctl.send(HostMsg::Stream {
                        stream_id: s.id,
                        monitor: 0,
                        codec: s.codec,
                        color: s.color,
                        width: s.width,
                        height: s.height,
                        fps: self.config.borrow().fps,
                    });
                    map.send_replace(Some(s.map()));
                    drop(video.take()); // The old one first, so its limits go with it.
                    let task = spawn_video_forwarder(conn.clone(), s.frames.subscribe(), self.force_keyframe.clone(), self.rate.clone(), id);
                    video = Some(om_host::door::AbortOnDrop(task));
                }
                _ = control.changed() => {
                    let on = *control.borrow_and_update();
                    let _ = ctl.send(HostMsg::Access { system_keys: true, ctrl_alt_del: false, view_only: !on });
                }
                _ = config.changed() => {
                    let (sound, clip) = {
                        let c = config.borrow_and_update();
                        (c.sound, c.copies())
                    };
                    if said_sound.replace(sound) != Some(sound) {
                        let _ = ctl.send(HostMsg::Audio { enabled: sound });
                    }
                    if said_clip.replace(clip) != Some(clip) {
                        let _ = ctl.send(HostMsg::ClipboardAccess { to_viewer: clip.send, from_viewer: clip.receive, files: clip.files });
                    }
                }
                _ = locked.changed() => {
                    let _ = ctl.send(HostMsg::InputLock { locked: *locked.borrow_and_update() });
                }
                _ = allowed.changed() => {
                    let a: Allowed = *allowed.borrow_and_update();
                    let _ = self.input.send(InputCmd::Allow { client: id, allowed: a });
                    let _ = ctl.send(HostMsg::InputAccess { keyboard: a.keyboard, mouse: a.mouse });
                }
                _ = kick.notified() => {
                    tracing::info!("disconnecting '{name}' (host's choice)");
                    let _ = ctl.send(HostMsg::Bye { reason: "the host disconnected you".into() });
                    // Let the Bye reach them before the connection goes.
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    conn.close(0u32.into(), b"disconnected by the host");
                    break;
                }
            }
        }
        Ok(())
    }
}

struct Leave(Arc<Host>, u64);

impl Drop for Leave {
    fn drop(&mut self) {
        let (host, id) = (self.0.clone(), self.1);
        let _ = host.input.send(InputCmd::ClientGone(id));
        host.door.leave(id);
        host.transfers.owner_gone(id);
        let rt = host.rt.clone();
        rt.spawn_blocking(move || host.watchers_changed());
    }
}

/// The viewer's mouse updates to the input thread, and reports on how they're
/// arriving back.
async fn pointer(input: std_mpsc::Sender<InputCmd>, conn: Connection, ctl: mpsc::UnboundedSender<HostMsg>, client: u64, map: watch::Receiver<Option<ScreenMap>>) {
    let mut arrival = Arrival::default();
    while let Ok(d) = conn.read_datagram().await {
        let Some(p) = om_proto::parse_pointer_datagram(&d) else { continue };
        arrival.add(&p, om_host::clock_us());
        if let Some(map) = *map.borrow() {
            if input.send(InputCmd::Pointer { client, p, map }).is_err() {
                break;
            }
        }
        if let Some(report) = arrival.report(Instant::now()) {
            let _ = ctl.send(report);
        }
    }
}

async fn sound(mut rx: broadcast::Receiver<Arc<Vec<u8>>>, conn: Connection) {
    loop {
        match rx.recv().await {
            Ok(d) => {
                // A lost one is covered up by the viewer.
                let _ = conn.send_datagram(om_net::Bytes::copy_from_slice(&d));
            }
            Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

/// What trusted devices can do without watching: lock it. Android lets no app
/// put the phone to sleep, turn it off or blank its screen.
struct Orders(Arc<Host>);

impl Commands for Orders {
    fn status(&self, viewers: u32) -> HostStatus {
        let monitors = match &*self.0.stream.borrow() {
            Some(s) => (s.width, s.height),
            None => (0, 0),
        };
        HostStatus {
            kind: HostKind::Phone,
            host_name: self.0.door.host_name.lock().unwrap().clone(),
            monitors: vec![MonitorDesc { index: 0, name: "Phone screen".into(), width: monitors.0, height: monitors.1, primary: true }],
            viewers,
            can_sleep: false,
            can_turn_off: false,
            can_lock: *phone::control().borrow(),
            can_blank: false,
            display: None,
            wake: Vec::new(),
        }
    }

    fn check(&self, cmd: HostCommand) -> Result<()> {
        match cmd {
            HostCommand::Lock if *phone::control().borrow() => Ok(()),
            HostCommand::Lock => bail!("Its user hasn't let viewers control it."),
            _ => bail!("Phones can't do that from here."),
        }
    }

    fn run(&self, cmd: HostCommand) -> Result<()> {
        self.check(cmd)?;
        if phone::call(Do::Press(Button::Lock)).is_empty() {
            bail!("Android didn't lock the phone.");
        }
        Ok(())
    }
}
