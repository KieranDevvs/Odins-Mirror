//! Host: serves the screen, audio and input to connected viewers.
//!
//! [`HostService`] is created on first use and can start and stop sharing at
//! runtime (from the app window, or once for `host --headless`).
//! Threads: tokio runtime (network), one video thread per watched monitor,
//! input arbiter/injector, audio engine.

mod border;
mod congestion;
mod cursor;
mod test_input;
mod input;
pub mod power;
pub mod trust;
pub mod config;
pub mod presence;
pub mod upnp;
mod video;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use om_audio::CaptureControl;
use input::{input_loop, InputCmd};
pub use input::Allowed;
use om_input::{ArbiterConfig, ScreenMap};
use om_net::quinn::{Connection, Endpoint};
use om_proto::{Auth, ClientMsg, HostMsg, PROTOCOL_VERSION};
use om_video::{CaptureKind, EncoderKind, EncoderSettings};
use tokio::sync::{broadcast, mpsc, watch};

pub use config::HostConfig;
use config::VideoConfig;
use presence::PresenceStatus;
use upnp::{PortForward, UpnpStatus};

use crate::account::SavedAccount;
use video::{Packet, Pipeline, Pipelines};

pub struct ClientInfo {
    pub id: u64,
    pub name: String,
    pub addr: SocketAddr,
    pub monitor: usize,
    pub since: Instant,
    /// Wakes the session to disconnect this viewer (see `HostState::disconnect`).
    kick: Arc<tokio::sync::Notify>,
    /// What this viewer may control (see `HostState::allow`).
    allowed: watch::Sender<Allowed>,
}

impl ClientInfo {
    pub fn allowed(&self) -> Allowed {
        *self.allowed.borrow()
    }
}


pub struct HostState {
    pub fingerprint: String,
    pub host_name: String,
    pub config_path: PathBuf,
    pub config: watch::Sender<HostConfig>,
    pub clients: Mutex<Vec<ClientInfo>>,
    pub audio: Arc<CaptureControl>,
    /// Live Opus bitrate (kbit/s); the encoder picks up changes on its next frame.
    audio_bitrate: Arc<AtomicU32>,
    /// Set if audio capture can't run on this machine at all.
    pub audio_unavailable: Option<String>,
    pub host_monitor_ok: bool,
    pub lock: watch::Receiver<bool>,
    /// Replaced when sharing restarts with different video settings.
    pipelines: Mutex<Arc<Pipelines>>,
    audio_tx: broadcast::Sender<Arc<Vec<u8>>>,
    input: std_mpsc::Sender<InputCmd>,
    next_client: AtomicU64,
    /// Snapshot of running pipelines for the GUI (updated by the runtime).
    pub streams: Mutex<Vec<StreamInfo>>,
    /// One-time tickets for friends the identity server introduced: ticket -> (username, issued).
    pub tickets: Mutex<HashMap<String, (String, Instant)>>,
    /// Viewers waiting for an answer, oldest first.
    approvals: Mutex<Vec<Approval>>,
    next_approval: AtomicU64,
    /// Called when the approvals list changes, with `true` for a new request
    /// (the app wakes its window and flashes the taskbar).
    pub on_approvals_changed: Mutex<Option<Box<dyn Fn(bool) + Send + Sync>>>,
    /// This PC's clipboard, shared with viewers (None where unsupported).
    clipboard: Option<Arc<crate::clipboard::Clipboard>>,
    /// Files viewers copied, to save from the app.
    pub transfers: Arc<crate::transfers::Transfers>,
    /// The mouse pointer, for viewers to draw themselves (None where
    /// unsupported: it stays in the video then).
    cursor: Option<Arc<cursor::CursorWatch>>,
    /// Devices let in without asking, and allowed to send commands.
    pub trust: trust::TrustStore,
}

/// The clipboard policy for one viewer, from the host's side.
fn clip_policy(c: &config::ClipboardConfig) -> crate::clipboard::Policy {
    let (send, receive) = c.directions();
    crate::clipboard::Policy { send, receive, files: c.files }
}

fn clip_access_msg(p: crate::clipboard::Policy) -> HostMsg {
    HostMsg::ClipboardAccess { to_viewer: p.send, from_viewer: p.receive, files: p.files }
}

/// The Access settings in effect, for the input and video threads.
pub mod access {
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

    use super::config::AccessConfig;

    static FLAGS: AtomicU8 = AtomicU8::new(0b1111);
    static SECURE_ACTIVE: AtomicBool = AtomicBool::new(false);

    pub fn set(a: &AccessConfig) {
        let a = a.effective();
        let bits = a.system_keys as u8 | (a.admin_windows as u8) << 1 | (a.secure_desktop as u8) << 2 | (a.ctrl_alt_del as u8) << 3;
        FLAGS.store(bits, Ordering::Relaxed);
    }

    pub fn get() -> AccessConfig {
        let b = FLAGS.load(Ordering::Relaxed);
        AccessConfig { everything: false, system_keys: b & 1 != 0, admin_windows: b & 2 != 0, secure_desktop: b & 4 != 0, ctrl_alt_del: b & 8 != 0 }
    }

    /// The stream is showing the secure desktop (UAC prompt / lock screen),
    /// so input must go through the system helper to reach it.
    pub fn set_secure_active(on: bool) {
        SECURE_ACTIVE.store(on, Ordering::Relaxed);
    }

    pub fn secure_active() -> bool {
        SECURE_ACTIVE.load(Ordering::Relaxed)
    }
}

fn access_msg(a: &config::AccessConfig) -> HostMsg {
    let a = a.effective();
    HostMsg::Access { system_keys: a.system_keys, ctrl_alt_del: a.ctrl_alt_del }
}

/// How long a viewer waits for the host's answer before being turned away.
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(60);

/// A viewer asking to be let in, as shown to the person at this PC.
#[derive(Clone, Debug)]
pub struct ApprovalRequest {
    pub id: u64,
    /// Name the viewer gave (for friends: "username (machine)").
    pub name: String,
    /// Set when the identity server introduced them as a friend.
    pub friend: Option<String>,
    pub addr: SocketAddr,
    pub since: Instant,
    /// Asking to be trusted from now on, not to watch: only `HostState::trust`
    /// says yes to that.
    pub pairing: bool,
    /// The device's proven fingerprint (none from a device without a key,
    /// which can't be trusted).
    pub fingerprint: Option<String>,
    /// The same code is on the device's screen (see `om_net::pairing_code`).
    pub code: String,
}

struct Approval {
    req: ApprovalRequest,
    reply: tokio::sync::oneshot::Sender<bool>,
}

enum Verdict {
    Allowed,
    Denied,
    NoAnswer,
    /// Too many waiting already (or this address already has one waiting).
    Busy,
    GaveUp,
}

/// Most viewers waiting for an answer at once, so nobody can flood the prompt.
const MAX_WAITING: usize = 5;

impl HostState {
    /// Viewers currently waiting for an answer.
    pub fn pending_approvals(&self) -> Vec<ApprovalRequest> {
        self.approvals.lock().unwrap().iter().map(|a| a.req.clone()).collect()
    }

    /// Disconnect a viewer who is watching (they're told the host ended it).
    pub fn disconnect(&self, id: u64) {
        if let Some(c) = self.clients.lock().unwrap().iter().find(|c| c.id == id) {
            c.kick.notify_one();
        }
    }

    /// Give a watching viewer the keyboard and mouse, or take either away.
    pub fn allow(&self, id: u64, allowed: Allowed) {
        if let Some(c) = self.clients.lock().unwrap().iter().find(|c| c.id == id) {
            c.allowed.send_replace(allowed);
        }
    }

    /// Why trust can't be given right now, if it can't: a viewer with the
    /// keyboard or mouse could be the one clicking.
    pub fn trust_blocked(&self) -> Option<&'static str> {
        let someone = self.clients.lock().unwrap().iter().any(|c| c.allowed() != Allowed { keyboard: false, mouse: false });
        someone.then_some("Turn off viewers' Keyboard and Mouse first (This PC, Watching now), so only someone at this PC can say yes.")
    }

    /// Trust the device behind a waiting request from now on, and let it in.
    /// The only way a device becomes trusted.
    pub fn trust(&self, id: u64) -> Result<(), String> {
        if let Some(why) = self.trust_blocked() {
            return Err(why.into());
        }
        let req = self.approvals.lock().unwrap().iter().find(|a| a.req.id == id).map(|a| a.req.clone());
        let req = req.ok_or("They're no longer waiting.")?;
        let fp = req.fingerprint.ok_or("That device has no key to know it by.")?;
        self.trust.grant(&fp, &req.name).map_err(|e| format!("{e:#}"))?;
        self.finish(id, true);
        Ok(())
    }

    /// Let a waiting viewer in this once, or turn them away.
    pub fn answer(&self, id: u64, allow: bool) {
        let pairing = self.approvals.lock().unwrap().iter().any(|a| a.req.id == id && a.req.pairing);
        if allow && pairing {
            return; // That takes `trust`.
        }
        self.finish(id, allow);
    }

    fn finish(&self, id: u64, allow: bool) {
        let found = {
            let mut list = self.approvals.lock().unwrap();
            list.iter().position(|a| a.req.id == id).map(|i| list.remove(i))
        };
        if let Some(a) = found {
            tracing::info!("{} '{}'", if allow { "allowed" } else { "declined" }, a.req.name);
            let _ = a.reply.send(allow);
        }
        self.approvals_changed(false);
    }

    fn approvals_changed(&self, new: bool) {
        if let Some(f) = self.on_approvals_changed.lock().unwrap().as_ref() {
            f(new);
        }
    }

    async fn ask(&self, name: &str, friend: Option<String>, pairing: bool, conn: &Connection) -> Verdict {
        let addr = conn.remote_address();
        let Ok(code) = om_net::pairing_code(conn) else { return Verdict::GaveUp };
        let fingerprint = om_net::peer_fingerprint(conn);
        let id = self.next_approval.fetch_add(1, Ordering::Relaxed);
        let (reply, rx) = tokio::sync::oneshot::channel();
        let req = ApprovalRequest { id, name: name.to_string(), friend, addr, since: Instant::now(), pairing, fingerprint, code };
        {
            let mut list = self.approvals.lock().unwrap();
            if list.len() >= MAX_WAITING || list.iter().any(|a| a.req.addr.ip() == addr.ip()) {
                return Verdict::Busy;
            }
            list.push(Approval { req, reply });
        }
        self.approvals_changed(true);
        let verdict = tokio::select! {
            r = tokio::time::timeout(APPROVAL_TIMEOUT, rx) => match r {
                Ok(Ok(true)) => Verdict::Allowed,
                Ok(Ok(false)) => Verdict::Denied,
                _ => Verdict::NoAnswer,
            },
            _ = conn.closed() => Verdict::GaveUp,
        };
        self.approvals.lock().unwrap().retain(|a| a.req.id != id);
        self.approvals_changed(false);
        verdict
    }
}

#[derive(Clone)]
pub struct StreamInfo {
    pub monitor: usize,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub encoder: String,
    pub capture: String,
    pub viewers: usize,
}

impl HostState {
    fn pipelines(&self) -> Arc<Pipelines> {
        self.pipelines.lock().unwrap().clone()
    }

    fn audio_should_run(&self) -> bool {
        self.config.borrow().audio.enabled && !self.clients.lock().unwrap().is_empty()
    }

    fn update_audio_active(&self) {
        self.audio.active.store(self.audio_unavailable.is_none() && self.audio_should_run(), Ordering::Relaxed);
    }
}

/// Settings given on the command line, which win over the saved ones.
#[derive(Default, Clone)]
pub struct Overrides {
    pub bind: Option<SocketAddr>,
    pub video: Option<VideoConfig>,
}

#[derive(Clone, PartialEq)]
pub enum Sharing {
    Stopped,
    Listening(SocketAddr),
    Failed(String),
}

struct Server {
    endpoint: Endpoint,
    task: tokio::task::JoinHandle<()>,
}

pub struct HostService {
    pub state: Arc<HostState>,
    rt: tokio::runtime::Handle,
    identity: om_net::Identity,
    overrides: Overrides,
    server: Mutex<Option<Server>>,
    pub sharing: Mutex<Sharing>,
    /// Router port forward while sharing (UPnP).
    pub upnp_status: Arc<Mutex<UpnpStatus>>,
    upnp: Mutex<Option<PortForward>>,
    /// Identity server sign-in; while sharing, friends are told this PC is available.
    login: watch::Receiver<Option<SavedAccount>>,
    pub presence_status: Arc<Mutex<PresenceStatus>>,
    presence: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

fn encoder_settings(v: &VideoConfig) -> (CaptureKind, EncoderSettings) {
    let capture = v.capture.parse().unwrap_or(CaptureKind::Auto);
    let kind = v.encoder.parse().unwrap_or(EncoderKind::Auto);
    let codec = v.codec.parse::<crate::CodecArg>().map(|c| c.0).unwrap_or(om_proto::Codec::H264);
    (capture, EncoderSettings { kind, codec, bitrate_kbps: v.bitrate_kbps, fps: v.fps })
}

impl HostService {
    /// Set up capture, input and audio (but don't listen yet).
    pub fn new(
        rt: tokio::runtime::Handle,
        config: watch::Sender<HostConfig>,
        config_path: PathBuf,
        overrides: Overrides,
        login: watch::Receiver<Option<SavedAccount>>,
    ) -> Result<Arc<Self>> {
        let identity = om_net::Identity::load_or_generate(&crate::config_dir(), om_net::Identity::HOST)?;
        let cfg = config.borrow().clone();
        access::set(&cfg.access);
        let video_cfg = overrides.video.clone().unwrap_or_else(|| cfg.video.clone());
        let (capture, settings) = encoder_settings(&video_cfg);
        let pipelines = Pipelines::new(capture, settings)?;

        // ---- input
        let (input_tx, input_rx) = std_mpsc::channel();
        let (lock_tx, lock_rx) = watch::channel(false);
        let arb_cfg = arbiter_config(&cfg);
        let smooth = cfg.input.smooth_mouse;
        std::thread::Builder::new().name("om-input".into()).spawn(move || input_loop(arb_cfg, smooth, input_rx, lock_tx))?;
        let monitor_tx = input_tx.clone();
        let test = om_video::test_screen::enabled();
        let host_monitor = om_input::spawn_host_monitor(move |a| {
            // The real mouse has nothing to do with the test screen.
            if !test {
                let _ = monitor_tx.send(InputCmd::Host(a));
            }
        });
        if let Err(e) = &host_monitor {
            tracing::warn!("host input monitor unavailable, host-priority mouse is DISABLED: {e:#}");
        }

        // ---- audio
        let audio = CaptureControl::new(cfg.audio.filter.clone());
        let (audio_tx, _) = broadcast::channel::<Arc<Vec<u8>>>(64);
        let audio_bitrate = Arc::new(AtomicU32::new(cfg.audio.bitrate_kbps));
        let audio_unavailable = start_audio(&audio, audio_tx.clone(), audio_bitrate.clone()).err().map(|e| {
            tracing::warn!("audio disabled: {e:#}");
            format!("{e:#}")
        });

        let state = Arc::new(HostState {
            fingerprint: identity.fingerprint(),
            host_name: hostname(),
            config_path,
            config,
            clients: Mutex::new(Vec::new()),
            audio,
            audio_bitrate,
            audio_unavailable,
            host_monitor_ok: host_monitor.is_ok(),
            lock: lock_rx,
            pipelines: Mutex::new(pipelines),
            audio_tx,
            input: input_tx,
            next_client: AtomicU64::new(1),
            streams: Mutex::new(Vec::new()),
            tickets: Mutex::new(HashMap::new()),
            approvals: Mutex::new(Vec::new()),
            next_approval: AtomicU64::new(1),
            on_approvals_changed: Mutex::new(None),
            clipboard: crate::clipboard::Clipboard::start(),
            // The app window checks for offers twice a second anyway.
            transfers: crate::transfers::Transfers::new(|| {}),
            cursor: cursor::spawn(),
            trust: trust::TrustStore::load(&crate::config_dir().join("trusted.toml")),
        });

        rt.spawn(apply_config_changes(state.clone()));
        rt.spawn(cursor_in_video(state.clone()));
        // Settings given on the command line stay fixed.
        if overrides.video.is_none() {
            rt.spawn(apply_video_changes(state.clone(), video_cfg));
        }
        rt.spawn(refresh_stream_info(state.clone()));
        rt.spawn(show_sharing_border(state.clone(), border::spawn()));
        {
            let state = state.clone();
            rt.spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    if let Err(e) = state.pipelines().refresh().await {
                        tracing::debug!("monitor refresh: {e:#}");
                    }
                }
            });
        }
        Ok(Arc::new(Self {
            state,
            rt,
            identity,
            overrides,
            server: Mutex::new(None),
            sharing: Mutex::new(Sharing::Stopped),
            upnp_status: Arc::new(Mutex::new(UpnpStatus::Off)),
            upnp: Mutex::new(None),
            login,
            presence_status: Arc::default(),
            presence: Mutex::new(None),
        }))
    }

    pub fn is_sharing(&self) -> bool {
        self.server.lock().unwrap().is_some()
    }

    /// Start accepting viewers with the current settings.
    pub fn start(&self) -> Result<SocketAddr> {
        let r = self.start_inner();
        *self.sharing.lock().unwrap() = match &r {
            Ok(a) => Sharing::Listening(*a),
            Err(e) => Sharing::Failed(format!("{e:#}")),
        };
        r
    }

    fn start_inner(&self) -> Result<SocketAddr> {
        if let Some(s) = self.server.lock().unwrap().as_ref() {
            return Ok(s.endpoint.local_addr()?);
        }
        let cfg = self.state.config.borrow().clone();
        // Open the default monitor's pipeline once so encoder problems show now
        // rather than on first connect (it stops itself after a few idle seconds).
        let pipelines = self.state.pipelines();
        self.rt.block_on(pipelines.subscribe(pipelines.default_monitor())).context("start video")?;

        let bind = self.overrides.bind.unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], cfg.network.port)));
        let (endpoint, nat) = {
            let _guard = self.rt.enter();
            om_net::server_endpoint(bind, &self.identity).with_context(|| format!("listen on {bind}"))?
        };
        let local = endpoint.local_addr()?;
        let accept = endpoint.clone();
        let state = self.state.clone();
        let task = self.rt.spawn(async move {
            while let Some(incoming) = accept.accept().await {
                let state = state.clone();
                tokio::spawn(async move {
                    let addr = incoming.remote_address();
                    match incoming.await {
                        Ok(conn) => {
                            if let Err(e) = handle_client(conn, state).await {
                                tracing::info!("client {addr} disconnected: {e:#}");
                            }
                        }
                        Err(e) => tracing::warn!("handshake with {addr} failed: {e}"),
                    }
                });
            }
        });
        tracing::info!("sharing on {local}");
        // Friends find this PC through the identity server (if signed in).
        let presence = presence::spawn(
            &self.rt,
            nat,
            local.port(),
            self.state.clone(),
            self.login.clone(),
            self.upnp_status.clone(),
            self.presence_status.clone(),
        );
        *self.presence.lock().unwrap() = Some(presence);
        *self.server.lock().unwrap() = Some(Server { endpoint, task });

        // Ask the router to forward the port (runs in the background).
        if cfg.network.upnp && !local.ip().is_loopback() {
            match local_ip() {
                Some(lan) => {
                    let fwd = PortForward::start(&self.rt, SocketAddr::new(lan, local.port()), self.upnp_status.clone());
                    *self.upnp.lock().unwrap() = Some(fwd);
                }
                None => *self.upnp_status.lock().unwrap() = UpnpStatus::Unavailable("No network connection.".into()),
            }
        }
        Ok(local)
    }

    /// Stop sharing: disconnect every viewer and stop listening.
    pub fn stop(&self) {
        let _ = self.stop_inner();
    }

    /// Stop sharing and wait (up to `timeout`) for the router forward to be
    /// removed. For app exit and Ctrl+C, where background work would be cut off.
    pub fn stop_and_wait(&self, timeout: Duration) {
        if let Some(h) = self.stop_inner() {
            let _ = self.rt.block_on(tokio::time::timeout(timeout, h));
        }
    }

    fn stop_inner(&self) -> Option<tokio::task::JoinHandle<()>> {
        let removal = self.upnp.lock().unwrap().take().map(|f| f.stop(&self.rt));
        *self.upnp_status.lock().unwrap() = UpnpStatus::Off;
        if let Some(p) = self.presence.lock().unwrap().take() {
            p.abort();
        }
        *self.presence_status.lock().unwrap() = PresenceStatus::Off;
        if let Some(s) = self.server.lock().unwrap().take() {
            s.endpoint.close(0u32.into(), b"host stopped sharing");
            s.task.abort();
            tracing::info!("sharing stopped");
        }
        *self.sharing.lock().unwrap() = Sharing::Stopped;
        removal
    }

    /// Headless mode: run until Ctrl+C, then stop cleanly (removing the router forward).
    pub fn wait(&self) {
        let _ = self.rt.block_on(tokio::signal::ctrl_c());
        tracing::info!("Ctrl+C: stopping");
        self.stop_and_wait(Duration::from_secs(8));
    }
}

fn arbiter_config(cfg: &HostConfig) -> ArbiterConfig {
    ArbiterConfig {
        cooldown: Duration::from_millis(cfg.input.cooldown_ms),
        block_keyboard: cfg.input.block_keyboard,
        ..Default::default()
    }
}

/// Push GUI edits to the subsystems and persist them.
async fn apply_config_changes(state: Arc<HostState>) {
    let mut rx = state.config.subscribe();
    let mut last = rx.borrow().clone();
    while rx.changed().await.is_ok() {
        let cfg = rx.borrow_and_update().clone();
        if cfg.audio.filter != last.audio.filter {
            *state.audio.filter.write().unwrap() = cfg.audio.filter.clone();
        }
        if cfg.audio.bitrate_kbps != last.audio.bitrate_kbps {
            state.audio_bitrate.store(cfg.audio.bitrate_kbps, Ordering::Relaxed);
        }
        if cfg.input != last.input {
            let _ = state.input.send(InputCmd::Config(arbiter_config(&cfg)));
            let _ = state.input.send(InputCmd::Smooth(cfg.input.smooth_mouse));
        }
        if cfg.access != last.access {
            access::set(&cfg.access);
            tracing::info!("viewer access: {:?}", cfg.access.effective());
        }
        if cfg.audio.enabled != last.audio.enabled {
            for c in state.clients.lock().unwrap().iter() {
                tracing::debug!("audio {} for {}", if cfg.audio.enabled { "on" } else { "off" }, c.name);
            }
        }
        state.update_audio_active();
        let (to_save, path) = (cfg.clone(), state.config_path.clone());
        let _ = tokio::task::spawn_blocking(move || to_save.save(&path)).await.map(|r| {
            if let Err(e) = r {
                tracing::warn!("save settings: {e:#}");
            }
        });
        last = cfg;
    }
}

/// Video settings apply while people watch: bitrate at once, anything else
/// (frame rate, encoder, codec, capture) by restarting the streams, which
/// viewers follow without reconnecting. Waits for the settings to stop
/// changing first, so dragging the frame-rate slider restarts once.
async fn apply_video_changes(state: Arc<HostState>, mut applied: VideoConfig) {
    let mut rx = state.config.subscribe();
    while rx.changed().await.is_ok() {
        loop {
            let want = rx.borrow_and_update().video.clone();
            if want == applied {
                break;
            }
            let only_bitrate = VideoConfig { bitrate_kbps: want.bitrate_kbps, ..applied.clone() } == want;
            if !only_bitrate {
                match tokio::time::timeout(Duration::from_millis(700), rx.changed()).await {
                    Ok(Ok(())) => continue, // still changing
                    Ok(Err(_)) => return,
                    Err(_) => {}
                }
            }
            let (capture, settings) = encoder_settings(&want);
            state.pipelines().apply_settings(capture, settings).await;
            applied = want;
        }
    }
}

/// Keep a frame around each monitor someone is watching, when the sharing
/// border is turned on (none at all while nobody is).
async fn show_sharing_border(state: Arc<HostState>, frames: std_mpsc::Sender<border::Frames>) {
    let mut last: Option<border::Frames> = None;
    loop {
        let cfg = state.config.borrow().border.clone();
        let want: border::Frames = if cfg.enabled {
            let watched: std::collections::BTreeSet<usize> = state.clients.lock().unwrap().iter().map(|c| c.monitor).collect();
            let style = border::Style {
                rgb: cfg.rgb(),
                thickness: cfg.thickness.clamp(1, config::BorderConfig::MAX_THICKNESS),
                alpha: (cfg.opacity.clamp(10, 100) * 255 / 100) as u8,
            };
            let pipelines = state.pipelines();
            watched
                .into_iter()
                .filter_map(|i| pipelines.monitor_rect(i))
                .map(|(x, y, w, h)| (border::Area { x, y, w, h }, style))
                .collect()
        } else {
            Vec::new()
        };
        if last.as_ref() != Some(&want) {
            if frames.send(want.clone()).is_err() {
                return;
            }
            last = Some(want);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn refresh_stream_info(state: Arc<HostState>) {
    loop {
        let running = state.pipelines().running().await;
        let infos = running
            .iter()
            .map(|p| StreamInfo {
                monitor: p.monitor.index,
                name: p.monitor.name.clone(),
                width: p.monitor.width,
                height: p.monitor.height,
                encoder: p.encoder_name.clone(),
                capture: p.capture_name.clone(),
                viewers: p.frames.receiver_count(),
            })
            .collect();
        *state.streams.lock().unwrap() = infos;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

fn start_audio(ctl: &Arc<CaptureControl>, tx: broadcast::Sender<Arc<Vec<u8>>>, bitrate: Arc<AtomicU32>) -> Result<()> {
    let mut current = bitrate.load(Ordering::Relaxed);
    let mut enc = om_audio::codec::OpusEncoder::new(current as i32 * 1000)?;
    let mut seq = 0u32;
    om_audio::spawn_capture(
        ctl.clone(),
        Box::new(move |pcm| {
            if tx.receiver_count() == 0 {
                return;
            }
            let want = bitrate.load(Ordering::Relaxed);
            if want != current {
                match enc.set_bitrate(want as i32 * 1000) {
                    Ok(()) => tracing::info!("audio bitrate now {want} kbit/s"),
                    Err(e) => tracing::warn!("audio bitrate {want}: {e:#}"),
                }
                current = want;
            }
            match enc.encode(pcm) {
                Ok(pkt) => {
                    let _ = tx.send(Arc::new(om_proto::audio_datagram(seq, pkt)));
                    seq = seq.wrapping_add(1);
                }
                Err(e) => tracing::debug!("opus encode: {e}"),
            }
        }),
    )
}

// ---------------------------------------------------------------- clients

async fn handle_client(conn: Connection, state: Arc<HostState>) -> Result<()> {
    let (mut send, mut recv) = conn.accept_bi().await?;

    // Version handshake first, in a layout every version understands.
    let peer = tokio::time::timeout(Duration::from_secs(10), om_net::read_peer_version(&mut recv))
        .await
        .context("version handshake timeout")??;
    let Some(peer) = peer else {
        conn.close(om_net::CLOSE_INCOMPATIBLE.into(), b"incompatible Odin's Mirror version: update the app to connect");
        bail!("client from an older version without the version handshake");
    };
    let verdict = om_proto::check_client_version(&peer);
    om_net::send_handshake_reply(
        &mut send,
        &om_proto::HandshakeReply {
            host: om_proto::PeerVersion::ours(),
            accepted: verdict.is_ok(),
            reason: verdict.clone().err().unwrap_or_default(),
        },
    )
    .await?;
    if let Err(reason) = verdict {
        say_goodbye(&conn, &mut send).await;
        bail!("refused client {} (protocol {}): {reason}", peer.app_version, peer.protocol);
    }

    let hello: ClientMsg = tokio::time::timeout(Duration::from_secs(10), om_net::read_msg(&mut recv))
        .await
        .context("hello timeout")??
        .context("no hello")?;
    // Who this is, as far as trust goes: proven by the handshake.
    let device = om_net::peer_fingerprint(&conn);
    // Watching starts here, before trust is looked at, so a revocation can't
    // slip in between.
    let changes = state.trust.watch();
    let since = *changes.borrow();
    let _guard = AbortOnDrop(tokio::spawn(cut_when_revoked(conn.clone(), state.clone(), device.clone(), changes, since)));
    let (version, name, auth) = match hello {
        ClientMsg::Hello { version, name, auth } => (version, name, auth),
        ClientMsg::Pair { name } => return pair(conn, send, state, &name, device).await,
        ClientMsg::Control => return control(conn, send, recv, state, device).await,
        _ => bail!("expected Hello"),
    };
    if version != PROTOCOL_VERSION {
        om_net::write_msg(
            &mut send,
            &HostMsg::Bye { reason: format!("protocol {version} unsupported, need {PROTOCOL_VERSION}") },
        )
        .await?;
        say_goodbye(&conn, &mut send).await;
        bail!("client protocol mismatch");
    }
    // A friend's ticket proves who they are (the identity server vouches);
    // anyone else is just the name they typed.
    let mut name = clean_name(&name);
    let friend = match auth {
        Auth::Direct => None,
        Auth::Ticket(ticket) => match take_ticket(&state, &ticket).await {
            Some(friend) => {
                name = format!("{friend} ({name})");
                Some(friend)
            }
            None => {
                let reason = "the introduction expired; try connecting again";
                om_net::write_msg(&mut send, &HostMsg::Bye { reason: reason.into() }).await?;
                say_goodbye(&conn, &mut send).await;
                bail!("friend ticket refused from {}: {reason}", conn.remote_address());
            }
        },
    };

    // Nobody gets in without the person at this PC saying yes: now, or
    // earlier by trusting the device.
    if let Some(d) = state.trust.find(device.as_deref()) {
        // The name it was trusted by, not what it calls itself today.
        name = d.name;
        state.trust.seen(&d.fingerprint);
        tracing::info!("letting '{name}' in from {}: trusted", conn.remote_address());
    } else {
        wait_for_yes(&conn, &mut send, &state, &name, friend, false).await?;
    }

    let id = state.next_client.fetch_add(1, Ordering::Relaxed);
    tracing::info!("client '{name}' connected from {}", conn.remote_address());

    // All control writes go through one task.
    let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel::<HostMsg>();
    let writer = tokio::spawn(async move {
        while let Some(msg) = ctl_rx.recv().await {
            if om_net::write_msg(&mut send, &msg).await.is_err() {
                break;
            }
        }
    });
    let _ = ctl_tx.send(HostMsg::Welcome { version: PROTOCOL_VERSION, host_name: state.host_name.clone() });
    let _ = ctl_tx.send(HostMsg::Monitors { list: state.pipelines().descs() });
    let mut access_now = state.config.borrow().access.effective();
    let _ = ctl_tx.send(access_msg(&access_now));
    let (clip_tx, clip_policy_rx) = watch::channel(clip_policy(&state.config.borrow().clipboard));
    let _ = ctl_tx.send(clip_access_msg(*clip_tx.borrow()));
    let mut keys = om_input::shortcuts::SystemKeyFilter::default();

    let mut session = Session { id, conn: conn.clone(), ctl: ctl_tx.clone(), video: None, pipeline: None, map: watch::channel(None).0 };
    let initial = state.pipelines().default_monitor();
    let kick = Arc::new(tokio::sync::Notify::new());
    let (allowed_tx, mut allowed) = watch::channel(Allowed::default());
    state.clients.lock().unwrap().push(ClientInfo {
        id,
        name: name.clone(),
        addr: conn.remote_address(),
        monitor: initial,
        since: Instant::now(),
        kick: kick.clone(),
        allowed: allowed_tx,
    });
    state.update_audio_active();

    let result = async {
        session.switch(&state, initial, false).await?;
        let audio_task = spawn_audio_forwarder(&state, &conn, &ctl_tx);
        let lock_task = spawn_lock_forwarder(&state, &ctl_tx);
        let clip_tasks = state.clipboard.as_ref().map(|cb| spawn_clipboard(cb, &conn, &ctl_tx, clip_policy_rx.clone()));
        let pointer_task = spawn_pointer_reader(&state, &conn, &ctl_tx, id, session.map.subscribe());
        let cursor_task = state.cursor.clone().map(|c| spawn_cursor_forwarder(c, &ctl_tx, session.map.subscribe()));
        // Read control messages on their own task: a partially read message
        // must never be cancelled by the select! below.
        let (msg_tx, mut msgs) = mpsc::unbounded_channel::<Result<ClientMsg>>();
        let reader = tokio::spawn(async move {
            loop {
                let m = om_net::read_msg::<ClientMsg>(&mut recv).await;
                let stop = !matches!(m, Ok(Some(_)));
                let _ = match m {
                    Ok(Some(msg)) => msg_tx.send(Ok(msg)),
                    Ok(None) => break,
                    Err(e) => msg_tx.send(Err(e)),
                };
                if stop {
                    break;
                }
            }
        });
        let mut layout = state.pipelines().generation.subscribe();
        let mut settings = state.config.subscribe();
        let r = async {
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
                                // System shortcuts only if the host allows them
                                // (the viewer only sends them then, but check).
                                // (Never an ordered mouse event: later mouse
                                // updates would wait for it.)
                                if pointer.is_none() && !keys.allow(&ev, !access::get().system_keys) {
                                    continue;
                                }
                                if let Some(p) = &session.pipeline {
                                    let _ = state.input.send(InputCmd::Remote { client: id, ev, pointer, map: p.map });
                                }
                            }
                            ClientMsg::RequestKeyframe => {
                                if let Some(p) = &session.pipeline {
                                    p.force_keyframe.store(true, Ordering::Relaxed);
                                }
                            }
                            ClientMsg::Ping { nonce } => {
                                let _ = ctl_tx.send(HostMsg::Pong { nonce, host_us: video::clock_us() });
                            }
                            ClientMsg::SelectMonitor { index } => {
                                if let Err(e) = session.switch(&state, index as usize, false).await {
                                    tracing::warn!("client {name}: switch to monitor #{index} failed: {e:#}");
                                }
                            }
                            ClientMsg::SecureAttention => {
                                if !allowed.borrow().keyboard {
                                    tracing::info!("'{name}' asked for Ctrl+Alt+Del, but their keyboard is turned off");
                                } else if access::get().ctrl_alt_del {
                                    let who = name.clone();
                                    tokio::task::spawn_blocking(move || match crate::helper::ctrl_alt_del() {
                                        Ok(()) => tracing::info!("Ctrl+Alt+Del for '{who}'"),
                                        Err(e) => tracing::warn!("Ctrl+Alt+Del for '{who}': {e:#}"),
                                    });
                                } else {
                                    tracing::info!("'{name}' asked for Ctrl+Alt+Del, which is turned off");
                                }
                            }
                            ClientMsg::Clipboard(offer) => {
                                let policy = *clip_tx.borrow();
                                if let Some(offer) = policy.incoming(offer) {
                                    tracing::info!("clipboard: '{name}' copied something");
                                    let fetch: Arc<dyn crate::clipboard::Fetch> =
                                        Arc::new(crate::clipboard::QuicFetch { conn: conn.clone(), rt: tokio::runtime::Handle::current() });
                                    state.transfers.offer(id, &name, &offer, fetch.clone());
                                    if let Some(cb) = &state.clipboard {
                                        cb.set_remote(id, offer, fetch);
                                    }
                                }
                            }
                            ClientMsg::Hello { .. } | ClientMsg::Pair { .. } | ClientMsg::Control | ClientMsg::Command(_) => {}
                        }
                    }
                    changed = settings.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        let (now, clip_now) = {
                            let c = settings.borrow_and_update();
                            (c.access.effective(), clip_policy(&c.clipboard))
                        };
                        if now != access_now {
                            access_now = now;
                            let _ = ctl_tx.send(access_msg(&now));
                        }
                        if clip_now != *clip_tx.borrow() {
                            clip_tx.send_replace(clip_now);
                            let _ = ctl_tx.send(clip_access_msg(clip_now));
                        }
                    }
                    changed = allowed.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        let a = *allowed.borrow_and_update();
                        tracing::info!("'{name}': keyboard {}, mouse {}", if a.keyboard { "on" } else { "off" }, if a.mouse { "on" } else { "off" });
                        let _ = state.input.send(InputCmd::Allow { client: id, allowed: a });
                        let _ = ctl_tx.send(HostMsg::InputAccess { keyboard: a.keyboard, mouse: a.mouse });
                    }
                    _ = kick.notified() => {
                        tracing::info!("disconnecting '{name}' (host's choice)");
                        let _ = ctl_tx.send(HostMsg::Bye { reason: "the host disconnected you".into() });
                        // Let the Bye reach them before the connection goes.
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        conn.close(0u32.into(), b"disconnected by the host");
                        break;
                    }
                    changed = layout.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        layout.borrow_and_update();
                        // Same physical monitor if it's still there, else the primary.
                        let _ = ctl_tx.send(HostMsg::Monitors { list: state.pipelines().descs() });
                        let target = session
                            .pipeline
                            .as_ref()
                            .and_then(|p| state.pipelines().index_of(&p.monitor.name))
                            .unwrap_or_else(|| state.pipelines().default_monitor());
                        if let Err(e) = session.switch(&state, target, true).await {
                            tracing::warn!("client {name}: re-attach after monitor change failed: {e:#}");
                        }
                    }
                }
            }
            anyhow::Ok(())
        }
        .await;
        reader.abort();
        pointer_task.abort();
        if let Some(t) = cursor_task {
            t.abort();
        }
        audio_task.abort();
        lock_task.abort();
        for t in clip_tasks.into_iter().flatten() {
            t.abort();
        }
        r
    }
    .await;

    let _ = state.input.send(InputCmd::ClientGone(id));
    if let Some(v) = session.video.take() {
        v.abort();
    }
    writer.abort();
    if let Some(cb) = &state.clipboard {
        cb.clear_remote(id);
    }
    state.transfers.owner_gone(id);
    state.clients.lock().unwrap().retain(|c| c.id != id);
    state.update_audio_active();
    result
}

fn clean_name(name: &str) -> String {
    let n: String = name.chars().filter(|c| !c.is_control()).take(40).collect();
    if n.trim().is_empty() {
        "Unnamed device".into()
    } else {
        n.trim().to_string()
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Runs beside every connection: closes it the moment the host stops trusting
/// its device, whatever the connection is doing.
///
/// `since` was read before anyone looked at whether it's trusted, so however
/// late this gets to run, no revocation is missed.
async fn cut_when_revoked(
    conn: Connection,
    state: Arc<HostState>,
    device: Option<String>,
    mut changes: watch::Receiver<u64>,
    since: u64,
) {
    let Some(device) = device else { return };
    while changes.changed().await.is_ok() {
        if state.trust.revoked_since(&device, since) {
            tracing::warn!("cutting off {}: no longer trusted", conn.remote_address());
            conn.close(0u32.into(), om_proto::REVOKED.as_bytes());
            return;
        }
    }
}

/// Ask the person at this PC. `Ok` means yes; otherwise the device has been
/// told why not.
async fn wait_for_yes(
    conn: &Connection,
    send: &mut om_net::quinn::SendStream,
    state: &HostState,
    name: &str,
    friend: Option<String>,
    pairing: bool,
) -> Result<()> {
    om_net::write_msg(send, &HostMsg::AwaitingApproval).await?;
    let what = if pairing { "trust" } else { "let in" };
    tracing::info!("asking whether to {what} '{name}' from {}", conn.remote_address());
    let reason = match state.ask(name, friend, pairing, conn).await {
        Verdict::Allowed => return Ok(()),
        Verdict::Denied => "the host declined",
        Verdict::NoAnswer => "the host didn't answer",
        Verdict::Busy => "the host already has people waiting; try again in a minute",
        Verdict::GaveUp => bail!("'{name}' gave up waiting"),
    };
    refuse(conn, send, reason).await?;
    bail!("'{name}' refused: {reason}");
}

async fn refuse(conn: &Connection, send: &mut om_net::quinn::SendStream, reason: &str) -> Result<()> {
    om_net::write_msg(send, &HostMsg::Bye { reason: reason.into() }).await?;
    say_goodbye(conn, send).await;
    Ok(())
}

/// A device asking to be trusted (`ClientMsg::Pair`).
async fn pair(
    conn: Connection,
    mut send: om_net::quinn::SendStream,
    state: Arc<HostState>,
    name: &str,
    device: Option<String>,
) -> Result<()> {
    if device.is_none() {
        refuse(&conn, &mut send, "this device has no key; update the app").await?;
        bail!("pairing without a certificate");
    }
    // Asking again changes nothing for a device that's trusted already.
    if state.trust.find(device.as_deref()).is_none() {
        wait_for_yes(&conn, &mut send, &state, &clean_name(name), None, true).await?;
        // The yes is what's on the list, not the answer to the question.
        if state.trust.find(device.as_deref()).is_none() {
            refuse(&conn, &mut send, "the host declined").await?;
            bail!("not trusted after all");
        }
    }
    om_net::write_msg(&mut send, &HostMsg::Trusted { host_name: state.host_name.clone() }).await?;
    say_goodbye(&conn, &mut send).await;
    Ok(())
}

/// Commands from a trusted device that isn't watching (`ClientMsg::Control`).
async fn control(
    conn: Connection,
    mut send: om_net::quinn::SendStream,
    mut recv: om_net::quinn::RecvStream,
    state: Arc<HostState>,
    device: Option<String>,
) -> Result<()> {
    use om_proto::NOT_TRUSTED;
    let Some(d) = state.trust.find(device.as_deref()) else {
        refuse(&conn, &mut send, NOT_TRUSTED).await?;
        bail!("commands refused: not a trusted device");
    };
    state.trust.seen(&d.fingerprint);
    let status = {
        let (monitors, viewers) = (state.pipelines().descs(), state.clients.lock().unwrap().len() as u32);
        let host_name = state.host_name.clone();
        tokio::task::spawn_blocking(move || om_proto::HostStatus {
            host_name,
            monitors,
            viewers,
            can_sleep: power::can_sleep(),
            display: power::display_mode(),
            wake: power::wake_addresses(),
        })
        .await?
    };
    om_net::write_msg(&mut send, &HostMsg::Status(status)).await?;
    while let Some(msg) = om_net::read_msg::<ClientMsg>(&mut recv).await? {
        let ClientMsg::Command(cmd) = msg else { bail!("expected a command") };
        // Again for every command: it may have been revoked since.
        let trusted = || state.trust.find(device.as_deref()).is_some();
        if !trusted() {
            refuse(&conn, &mut send, NOT_TRUSTED).await?;
            bail!("command refused: no longer trusted");
        }
        tracing::warn!("'{}' ({}): {cmd:?}", d.name, conn.remote_address());
        use om_proto::HostCommand as C;
        let leaving = matches!(cmd, C::Sleep | C::Shutdown { .. } | C::Restart { .. });
        let ready = power::check(cmd).map_err(|e| format!("{e:#}"));
        if leaving {
            // Answer while there's still a network to answer on.
            let go = ready.is_ok();
            om_net::write_msg(&mut send, &HostMsg::CommandResult(ready)).await?;
            if !go {
                continue;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            if !trusted() {
                bail!("command dropped: no longer trusted");
            }
        }
        let r = tokio::task::spawn_blocking(move || power::run(cmd)).await?.map_err(|e| format!("{e:#}"));
        if let Err(e) = &r {
            tracing::warn!("{cmd:?}: {e}");
        }
        if !leaving {
            om_net::write_msg(&mut send, &HostMsg::CommandResult(r)).await?;
        }
    }
    Ok(())
}

/// Let a refused viewer actually receive its Bye before the connection is
/// dropped (otherwise it only sees "connection lost").
async fn say_goodbye(conn: &Connection, send: &mut om_net::quinn::SendStream) {
    send.finish().ok();
    let _ = tokio::time::timeout(Duration::from_secs(3), conn.closed()).await;
}

struct Session {
    id: u64,
    conn: Connection,
    ctl: mpsc::UnboundedSender<HostMsg>,
    video: Option<tokio::task::JoinHandle<()>>,
    pipeline: Option<Arc<Pipeline>>,
    /// Where the monitor this viewer watches is, for its mouse updates.
    map: watch::Sender<Option<ScreenMap>>,
}

impl Session {
    /// Point this client at another monitor's pipeline. orce re-attaches even
    /// to the same index (after a layout change the old pipeline was retired).
    async fn switch(&mut self, state: &Arc<HostState>, index: usize, force: bool) -> Result<()> {
        if !force && self.pipeline.as_ref().is_some_and(|p| p.monitor.index == index) {
            return Ok(());
        }
        let (p, rx) = state.pipelines().subscribe(index).await?;
        if let Some(old) = self.video.take() {
            old.abort();
        }
        let _ = self.ctl.send(HostMsg::Stream {
            stream_id: p.stream_id,
            monitor: index as u32,
            codec: p.codec,
            color: p.color,
            width: p.monitor.width,
            height: p.monitor.height,
            fps: p.fps,
        });
        self.video = Some(spawn_video_forwarder(self.conn.clone(), rx, p.clone(), self.id));
        self.map.send_replace(Some(p.map));
        self.pipeline = Some(p);
        if let Some(c) = state.clients.lock().unwrap().iter_mut().find(|c| c.id == self.id) {
            c.monitor = index;
        }
        Ok(())
    }
}

/// Send repair data with video frames (see `om_net::fec`).
/// `ODINS_MIRROR_NO_FEC=1` turns it off, to compare.
fn repair_data() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("ODINS_MIRROR_NO_FEC").is_none();
        if !on {
            tracing::info!("video repair data is off (ODINS_MIRROR_NO_FEC)");
        }
        on
    })
}

/// Send one viewer the frames of `p`, never letting them fall more than about
/// a round trip behind (see `congestion`).
fn spawn_video_forwarder(
    conn: Connection,
    mut frames: broadcast::Receiver<Arc<Packet>>,
    p: Arc<Pipeline>,
    viewer: u64,
) -> tokio::task::JoinHandle<()> {
    p.force_keyframe.store(true, Ordering::Relaxed);
    tokio::spawn(async move {
        // This viewer's ceiling stops counting when the forwarder ends (or is aborted).
        struct Release(Arc<video::RateLimits>, u64);
        impl Drop for Release {
            fn drop(&mut self) {
                self.0.remove(self.1);
            }
        }
        let _release = Release(p.rate.clone(), viewer);
        let flight = Arc::new(congestion::InFlight::default());
        let mut rc = congestion::RateControl::new(p.rate.configured(), Instant::now());
        let mut need_key = true;
        let mut skipping = false;
        loop {
            match frames.recv().await {
                Ok(pkt) => {
                    let now = Instant::now();
                    let configured = p.rate.configured();
                    if configured != rc.max {
                        rc.set_max(configured);
                        p.rate.set(viewer, rc.limit);
                    }
                    let overdue = flight.overdue(now, conn.rtt(), rc.limit);
                    if overdue > congestion::SLACK {
                        // Data is queueing: adding more would only add delay.
                        // Skip, and restart from a keyframe once it's drained.
                        if !skipping {
                            tracing::debug!(
                                "viewer {viewer}: frames {} ms overdue (normal ack {} ms, rtt {} ms, {} unacknowledged, delivered {} kbps); skipping",
                                overdue.as_millis(),
                                flight.baseline().unwrap_or_default().as_millis(),
                                conn.rtt().as_millis(),
                                flight.pending_count(),
                                flight.delivered_kbps(now)
                            );
                            skipping = true;
                        }
                        need_key = true;
                        if let Some(kbps) = rc.congested(now) {
                            tracing::info!("viewer {viewer}: connection can't keep up; bitrate ceiling {kbps} kbps");
                            p.rate.set(viewer, kbps);
                        }
                        continue;
                    }
                    skipping = false;
                    if need_key && !pkt.header.keyframe {
                        p.force_keyframe.store(true, Ordering::Relaxed);
                        continue;
                    }
                    need_key = false;
                    match om_net::send_frame(&conn, &pkt.header, &pkt.data, repair_data()).await {
                        Ok(stream) => flight.track(stream, pkt.header.seq, pkt.data.len()),
                        Err(e) => {
                            tracing::debug!("send frame: {e}");
                            break;
                        }
                    }
                    if let Some(kbps) = rc.keeping_up(now) {
                        tracing::info!("viewer {viewer}: connection keeping up; bitrate ceiling {kbps} kbps");
                        p.rate.set(viewer, kbps);
                    }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    tracing::debug!("client lagged by {n} frames; waiting for keyframe");
                    need_key = true;
                    p.force_keyframe.store(true, Ordering::Relaxed);
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

fn spawn_audio_forwarder(
    state: &Arc<HostState>,
    conn: &Connection,
    ctl: &mpsc::UnboundedSender<HostMsg>,
) -> tokio::task::JoinHandle<()> {
    let mut cfg = state.config.subscribe();
    let mut rx = state.audio_tx.subscribe();
    let (conn, ctl) = (conn.clone(), ctl.clone());
    let available = state.audio_unavailable.is_none() && conn.max_datagram_size().is_some();
    tokio::spawn(async move {
        let mut enabled = available && cfg.borrow_and_update().audio.enabled;
        let _ = ctl.send(HostMsg::Audio { enabled });
        loop {
            tokio::select! {
                pkt = rx.recv() => match pkt {
                    Ok(d) if enabled => {
                        // Dropped datagrams are fine; Opus PLC covers the gap.
                        let _ = conn.send_datagram(om_net::Bytes::copy_from_slice(&d));
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                r = cfg.changed() => {
                    if r.is_err() { break; }
                    let now = available && cfg.borrow_and_update().audio.enabled;
                    if now != enabled {
                        enabled = now;
                        let _ = ctl.send(HostMsg::Audio { enabled });
                    }
                }
            }
        }
    })
}

/// Clipboard for one viewer: answer its fetches, and send it each new copy
/// made here, as far as the policy allows. (Not what was copied before it
/// connected: connecting shouldn't replace anyone's clipboard.)
fn spawn_clipboard(
    cb: &Arc<crate::clipboard::Clipboard>,
    conn: &Connection,
    ctl: &mpsc::UnboundedSender<HostMsg>,
    policy: watch::Receiver<crate::clipboard::Policy>,
) -> [tokio::task::JoinHandle<()>; 2] {
    let serve = tokio::spawn(crate::clipboard::serve(conn.clone(), cb.local.clone(), policy.clone()));
    let (mut local, ctl) = (cb.local.clone(), ctl.clone());
    local.borrow_and_update();
    let forward = tokio::spawn(async move {
        while local.changed().await.is_ok() {
            let offer = local.borrow_and_update().as_ref().and_then(|l| policy.borrow().outgoing(&l.offer));
            if let Some(offer) = offer {
                if ctl.send(HostMsg::Clipboard(offer)).is_err() {
                    break;
                }
            }
        }
    });
    [serve, forward]
}

/// The viewer's mouse updates (datagrams) to the input thread, and reports
/// on how they're arriving back to the viewer.
fn spawn_pointer_reader(
    state: &Arc<HostState>,
    conn: &Connection,
    ctl: &mpsc::UnboundedSender<HostMsg>,
    client: u64,
    map: watch::Receiver<Option<ScreenMap>>,
) -> tokio::task::JoinHandle<()> {
    let (input, conn, ctl) = (state.input.clone(), conn.clone(), ctl.clone());
    tokio::spawn(async move {
        let mut arrival = input::Arrival::default();
        while let Ok(d) = conn.read_datagram().await {
            let Some(p) = om_proto::parse_pointer_datagram(&d) else { continue };
            arrival.add(&p, video::clock_us());
            if let Some(map) = *map.borrow() {
                if input.send(InputCmd::Pointer { client, p, map }).is_err() {
                    break;
                }
            }
            if let Some(report) = arrival.report(Instant::now()) {
                let _ = ctl.send(report);
            }
        }
    })
}

/// Viewers draw the host's pointer themselves, so the video leaves it out,
/// except while the host's own user has the mouse: then it's drawn in, so
/// viewers can watch them.
async fn cursor_in_video(state: Arc<HostState>) {
    let mut lock = state.lock.clone();
    loop {
        let on = state.cursor.is_none() || *lock.borrow_and_update();
        om_video::set_cursor_in_video(on);
        if lock.changed().await.is_err() {
            return;
        }
    }
}

/// Tell one viewer about the host's pointer: its image (each once), whether
/// it's shown, and where it is relative to the monitor they watch. Position
/// changes alone go at most every 50 ms; the viewer only needs them when it
/// leaves game mode.
fn spawn_cursor_forwarder(
    cursor: Arc<cursor::CursorWatch>,
    ctl: &mpsc::UnboundedSender<HostMsg>,
    map: watch::Receiver<Option<ScreenMap>>,
) -> tokio::task::JoinHandle<()> {
    let ctl = ctl.clone();
    tokio::spawn(async move {
        let mut now = cursor.now.clone();
        let mut sent_shapes = std::collections::HashSet::new();
        let mut last: Option<(cursor::CursorNow, Instant)> = None;
        loop {
            let c = *now.borrow_and_update();
            let Some(m) = *map.borrow() else {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            };
            let only_moved = last.is_some_and(|(l, _)| l.visible == c.visible && l.shape == c.shape);
            if let Some((_, at)) = last.filter(|_| only_moved) {
                let wait = Duration::from_millis(50).saturating_sub(at.elapsed());
                if !wait.is_zero() {
                    tokio::time::sleep(wait).await;
                    continue; // look again: it may have moved on
                }
            }
            if last.is_none_or(|(l, _)| l != c) {
                if c.shape != 0 && sent_shapes.insert(c.shape) {
                    if let Some(s) = cursor.shape(c.shape) {
                        if ctl.send(HostMsg::CursorShape((*s).clone())).is_err() {
                            return;
                        }
                    }
                }
                let (x, y) = ((c.x as f64 - m.monitor.x) / m.monitor.w.max(1.0), (c.y as f64 - m.monitor.y) / m.monitor.h.max(1.0));
                if ctl.send(HostMsg::Cursor { visible: c.visible, shape: c.shape, x: x as f32, y: y as f32 }).is_err() {
                    return;
                }
                last = Some((c, Instant::now()));
            }
            if now.changed().await.is_err() {
                return;
            }
        }
    })
}

fn spawn_lock_forwarder(state: &Arc<HostState>, ctl: &mpsc::UnboundedSender<HostMsg>) -> tokio::task::JoinHandle<()> {
    let mut lock = state.lock.clone();
    let ctl = ctl.clone();
    tokio::spawn(async move {
        let _ = ctl.send(HostMsg::InputLock { locked: *lock.borrow_and_update() });
        while lock.changed().await.is_ok() {
            let locked = *lock.borrow_and_update();
            if ctl.send(HostMsg::InputLock { locked }).is_err() {
                break;
            }
        }
    })
}

// ---------------------------------------------------------------- misc

/// This machine's LAN address (the one used for outbound traffic). No packets
/// are sent: connecting a UDP socket only picks a route.
pub fn local_ip() -> Option<std::net::IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    s.local_addr().ok().map(|a| a.ip())
}

/// Use up a friend's ticket. The viewer can arrive a moment before the
/// server's notice about it, so wait briefly for unknown tickets.
async fn take_ticket(state: &HostState, ticket: &str) -> Option<String> {
    for _ in 0..15 {
        let found = state.tickets.lock().unwrap().remove(ticket);
        if let Some((user, at)) = found {
            return (at.elapsed() < presence::TICKET_TTL).then_some(user);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    None
}

pub fn hostname() -> String {
    std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "host".into())
}