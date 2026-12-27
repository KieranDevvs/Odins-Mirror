//! Viewer: network task (tokio thread), decoder thread, audio thread, and the
//! window (main thread: winit + wgpu, egui overlay on Ctrl+Alt+O).

mod held;
mod syskeys;
mod overlay;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc as std_mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use om_audio::playback::PlayerControls;
use om_proto::{Auth, ClientMsg, Codec, ColorInfo, HostKind, HostMsg, InputEvent, MonitorDesc, MouseButton, PROTOCOL_VERSION};
use om_remote::media::{self, HostClock, Pacer};
use om_remote::pointer::PointerOut;
use om_video::DecodedFrame;
use tokio::sync::mpsc;
use om_remote::fleet::{Ask, Fleet, Live, Target};
use om_remote::remember::Memory;
use winit::application::ApplicationHandler;
use winit::event::{DeviceEvent, DeviceId, ElementState, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::window::{CursorGrabMode, Window, WindowId};

use crate::ConnectArgs;

enum UiEvent {
    /// The host's user is deciding whether to let us in.
    /// Waiting for a yes; the pairing code to show meanwhile.
    Waiting(String),
    Connected { host_name: String, fingerprint: String, phone: bool },
    /// The overlay has something new to show (news about the computer itself,
    /// or a script's command).
    Overlay,
    Monitors(Vec<MonitorDesc>),
    Stream { monitor: u32, codec: Codec, width: u32, height: u32, fps: u32 },
    Audio(bool),
    Frame,
    Lock(bool),
    /// What the host lets us control: (keyboard, mouse).
    InputAccess(bool, bool),
    /// How our mouse is reaching the host.
    InputStats { delay_us: u32, stalls: u32, worst_stall_ms: u32 },
    /// The host's pointer image, and its state.
    CursorShape(om_proto::CursorShape),
    Cursor(HostCursor),
    /// What the host lets us do beyond ordinary input.
    Access { system_keys: bool, ctrl_alt_del: bool, view_only: bool },
    /// Files offered by the host changed (or are being saved).
    Transfers,
    Closed(String),
}

/// The host's pointer (see `HostMsg::Cursor`).
#[derive(Debug, Clone, Copy, PartialEq)]
struct HostCursor {
    visible: bool,
    shape: u64,
    /// Normalised to the stream; may be outside 0..1 (another monitor).
    x: f32,
    y: f32,
}

enum DecodeMsg {
    Stream { stream_id: u32, codec: Codec, color: ColorInfo },
    Frame { stream_id: u32, capture_us: u64, data: Vec<u8> },
}

/// Latest decoded frame; the UI always shows the newest and drops the rest.
type FrameSlot = Arc<Mutex<FrameQueue>>;

/// Decoded frames waiting to be shown, with their capture time.
#[derive(Default)]
struct FrameQueue {
    frames: std::collections::VecDeque<(DecodedFrame, u64)>,
    /// Smooth pacing (see `Pacer`): keep a couple of frames instead of only
    /// the newest.
    pacing: bool,
}

impl FrameQueue {
    /// Frames kept while pacing: the one due next plus one in hand.
    const PACED: usize = 3;

    /// Add a decoded frame; returns frames that will never be shown.
    fn push(&mut self, f: DecodedFrame, capture_us: u64) -> Vec<DecodedFrame> {
        self.frames.push_back((f, capture_us));
        let keep = if self.pacing { Self::PACED } else { 1 };
        let mut dropped = Vec::new();
        while self.frames.len() > keep {
            dropped.push(self.frames.pop_front().unwrap().0);
        }
        dropped
    }
}

/// Times a lost graphics device was replaced. The window gets a new one first,
/// then the decoder starts afresh too. Until the decoder has caught up, its
/// pictures are in the old one's textures, which the window can't show.
#[derive(Default)]
struct Revivals {
    window: AtomicU64,
    decoder: AtomicU64,
}

impl Revivals {
    fn window_did(&self) {
        self.window.fetch_add(1, Ordering::Release);
    }

    /// For the decoder: the window's count, if it's ahead.
    fn behind(&self) -> Option<u64> {
        let now = self.window.load(Ordering::Acquire);
        (now != self.decoder.load(Ordering::Relaxed)).then_some(now)
    }

    /// The decoder is new as of `count`, and nothing from before is waiting.
    fn decoder_did(&self, count: u64) {
        self.decoder.store(count, Ordering::Release);
    }

    fn caught_up(&self) -> bool {
        self.decoder.load(Ordering::Acquire) == self.window.load(Ordering::Relaxed)
    }
}

/// Displayed frames going back to the decoder for their buffers to be reused.
type Recycled = Arc<Mutex<Vec<DecodedFrame>>>;

#[derive(Default)]
struct Stats {
    decoded: AtomicU64,
    bytes: AtomicU64,
    clock: HostClock,
    /// Capture-to-display latency and decode time, summed since the last report.
    latency_sum_us: AtomicU64,
    latency_n: AtomicU64,
    decode_sum_us: AtomicU64,
    /// Last 5 s average capture-to-display latency, for the overlay (0 = unknown).
    latency_avg_us: AtomicU64,
    /// Frames rebuilt from repair data instead of waiting for lost packets,
    /// and frames held up on the way (see `media::Hitches`), since the start; and
    /// both over the last 5 s, for the overlay.
    repaired: AtomicU64,
    hitches: AtomicU64,
    repaired_5s: AtomicU64,
    hitches_5s: AtomicU64,
}

pub fn run(args: ConnectArgs) -> Result<()> {
    let show_overlay = args.show_overlay;
    let (allow_tearing, smooth_video) = (args.allow_tearing, args.smooth_video);
    let send_system_keys = !args.keep_system_keys;
    let status_pipe = args.status_pipe;
    let remember = !args.no_remember;
    let event_loop = EventLoop::<UiEvent>::with_user_event().build()?;
    let proxy = event_loop.create_proxy();
    let slot: FrameSlot = Arc::new(Mutex::new(FrameQueue { pacing: args.smooth_video, ..Default::default() }));
    let recycled: Recycled = Arc::default();
    // Set once the renderer can show frames straight from the decoder's GPU
    // textures; cleared if that ever fails.
    let gpu_frames = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let revived = Arc::new(Revivals::default());
    let stats = Arc::new(Stats::default());
    let audio_ctl: Arc<Mutex<Option<PlayerControls>>> = Arc::default();
    let (net_tx, net_rx) = mpsc::unbounded_channel::<ClientMsg>();
    let transfers = {
        let proxy = proxy.clone();
        om_clip::transfers::Transfers::new(om_clip::transfers::DOWNLOADS, move || {
            let _ = proxy.send_event(UiEvent::Transfers);
        })
    };
    let keys = held::Keys::new(net_tx.clone());
    if send_system_keys {
        syskeys::start(keys.clone());
    }
    // Mouse updates are stamped with the host's clock (once the pings have
    // lined the clocks up), so the host can tell how long they took.
    let pointer = {
        let stats = stats.clone();
        PointerOut::new(move || stats.clock.now_us().unwrap_or(0))
    };
    // Game mode's relative mouse: straight from the device on a thread of
    // its own where we can (never waiting on the window drawing a frame).
    let relative = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let raw_mouse = start_raw_mouse(&pointer, &relative);
    let rt = tokio::runtime::Runtime::new().context("tokio runtime")?;
    let remote = Remote { to: way(&args), rt: rt.handle().clone(), proxy: proxy.clone(), target: None, fleet: None };

    {
        let (slot, stats, audio_ctl, net_tx, recycled) = (slot.clone(), stats.clone(), audio_ctl.clone(), net_tx.clone(), recycled.clone());
        let (gpu_frames, revived, transfers, pointer) = (gpu_frames.clone(), revived.clone(), transfers.clone(), pointer.clone());
        std::thread::Builder::new().name("om-net".into()).spawn(move || {
            let net = Net { proxy: proxy.clone(), slot, stats, audio_ctl, tx: net_tx, recycled, gpu_frames, revived, transfers, pointer: pointer.clone() };
            let reason = match rt.block_on(network(args, net, net_rx)) {
                Ok(()) => "host closed the connection".to_string(),
                Err(e) => format!("{e:#}"),
            };
            pointer.close();
            let _ = proxy.send_event(UiEvent::Closed(reason));
            rt.shutdown_timeout(Duration::from_millis(200));
        })?;
    }

    let mut app = App {
        window: None,
        renderer: None,
        overlay: None,
        allow_tearing,
        smooth_video,
        remember,
        memory: Memory::default(),
        overlay_visible: show_overlay,
        overlay_local: overlay::Local::new(false),
        remote,
        overlay_dirty: show_overlay,
        overlay_built: Instant::now(),
        slot,
        recycled,
        gpu_frames,
        revived,
        reviving: None,
        stats,
        rates: Rates::default(),
        audio_ctl,
        audio_enabled: false,
        net: net_tx,
        keys,
        host_name: String::new(),
        waiting: None,
        monitors: Vec::new(),
        current_monitor: None,
        stream_desc: String::new(),
        stream_size: (16, 9),
        locked: false,
        allowed: (true, true),
        send_system_keys,
        ctrl_alt_del: false,
        phone: false,
        view_only: false,
        game_mode: false,
        modifiers: ModifiersState::empty(),
        exit_reason: None,
        transfers,
        pointer,
        relative,
        raw_mouse,
        input_stats: None,
        cursor: CursorState::default(),
        focused: true,
        pacer: Pacer::default(),
        frame_interval: Duration::from_secs_f64(1.0 / 60.0),
        inside: false,
    };
    event_loop.run_app(&mut app)?;
    app.memory.save();
    let reason = app.exit_reason.unwrap_or_else(|| "closed".into());
    // Always in the log too, so a failed connection can be diagnosed afterwards.
    tracing::info!("viewer closed: {reason}");
    if status_pipe {
        report(&format!("closed {reason}"));
    } else {
        eprintln!("disconnected: {reason}");
    }
    Ok(())
}

/// Windows: read the mouse with Raw Input on its own thread, feeding game
/// mode's relative motion straight to the pointer sender. Elsewhere (or if
/// that fails) winit's device events do it, on the window's thread.
fn start_raw_mouse(pointer: &Arc<PointerOut>, relative: &Arc<std::sync::atomic::AtomicBool>) -> bool {
    #[cfg(windows)]
    {
        use om_input::raw_input::{self, Devices, RawEvent};
        let (pointer, relative) = (pointer.clone(), relative.clone());
        let r = raw_input::spawn(
            Devices { mouse: true, keyboard: false },
            Box::new(move |ev, _injected| {
                if let RawEvent::Motion { dx, dy, absolute: false } = ev {
                    if relative.load(Ordering::Relaxed) {
                        pointer.add_rel(dx as f64, dy as f64);
                    }
                }
            }),
        );
        match r {
            Ok(_) => return true,
            Err(e) => tracing::warn!("raw mouse input unavailable ({e:#}); game mode reads the mouse on the window's thread"),
        }
    }
    let _ = (pointer, relative);
    false
}

/// See `automation::off_screen`.
fn place_for_test(attrs: winit::window::WindowAttributes) -> winit::window::WindowAttributes {
    let Some([x, y]) = crate::automation::off_screen() else { return attrs };
    #[cfg(windows)]
    let attrs = winit::platform::windows::WindowAttributesExtWindows::with_skip_taskbar(attrs, true);
    attrs.with_position(winit::dpi::PhysicalPosition::new(x, y)).with_active(false)
}

/// What the host has turned off for us, given (keyboard, mouse) allowed.
fn input_off(allowed: (bool, bool)) -> Option<&'static str> {
    match allowed {
        (true, true) => None,
        (false, true) => Some("keyboard"),
        (true, false) => Some("mouse"),
        (false, false) => Some("keyboard and mouse"),
    }
}

/// One status line for the app that launched this viewer (see launcher.rs):
/// `@status connected <fingerprint> <host name>` / `@status closed <reason>`.
fn report(line: &str) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "@status {}", line.replace('\n', " "));
    let _ = out.flush();
}

struct Net {
    proxy: EventLoopProxy<UiEvent>,
    slot: FrameSlot,
    recycled: Recycled,
    gpu_frames: Arc<std::sync::atomic::AtomicBool>,
    revived: Arc<Revivals>,
    stats: Arc<Stats>,
    audio_ctl: Arc<Mutex<Option<PlayerControls>>>,
    tx: mpsc::UnboundedSender<ClientMsg>,
    transfers: Arc<om_clip::transfers::Transfers>,
    pointer: Arc<PointerOut>,
}

/// This device's own key, which hosts know it by.
pub fn our_identity() -> Result<om_net::Identity> {
    om_net::Identity::load_or_generate(&crate::config_dir(), om_net::Identity::CLIENT).context("this device's key")
}

/// Direct: by address. The person at the host is asked whether to let us in.
async fn dial_direct(args: &ConnectArgs, host: &str) -> Result<(om_net::quinn::Endpoint, om_net::quinn::Connection, Auth)> {
    let addr = tokio::net::lookup_host(host)
        .await
        .with_context(|| format!("resolve {host}"))?
        .next()
        .context("host resolved to no addresses")?;
    let (endpoint, _nat) = om_net::client_endpoint(args.fingerprint.as_deref(), &our_identity()?)?;
    tracing::info!("connecting to {host} ({addr})");
    let conn = match endpoint.connect(addr, "odins-mirror")?.await {
        Ok(c) => c,
        // No packet ever came back: the address/port isn't reachable.
        Err(om_net::quinn::ConnectionError::TimedOut) => bail!(
            "No reply from {addr}. Check that the host has clicked Start sharing, that the router forwards UDP port {} to the host PC's local address, and that the host isn't behind carrier-grade NAT.",
            addr.port()
        ),
        Err(e) => return Err(om_friends::route::incompatible_or(e.into())),
    };
    if args.fingerprint.is_none() {
        tracing::warn!("host fingerprint not verified; pass --fingerprint to pin it");
    }
    Ok((endpoint, conn, Auth::Direct))
}

/// A friend's machine: ask the identity server for an introduction, then
/// reach the host directly (both sides send at once to open their routers).
async fn dial_friend(args: &ConnectArgs, friend: &str) -> Result<(om_net::quinn::Endpoint, om_net::quinn::Connection, Auth)> {
    let r = om_friends::route::dial(&our_identity()?, &route_to(args, friend)?).await?;
    Ok((r.endpoint, r.conn, Auth::Ticket(r.ticket)))
}

fn route_to(args: &ConnectArgs, friend: &str) -> Result<om_friends::route::To> {
    // The app passes the sign-in explicitly; from a terminal, use the saved one.
    let saved = crate::launcher::ClientConfig::load(&crate::config_dir().join("client.toml")).account;
    let (server, token) = match (&args.identity, &args.token) {
        (Some(s), Some(t)) => (s.clone(), t.clone()),
        _ => {
            let a = saved.context("not signed in: run `odins-mirror account login <server> <username>` first")?;
            (a.server, a.token)
        }
    };
    Ok(om_friends::route::To { server, token, friend: friend.into(), machine: args.machine, name: args.machine_name.clone() })
}

/// The way there, for telling the computer itself things.
fn way(args: &ConnectArgs) -> Target {
    match &args.friend {
        Some(friend) => Target { through: route_to(args, friend).ok(), ..Default::default() },
        None => Target { address: args.host.as_deref().map(om_remote::with_default_port), ..Default::default() },
    }
}

async fn network(args: ConnectArgs, net: Net, mut net_rx: mpsc::UnboundedReceiver<ClientMsg>) -> Result<()> {
    let (_endpoint, conn, auth) = match (&args.friend, &args.host) {
        (Some(friend), _) => dial_friend(&args, friend).await?,
        (None, Some(host)) => dial_direct(&args, host).await?,
        (None, None) => bail!("give a host address, or --friend"),
    };
    let fp = om_net::peer_fingerprint(&conn).unwrap_or_default();

    let (mut send, mut recv) = conn.open_bi().await?;
    // Debug builds only: behave like a build from before the handshake existed.
    let skip = cfg!(debug_assertions) && std::env::var_os("ODINS_MIRROR_TEST_NO_HANDSHAKE").is_some();
    if !skip {
        om_net::send_version(&mut send).await?;
    }
    if !skip {
        let reply = tokio::time::timeout(Duration::from_secs(10), om_net::read_handshake_reply(&mut recv))
            .await
            .context("the host didn't answer the version check")?
            .map_err(om_friends::route::incompatible_or)?;
        if !reply.accepted {
            bail!("{}", reply.reason);
        }
        tracing::info!("host runs Odin's Mirror {} (protocol {})", reply.host.app_version, reply.host.protocol);
    }
    om_net::write_msg(
        &mut send,
        &ClientMsg::Hello { version: PROTOCOL_VERSION, name: args.name.clone(), auth },
    )
    .await?;
    let connected_to: String;
    loop {
        match om_net::read_msg::<HostMsg>(&mut recv).await.map_err(om_friends::route::incompatible_or)?.context("host hung up")? {
            HostMsg::AwaitingApproval => {
                // The host sees the same code, unless someone is in between.
                let code = om_net::pairing_code(&conn)?;
                tracing::info!("waiting for the host to accept (code {code})");
                if args.status_pipe {
                    report(&format!("waiting {code}"));
                }
                let _ = net.proxy.send_event(UiEvent::Waiting(code));
            }
            HostMsg::Welcome { host_name, kind, .. } => {
                tracing::info!("connected to {host_name}");
                connected_to = host_name.clone();
                if args.status_pipe {
                    report(&format!("connected {} {fp} {host_name}", if kind == HostKind::Phone { "phone" } else { "computer" }));
                }
                let _ = net.proxy.send_event(UiEvent::Connected { host_name, fingerprint: fp.clone(), phone: kind == HostKind::Phone });
                break;
            }
            HostMsg::Bye { reason } => bail!("host refused: {reason}"),
            other => bail!("unexpected {other:?}"),
        }
    }

    // Mouse movement: datagrams, from the pointer's own thread.
    net.pointer.start(conn.clone());

    // Control writer.
    tokio::spawn(async move {
        while let Some(msg) = net_rx.recv().await {
            if om_net::write_msg(&mut send, &msg).await.is_err() {
                break;
            }
        }
    });

    // Clipboard: the host says which way it goes (nothing until it does).
    let clipboard = crate::clipboard::Clipboard::start();
    let (clip_policy, clip_policy_rx) = tokio::sync::watch::channel(crate::clipboard::Policy::default());
    let _clip_guard = clipboard.clone().map(ClearOnDrop);
    if let Some(cb) = &clipboard {
        tokio::spawn(crate::clipboard::serve(conn.clone(), cb.local.clone(), clip_policy_rx.clone()));
        let (mut local, policy, tx) = (cb.local.clone(), clip_policy_rx.clone(), net.tx.clone());
        local.borrow_and_update();
        tokio::spawn(async move {
            while local.changed().await.is_ok() {
                let offer = local.borrow_and_update().as_ref().and_then(|l| policy.borrow().outgoing(&l.offer));
                if let Some(offer) = offer {
                    tracing::info!("clipboard: sending a copy to the host");
                    if tx.send(ClientMsg::Clipboard(offer)).is_err() {
                        break;
                    }
                }
            }
        });
    }

    let dec_tx = spawn_decoder(net.proxy.clone(), net.slot.clone(), net.recycled.clone(), net.gpu_frames.clone(), net.revived.clone(), net.stats.clone(), net.tx.clone())?;
    // As this computer was left last time, from the first sound on.
    let memory = Memory::open(&crate::config_dir(), &fp, !args.no_remember);
    let audio_tx = om_audio::playback::spawn(net.audio_ctl.clone(), memory.get().volume(), memory.get().muted)?;

    let stats = net.stats.clone();
    let mut hitches = media::Hitches::default();
    let on_frame = {
        let dec_tx = dec_tx.clone();
        move |f: media::Frame| {
            if hitches.held_up(f.capture_us, Instant::now()) {
                stats.hitches.fetch_add(1, Ordering::Relaxed);
            }
            if f.repaired {
                stats.repaired.fetch_add(1, Ordering::Relaxed);
            }
            stats.bytes.fetch_add(f.data.len() as u64, Ordering::Relaxed);
            dec_tx.send(DecodeMsg::Frame { stream_id: f.stream_id, capture_us: f.capture_us, data: f.data }).is_ok()
        }
    };
    media::receive(&conn, on_frame, move |d| audio_tx.send(d.to_vec()).is_ok());

    // Keepalive / RTT.
    {
        let (tx, stats) = (net.tx.clone(), net.stats.clone());
        tokio::spawn(async move {
            let mut nonce = 0;
            let (mut frames0, mut bytes0, mut repaired0, mut hitches0) = (0u64, 0u64, 0u64, 0u64);
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                nonce += 1;
                // Every 5 s: what arrived and how delayed it is (the ping waits
                // behind any queued video, so it measures the lag you'd feel).
                if nonce % 10 == 0 {
                    let (f, b) = (stats.decoded.load(Ordering::Relaxed), stats.bytes.load(Ordering::Relaxed));
                    let n = stats.latency_n.swap(0, Ordering::Relaxed);
                    let lat = stats.latency_sum_us.swap(0, Ordering::Relaxed);
                    let dec = stats.decode_sum_us.swap(0, Ordering::Relaxed);
                    let frames = (f - frames0).max(1);
                    let avg = if n > 0 { lat / n } else { 0 };
                    stats.latency_avg_us.store(avg, Ordering::Relaxed);
                    let (rep, hit) = (stats.repaired.load(Ordering::Relaxed), stats.hitches.load(Ordering::Relaxed));
                    stats.repaired_5s.store(rep - repaired0, Ordering::Relaxed);
                    stats.hitches_5s.store(hit - hitches0, Ordering::Relaxed);
                    tracing::info!(
                        "client: video {:.1} fps, {:.1} Mbit/s, round trip {} ms, capture to display {:.1} ms, decode {:.1} ms, {} frames rebuilt from repair data, {} hitches",
                        (f - frames0) as f64 / 5.0,
                        (b - bytes0) as f64 * 8.0 / 5.0 / 1e6,
                        stats.clock.rtt_us() / 1000,
                        avg as f64 / 1000.0,
                        dec as f64 / frames as f64 / 1000.0,
                        rep - repaired0,
                        hit - hitches0
                    );
                    (frames0, bytes0, repaired0, hitches0) = (f, b, rep, hit);
                }
                stats.clock.sent(nonce);
                if tx.send(ClientMsg::Ping { nonce }).is_err() {
                    break;
                }
            }
        });
    }

    let mut wanted_monitor = args.monitor.map(|m| m.saturating_sub(1)).or(memory.get().screen);
    while let Some(msg) = om_net::read_msg::<HostMsg>(&mut recv).await? {
        match msg {
            HostMsg::Monitors { list } => {
                let _ = net.proxy.send_event(UiEvent::Monitors(list));
            }
            HostMsg::Stream { stream_id, monitor, codec, color, width, height, fps } => {
                tracing::info!("stream {stream_id}: monitor #{monitor} {width}x{height} @ {fps} fps, {codec:?}, {color:?}");
                let _ = dec_tx.send(DecodeMsg::Stream { stream_id, codec, color });
                // The first keyframe may have raced ahead of this message.
                let _ = net.tx.send(ClientMsg::RequestKeyframe);
                let _ = net.proxy.send_event(UiEvent::Stream { monitor, codec, width, height, fps });
                if let Some(want) = wanted_monitor.take() {
                    if want != monitor {
                        let _ = net.tx.send(ClientMsg::SelectMonitor { index: want });
                    }
                }
            }
            HostMsg::Audio { enabled } => {
                let _ = net.proxy.send_event(UiEvent::Audio(enabled));
            }
            HostMsg::InputLock { locked } => {
                let _ = net.proxy.send_event(UiEvent::Lock(locked));
            }
            HostMsg::InputAccess { keyboard, mouse } => {
                tracing::info!("client: the host lets us use the keyboard {keyboard}, the mouse {mouse}");
                let _ = net.proxy.send_event(UiEvent::InputAccess(keyboard, mouse));
            }
            HostMsg::InputStats { delay_us, stalls, worst_stall_ms } => {
                tracing::info!("client: mouse reaches the host in {:.1} ms; {stalls} hold-ups, worst {worst_stall_ms} ms", delay_us as f64 / 1000.0);
                let _ = net.proxy.send_event(UiEvent::InputStats { delay_us, stalls, worst_stall_ms });
            }
            HostMsg::CursorShape(s) => {
                let _ = net.proxy.send_event(UiEvent::CursorShape(s));
            }
            HostMsg::Cursor { visible, shape, x, y } => {
                let _ = net.proxy.send_event(UiEvent::Cursor(HostCursor { visible, shape, x, y }));
            }
            HostMsg::Access { system_keys, ctrl_alt_del, view_only } => {
                let _ = net.proxy.send_event(UiEvent::Access { system_keys, ctrl_alt_del, view_only });
            }
            HostMsg::ClipboardAccess { to_viewer, from_viewer, files } => {
                tracing::info!("clipboard: from the host {to_viewer}, to the host {from_viewer}, files {files}");
                clip_policy.send_replace(crate::clipboard::Policy { send: from_viewer, receive: to_viewer, files });
            }
            HostMsg::Clipboard(offer) => {
                let policy = *clip_policy.borrow();
                if let Some(offer) = policy.incoming(offer) {
                    tracing::info!("clipboard: the host copied something");
                    let fetch: Arc<dyn crate::clipboard::Fetch> =
                        Arc::new(crate::clipboard::QuicFetch { conn: conn.clone(), rt: tokio::runtime::Handle::current() });
                    net.transfers.offer(0, &connected_to, &offer, fetch.clone());
                    if let Some(cb) = &clipboard {
                        cb.set_remote(0, offer, fetch);
                    }
                }
            }
            HostMsg::Pong { nonce, host_us } => net.stats.clock.answered(nonce, host_us),
            HostMsg::Bye { reason } => bail!("host closed: {reason}"),
            HostMsg::Welcome { .. }
            | HostMsg::AwaitingApproval
            | HostMsg::Controller(_)
            | HostMsg::Rumble { .. }
            | HostMsg::Trusted { .. }
            | HostMsg::Status(_)
            | HostMsg::CommandResult(_) => {}
        }
    }
    Ok(())
}

/// Takes the host's copy off this computer's clipboard when the connection ends.
struct ClearOnDrop(Arc<crate::clipboard::Clipboard>);

impl Drop for ClearOnDrop {
    fn drop(&mut self) {
        self.0.clear_remote(0);
    }
}

/// Decode on its own thread so the network and UI never wait on it.
fn spawn_decoder(
    proxy: EventLoopProxy<UiEvent>,
    slot: FrameSlot,
    recycled: Recycled,
    gpu_frames: Arc<std::sync::atomic::AtomicBool>,
    revived: Arc<Revivals>,
    stats: Arc<Stats>,
    net_tx: mpsc::UnboundedSender<ClientMsg>,
) -> Result<std_mpsc::Sender<DecodeMsg>> {
    let (tx, rx) = std_mpsc::channel::<DecodeMsg>();
    std::thread::Builder::new().name("om-decode".into()).spawn(move || {
        let mut current: Option<(u32, ColorInfo, Box<dyn om_video::VideoDecoder>)> = None;
        let mut current_codec = None;
        // What the current decoder was last told about GPU frames.
        let mut gpu_on = false;
        while let Ok(msg) = rx.recv() {
            match msg {
                DecodeMsg::Stream { stream_id, codec, color } => match om_video::open_decoder(codec) {
                    // Fresh decoder per stream: new monitor may mean new resolution/codec.
                    Ok(mut d) => {
                        gpu_on = d.set_gpu_output(gpu_frames.load(Ordering::Relaxed));
                        current = Some((stream_id, color, d));
                        current_codec = Some(codec);
                    }
                    Err(e) => {
                        let _ = proxy.send_event(UiEvent::Closed(format!("{e:#}")));
                        return;
                    }
                },
                DecodeMsg::Frame { stream_id, capture_us, data } => {
                    let Some((id, color, dec)) = current.as_mut() else { continue };
                    if *id != stream_id {
                        continue; // stale frame from the monitor we switched away from
                    }
                    if let Some((codec, now)) = current_codec.zip(revived.behind()) {
                        // Our device went when the window's did, so start afresh. The
                        // waiting pictures go first: they're in the old decoder's textures.
                        slot.lock().unwrap().frames.clear();
                        recycled.lock().unwrap().clear();
                        match om_video::open_decoder(codec) {
                            Ok(d) => *dec = d,
                            Err(e) => {
                                let _ = proxy.send_event(UiEvent::Closed(format!("{e:#}")));
                                return;
                            }
                        }
                        gpu_on = dec.set_gpu_output(gpu_frames.load(Ordering::Relaxed));
                        revived.decoder_did(now);
                        // It can't make anything of the stream until the next whole picture.
                        let _ = net_tx.send(ClientMsg::RequestKeyframe);
                    }
                    for f in recycled.lock().unwrap().drain(..) {
                        dec.recycle(f);
                    }
                    let want_gpu = gpu_frames.load(Ordering::Relaxed);
                    if want_gpu != gpu_on {
                        gpu_on = dec.set_gpu_output(want_gpu);
                    }
                    let t = Instant::now();
                    match dec.decode(&data) {
                        Ok(Some(mut f)) => {
                            stats.decode_sum_us.fetch_add(t.elapsed().as_micros() as u64, Ordering::Relaxed);
                            stats.decoded.fetch_add(1, Ordering::Relaxed);
                            // Trust the host over the bitstream's (often missing) colour tags.
                            f.matrix = color.matrix;
                            f.full_range = color.full_range;
                            // A frame the window never got to show is reused too.
                            let dropped = slot.lock().unwrap().push(f, capture_us);
                            for old in dropped {
                                dec.recycle(old);
                            }
                            let _ = proxy.send_event(UiEvent::Frame);
                        }
                        Ok(None) => {}
                        Err(e) => {
                            tracing::debug!("decode error, requesting keyframe: {e:#}");
                            let _ = net_tx.send(ClientMsg::RequestKeyframe);
                        }
                    }
                }
            }
        }
    })?;
    Ok(tx)
}

// ---------------------------------------------------------------- UI

#[derive(Default)]
struct Rates {
    at: Option<Instant>,
    decoded: u64,
    bytes: u64,
    fps: f32,
    mbps: f32,
}

/// Controlling the computer itself (power, displays) from the overlay's menu,
/// as the app's own list does. Needs it to trust us.
struct Remote {
    to: Target,
    rt: tokio::runtime::Handle,
    proxy: winit::event_loop::EventLoopProxy<UiEvent>,
    /// Once connected: the very computer we're watching.
    target: Option<Target>,
    fleet: Option<Fleet>,
}

impl Remote {
    fn connected(&mut self, fingerprint: String) {
        self.target = Some(Target { fingerprint: Some(fingerprint), ..self.to.clone() });
    }

    /// How it is; asked for while the overlay is up.
    fn live(&mut self) -> Option<Live> {
        let to = self.target.as_ref()?;
        if self.fleet.is_none() {
            let id = our_identity().map_err(|e| tracing::warn!("{e:#}")).ok()?;
            let proxy = self.proxy.clone();
            self.fleet = Some(Fleet::new(Arc::new(id), self.rt.clone(), move || {
                let _ = proxy.send_event(UiEvent::Overlay);
            }));
        }
        let fleet = self.fleet.as_ref()?;
        fleet.look(to);
        Some(fleet.get(&to.key()))
    }

    fn send(&self, ask: Ask) {
        if let (Some(to), Some(f)) = (&self.target, &self.fleet) {
            f.send(to, ask);
        }
    }
}

/// The window's graphics device was lost.
struct Reviving {
    /// Tearing was on.
    tearing: bool,
    /// There was no graphics card to begin with.
    software: bool,
    tries: u32,
    next: Instant,
}

/// How often to look whether the graphics device is still there.
const DEVICE_CHECK: Duration = Duration::from_secs(1);
/// How many times to try for a new one, a second apart: a driver that's being
/// updated can be away for a while.
const REVIVE_TRIES: u32 = 60;
/// Tries before drawing with the processor will do. Windows offers that while
/// the driver is away, and it's far too slow to settle for straight away.
const REVIVE_TRIES_GPU: u32 = 15;

struct OverlayUi {
    ctx: egui::Context,
    state: egui_winit::State,
    logo: Option<egui::TextureHandle>,
    /// Scripts driving the overlay, for testing (`ODINS_MIRROR_AUTOMATION=1`).
    automation: Option<crate::automation::Automation>,
}

struct App {
    window: Option<Arc<Window>>,
    renderer: Option<crate::render::Renderer>,
    overlay: Option<OverlayUi>,
    overlay_visible: bool,
    overlay_local: overlay::Local,
    remote: Remote,
    overlay_dirty: bool,
    overlay_built: Instant,
    slot: FrameSlot,
    recycled: Recycled,
    gpu_frames: Arc<std::sync::atomic::AtomicBool>,
    revived: Arc<Revivals>,
    reviving: Option<Reviving>,
    stats: Arc<Stats>,
    rates: Rates,
    audio_ctl: Arc<Mutex<Option<PlayerControls>>>,
    audio_enabled: bool,
    net: mpsc::UnboundedSender<ClientMsg>,
    /// Keys go out through this: it knows which the host has down.
    keys: Arc<held::Keys>,
    host_name: String,
    /// The host's user is being asked to allow this connection.
    waiting: Option<String>,
    monitors: Vec<MonitorDesc>,
    current_monitor: Option<u32>,
    stream_desc: String,
    stream_size: (u32, u32),
    locked: bool,
    /// The host lets us use the keyboard and the mouse.
    allowed: (bool, bool),
    /// Send the Windows key, Alt+Tab… to the host (when it allows it).
    send_system_keys: bool,
    /// The host takes Ctrl+Alt+Del from us (Ctrl+Alt+End, or the overlay).
    ctrl_alt_del: bool,
    /// The host is a phone, and one that only lets us watch.
    phone: bool,
    view_only: bool,
    /// Relative mouse + cursor grab, for games. Toggle with Ctrl+Alt+G.
    game_mode: bool,
    /// Start with tearing allowed (`--allow-tearing`).
    allow_tearing: bool,
    smooth_video: bool,
    /// How this computer was left, and whether to remember that.
    memory: Memory,
    remember: bool,
    modifiers: ModifiersState,
    exit_reason: Option<String>,
    /// Files the host copied, shown as cards in a corner (overlay or not).
    transfers: Arc<om_clip::transfers::Transfers>,
    /// Sends the mouse's position to the host.
    pointer: Arc<PointerOut>,
    /// Game mode is on and the window focused: the raw mouse thread sends
    /// relative motion.
    relative: Arc<std::sync::atomic::AtomicBool>,
    /// That thread is running (else winit's device events stand in for it).
    raw_mouse: bool,
    /// The host's last report on our mouse.
    input_stats: Option<(u32, u32, u32)>,
    /// The host's pointer, shown as this window's cursor.
    cursor: CursorState,
    /// The window has focus / the mouse is over it.
    focused: bool,
    inside: bool,
    /// Smooth frame pacing (when the frame queue says so), one frame every
    /// `frame_interval` (the stream's frame rate).
    pacer: Pacer,
    frame_interval: Duration,
}

/// The host's pointer on this side: hosts that send it leave it out of the
/// video, and this window's own cursor takes its image, so it moves the
/// moment the mouse does.
#[derive(Default)]
struct CursorState {
    shapes: std::collections::HashMap<u64, om_proto::CursorShape>,
    /// Made for the window, per shape and size (percent of its own).
    icons: std::collections::HashMap<(u64, u32), winit::window::CustomCursor>,
    host: Option<HostCursor>,
    /// Game mode was switched on because the host hid its pointer (and goes
    /// off again when it comes back).
    auto_game: bool,
    /// Ctrl+Alt+G turned automatic game mode off until the host shows its
    /// pointer again.
    auto_off: bool,
    /// The window's cursor needs setting again.
    dirty: bool,
}

const OVERLAY_TICK: Duration = Duration::from_millis(250);

impl App {
    /// A key, click or wheel turn. In desktop mode clicks and wheel turns
    /// carry where the mouse is, so they land exactly there.
    fn send(&self, ev: InputEvent) {
        if let InputEvent::Key { key, pressed } = ev {
            return self.keys.send(key, pressed);
        }
        let pointer = (ev.is_mouse() && !self.game_mode).then(|| self.pointer.ordered());
        let _ = self.net.send(ClientMsg::Input { ev, pointer });
    }

    /// Ask the host to press Ctrl+Alt+Del (it can't be captured locally).
    fn ctrl_alt_del(&self) {
        if self.ctrl_alt_del {
            let _ = self.net.send(ClientMsg::SecureAttention);
        } else {
            tracing::info!("this host doesn't allow Ctrl+Alt+Del");
        }
    }

    /// Set things as this computer was left last time (sound and screen are
    /// seen to where the connection is made).
    fn recall(&mut self, fingerprint: &str) {
        self.memory = Memory::open(&crate::config_dir(), fingerprint, self.remember);
        let kept = self.memory.get();
        if let Some(on) = kept.smooth_video {
            self.slot.lock().unwrap().pacing = on;
            self.pacer = Pacer::default();
        }
        if let (Some(on), Some(r)) = (kept.allow_tearing, self.renderer.as_mut()) {
            r.set_tearing(on);
        }
    }

    fn select_monitor(&mut self, index: u32) {
        if self.monitors.iter().any(|m| m.index == index) && self.current_monitor != Some(index) {
            let _ = self.net.send(ClientMsg::SelectMonitor { index });
            self.memory.set(|k| k.screen = Some(index));
            self.memory.save();
        }
    }

    fn update_title(&self) {
        let Some(w) = &self.window else { return };
        let status = match &self.waiting {
            Some(code) => format!("waiting for the host to accept... code {code}"),
            None => "connecting...".to_string(),
        };
        let mut t = format!("Odin's Mirror - {}", if self.host_name.is_empty() { &status } else { &self.host_name });
        if let Some(m) = self.current_monitor.filter(|_| !self.phone) {
            t.push_str(&format!(" - monitor {}", m + 1));
        }
        if self.game_mode {
            t.push_str("  [game mode: Ctrl+Alt+G to release]");
        }
        if self.view_only {
            t.push_str("  - view only");
        } else if let Some(off) = input_off(self.allowed) {
            t.push_str(&format!("  ⛔ the host turned off your {off}"));
        } else if self.locked {
            t.push_str("  ⛔ host is using the mouse");
        }
        w.set_title(&t);
    }

    /// Where the stream is drawn inside the window (letterboxed).
    fn viewport(&self) -> Option<(f64, f64, f64, f64)> {
        let (fw, fh) = self.stream_size;
        self.renderer.as_ref().map(|r| r.viewport(fw, fh))
    }

    /// Ctrl+Alt+G or the overlay button.
    fn toggle_game_mode(&mut self) {
        if self.phone {
            return; // Nothing there takes a mouse's movement.
        }
        let on = !self.game_mode;
        if !on && self.cursor.host.is_some_and(|h| !h.visible) {
            // The host's pointer is still hidden: don't switch straight back.
            self.cursor.auto_off = true;
        }
        self.set_game_mode(on);
    }

    /// The host hid its pointer (a game took the mouse): game mode, if the
    /// mouse is on this window and the user hasn't said otherwise.
    fn auto_game_mode(&mut self) {
        let hidden = self.cursor.host.is_some_and(|h| !h.visible);
        if hidden && !self.game_mode && !self.cursor.auto_off && self.focused && self.inside && !self.overlay_visible {
            tracing::info!("the host hid its pointer: game mode");
            self.set_game_mode(true);
            self.cursor.auto_game = true;
        }
    }

    fn on_host_cursor(&mut self, c: HostCursor) {
        let before = self.cursor.host.replace(c);
        if before.is_none_or(|b| b.shape != c.shape || b.visible != c.visible) {
            self.cursor.dirty = true;
        }
        if c.visible {
            self.cursor.auto_off = false;
            if self.game_mode && self.cursor.auto_game {
                tracing::info!("the host shows its pointer again: game mode off");
                self.set_game_mode(false);
                // Carry on from where the host's pointer is now.
                if let (Some(w), Some((ox, oy, dw, dh))) = (&self.window, self.viewport()) {
                    if (0.0..=1.0).contains(&c.x) && (0.0..=1.0).contains(&c.y) {
                        let at = winit::dpi::PhysicalPosition::new(ox + c.x as f64 * dw, oy + c.y as f64 * dh);
                        let _ = w.set_cursor_position(at);
                    }
                }
            }
        } else {
            self.auto_game_mode();
        }
    }

    /// Give the window's cursor the host pointer's image, at the size the
    /// stream is drawn at.
    fn apply_cursor(&mut self, el: &ActiveEventLoop) {
        self.cursor.dirty = false;
        let Some(w) = self.window.clone() else { return };
        if self.egui_on() {
            return; // the overlay sets the cursor while it's up
        }
        let Some(shape) = self.cursor.host.and_then(|h| self.cursor.shapes.get(&h.shape)) else {
            w.set_cursor(winit::window::CursorIcon::Default);
            return;
        };
        let scale = match (self.viewport(), self.stream_size) {
            (Some((_, _, dw, _)), (sw, _)) if sw > 0 => (dw / sw as f64).clamp(0.5, 2.0),
            _ => 1.0,
        };
        // In 5% steps, so resizing the window doesn't make a cursor per pixel.
        let pct = ((scale * 20.0).round() * 5.0) as u32;
        let key = (shape.id, pct);
        if !self.cursor.icons.contains_key(&key) {
            let (nw, nh) = (((shape.width * pct) / 100).max(1), ((shape.height * pct) / 100).max(1));
            let rgba = match image::RgbaImage::from_raw(shape.width, shape.height, shape.rgba.clone()) {
                Some(img) if pct != 100 => image::imageops::resize(&img, nw, nh, image::imageops::FilterType::Triangle).into_raw(),
                Some(img) => img.into_raw(),
                None => return,
            };
            let (hx, hy) = ((shape.hot_x * pct / 100).min(nw - 1), (shape.hot_y * pct / 100).min(nh - 1));
            match winit::window::CustomCursor::from_rgba(rgba, nw as u16, nh as u16, hx as u16, hy as u16) {
                Ok(src) => {
                    if self.cursor.icons.len() > 64 {
                        self.cursor.icons.clear();
                    }
                    self.cursor.icons.insert(key, el.create_custom_cursor(src));
                }
                Err(e) => {
                    tracing::debug!("host pointer image: {e}");
                    return;
                }
            }
        }
        if let Some(icon) = self.cursor.icons.get(&key) {
            w.set_cursor(icon.clone());
        }
    }

    fn set_game_mode(&mut self, on: bool) {
        let Some(w) = self.window.clone() else { return };
        self.game_mode = on;
        self.cursor.auto_game = false;
        self.relative.store(on, Ordering::Relaxed);
        if on {
            self.set_overlay(false);
            let _ = w.set_cursor_grab(CursorGrabMode::Locked).or_else(|_| w.set_cursor_grab(CursorGrabMode::Confined));
        } else {
            let _ = w.set_cursor_grab(CursorGrabMode::None);
        }
        w.set_cursor_visible(!on);
        self.update_title();
    }

    /// The egui layer is drawn: the overlay, or just the file cards.
    fn egui_on(&self) -> bool {
        self.overlay_visible || !self.transfers.is_empty()
    }

    fn set_overlay(&mut self, on: bool) {
        self.overlay_local = overlay::Local::new(on);
        self.overlay_visible = on;
        self.overlay_dirty = self.egui_on();
        self.cursor.dirty = true;
        if !self.egui_on() {
            if let Some(r) = self.renderer.as_mut() {
                r.clear_overlay();
            }
        }
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    fn update_rates(&mut self) {
        let now = Instant::now();
        let (d, b) = (self.stats.decoded.load(Ordering::Relaxed), self.stats.bytes.load(Ordering::Relaxed));
        match self.rates.at {
            Some(at) if now - at >= Duration::from_secs(1) => {
                let secs = (now - at).as_secs_f32();
                self.rates.fps = (d - self.rates.decoded) as f32 / secs;
                self.rates.mbps = (b - self.rates.bytes) as f32 * 8.0 / secs / 1e6;
                self.rates = Rates { at: Some(now), decoded: d, bytes: b, ..self.rates };
            }
            Some(_) => {}
            None => self.rates = Rates { at: Some(now), decoded: d, bytes: b, ..Default::default() },
        }
    }

    /// Rebuild the overlay's egui output (only when visible and something changed).
    fn build_overlay(&mut self, el: &ActiveEventLoop) {
        // Not on every step of a slider being dragged.
        if self.overlay.as_ref().is_some_and(|o| !o.ctx.input(|i| i.pointer.any_down())) {
            self.memory.save();
        }
        self.update_rates();
        let (Some(window), Some(ov)) = (self.window.clone(), self.overlay.as_mut()) else { return };
        let audio = match (self.audio_enabled, self.audio_ctl.lock().unwrap().clone()) {
            (true, Some(c)) => overlay::AudioView::Playing { volume: c.volume(), muted: c.muted(), buffered_ms: c.buffered_ms() },
            _ => overlay::AudioView::Disabled,
        };
        let rtt = self.stats.clock.rtt_us();
        let live = if self.overlay_visible { self.remote.live() } else { None };
        let view = overlay::View {
            host_name: &self.host_name,
            monitors: &self.monitors,
            current_monitor: self.current_monitor,
            stream: &self.stream_desc,
            fps: self.rates.fps,
            mbps: self.rates.mbps,
            rtt_ms: (rtt > 0).then(|| rtt as f32 / 1000.0),
            latency_ms: Some(self.stats.latency_avg_us.load(Ordering::Relaxed)).filter(|l| *l > 0).map(|l| l as f32 / 1000.0),
            repaired: self.stats.repaired_5s.load(Ordering::Relaxed) as u32,
            hitches: self.stats.hitches_5s.load(Ordering::Relaxed) as u32,
            mouse: self.input_stats.map(|(d, stalls, worst)| overlay::MouseView {
                delay_ms: (d > 0).then(|| d as f32 / 1000.0),
                stalls,
                worst_stall_ms: worst,
            }),
            audio,
            game_mode: self.game_mode,
            tearing: self.renderer.as_ref().filter(|r| r.tearing_supported()).map(|r| r.tearing()),
            smooth: self.slot.lock().unwrap().pacing,
            host_locked: self.locked,
            input_off: input_off(self.allowed),
            ctrl_alt_del: self.ctrl_alt_del,
            phone: self.phone,
            view_only: self.view_only,
            logo: ov.logo.as_ref().map(|t| t.id()),
            computer: live.as_ref(),
        };
        let mut raw = ov.state.take_egui_input(&window);
        if let Some(a) = &mut ov.automation {
            a.on_input(&ov.ctx, &mut raw);
        }
        let mut actions = Vec::new();
        let local = &mut self.overlay_local;
        let (overlay_on, transfers, logo) = (self.overlay_visible, self.transfers.clone(), ov.logo.as_ref().map(|t| t.id()));
        let out = ov.ctx.run_ui(raw, |ui| {
            if overlay_on {
                actions = overlay::show(ui.ctx(), &view, local);
            }
            crate::ui_theme::transfers::corner(ui.ctx(), &transfers, logo);
        });
        ov.state.handle_platform_output(&window, out.platform_output.clone());
        // egui asks for another frame straight away when it isn't settled yet
        // (e.g. while the overlay is being dragged, its new position shows
        // the frame after). Without this the overlay trailed the pointer and
        // only caught up on the next mouse or video event.
        let again = out.viewport_output.get(&egui::ViewportId::ROOT).is_some_and(|v| v.repaint_delay.is_zero());
        let ctx = ov.ctx.clone();
        if let Some(r) = self.renderer.as_mut() {
            r.set_overlay(&ctx, out);
        }
        self.overlay_dirty = again;
        self.overlay_built = Instant::now();
        if again {
            window.request_redraw();
        }
        for a in actions {
            match a {
                overlay::Action::SelectMonitor(i) => self.select_monitor(i),
                overlay::Action::SetVolume(v) => {
                    if let Some(c) = self.audio_ctl.lock().unwrap().as_ref() {
                        c.set_volume(v)
                    }
                    self.memory.set(|k| k.volume = Some(v).filter(|v| (v - 1.0).abs() > 0.001));
                }
                overlay::Action::SetMuted(m) => {
                    if let Some(c) = self.audio_ctl.lock().unwrap().as_ref() {
                        c.set_muted(m)
                    }
                    self.memory.set(|k| k.muted = m);
                }
                overlay::Action::ToggleGameMode => self.toggle_game_mode(),
                overlay::Action::CtrlAltDel => self.ctrl_alt_del(),
                overlay::Action::Phone(b) => {
                    let _ = self.net.send(ClientMsg::PhoneButton(b));
                }
                overlay::Action::Computer(ask) => self.remote.send(ask),
                overlay::Action::ToggleSmooth => {
                    let mut q = self.slot.lock().unwrap();
                    q.pacing = !q.pacing;
                    let on = q.pacing;
                    self.memory.set(|k| k.smooth_video = Some(on).filter(|on| *on != self.smooth_video));
                    tracing::info!("smooth frame pacing {}", if q.pacing { "on" } else { "off" });
                    self.pacer = Pacer::default();
                    self.overlay_dirty = true;
                }
                overlay::Action::ToggleTearing => {
                    if let Some(r) = self.renderer.as_mut() {
                        let on = !r.tearing();
                        r.set_tearing(on);
                        self.memory.set(|k| k.allow_tearing = Some(on).filter(|on| *on != self.allow_tearing));
                        self.overlay_dirty = true;
                    }
                }
                overlay::Action::Close => self.set_overlay(false),
                overlay::Action::Disconnect => el.exit(),
            }
            self.overlay_dirty = true;
        }
        // The last card was dismissed with the overlay closed: clear the layer.
        if !self.egui_on() {
            if let Some(r) = self.renderer.as_mut() {
                r.clear_overlay();
            }
        }
    }

    /// If the graphics device is lost (the driver restarted, say), set up
    /// drawing again on a new one. The window, the connection and whatever was
    /// going on in the overlay stay.
    fn revive(&mut self, el: &ActiveEventLoop) {
        let Some(window) = self.window.clone() else { return };
        if self.reviving.is_none() {
            if self.renderer.is_none() || !crate::gpu::lost() {
                return;
            }
            // The old one has to go first: a window has one swapchain at a time.
            let (tearing, software) = self.renderer.take().map(|r| (r.tearing(), r.software())).unwrap_or_default();
            crate::gpu::forget();
            self.reviving = Some(Reviving { tearing, software, tries: 0, next: Instant::now() });
        }
        let Some(r) = self.reviving.as_mut().filter(|r| Instant::now() >= r.next) else { return };
        let new = crate::render::Renderer::new(window.clone(), r.tearing).and_then(|new| {
            anyhow::ensure!(r.software || !new.software() || r.tries >= REVIVE_TRIES_GPU, "only software drawing so far");
            Ok(new)
        });
        match new {
            Ok(new) => {
                tracing::info!("drawing again on a new graphics device");
                self.gpu_frames.store(new.supports_gpu_frames(), Ordering::Relaxed);
                self.renderer = Some(new);
                self.reviving = None;
                self.revived.window_did();
                // The new device has none of the overlay's pictures. egui sends
                // its letters again when they're reloaded, which this setter
                // always does (we have no rasterizers of our own).
                if let Some(ov) = &mut self.overlay {
                    ov.ctx.set_glyph_rasterizers(Vec::new());
                    ov.logo = crate::branding::logo_texture(&ov.ctx);
                }
                self.overlay_dirty = true;
                // A still screen sends nothing by itself.
                let _ = self.net.send(ClientMsg::RequestKeyframe);
                window.request_redraw();
            }
            Err(e) => {
                crate::gpu::forget();
                r.tries += 1;
                r.next = Instant::now() + DEVICE_CHECK;
                tracing::warn!("no new graphics device yet (try {}): {e:#}", r.tries);
                if r.tries >= REVIVE_TRIES {
                    self.exit_reason = Some(format!("the graphics device was lost: {e:#}"));
                    el.exit();
                }
            }
        }
    }

    fn redraw(&mut self, el: &ActiveEventLoop) -> Result<()> {
        self.revive(el);
        if self.renderer.is_none() {
            return Ok(());
        }
        if self.egui_on() && (self.overlay_dirty || self.overlay_built.elapsed() >= OVERLAY_TICK) {
            self.build_overlay(el);
        }
        let Some(r) = self.renderer.as_mut() else { return Ok(()) };
        let new = {
            let mut q = self.slot.lock().unwrap();
            if !self.revived.caught_up() {
                None
            } else if !q.pacing {
                q.frames.pop_back()
            } else if self.pacer.due(Instant::now(), q.frames.len(), self.frame_interval) {
                q.frames.pop_front()
            } else {
                None
            }
        };
        let captured = new.as_ref().map(|(_, c)| *c);
        if let Some((f, _)) = new {
            self.stream_size = (f.width, f.height);
            if let Err(e) = r.upload(&f).or_else(|e| if crate::gpu::lost() { Ok(()) } else { Err(e) }) {
                // Couldn't show it from the GPU: ask the decoder for CPU frames.
                tracing::warn!("showing decoded frames from the GPU failed ({e:#}); copying through memory instead");
                self.gpu_frames.store(false, Ordering::Relaxed);
            }
            self.recycled.lock().unwrap().push(f);
        }
        // The device can go halfway through, and egui's renderer panics on
        // that. The next `revive` replaces all it was working on.
        let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| r.render())) {
            Ok(result) => result,
            Err(_) if crate::gpu::recovering() => Ok(()),
            Err(panic) => std::panic::resume_unwind(panic),
        };
        // Capture-to-display: from the host grabbing the screen to this frame
        // being handed to the display (on the host's clock).
        if let Some((captured, shown)) = captured.zip(self.stats.clock.now_us()) {
            let lat = shown.saturating_sub(captured);
            if lat < 5_000_000 {
                self.stats.latency_sum_us.fetch_add(lat, Ordering::Relaxed);
                self.stats.latency_n.fetch_add(1, Ordering::Relaxed);
            }
        }
        result
    }

    /// Viewer hotkeys (always Ctrl+Alt+<key>). Returns true if handled.
    fn hotkey(&mut self, code: KeyCode) -> bool {
        if !(self.modifiers.control_key() && self.modifiers.alt_key()) {
            return false;
        }
        let digit = match code {
            KeyCode::Digit1 => Some(0),
            KeyCode::Digit2 => Some(1),
            KeyCode::Digit3 => Some(2),
            KeyCode::Digit4 => Some(3),
            KeyCode::Digit5 => Some(4),
            KeyCode::Digit6 => Some(5),
            KeyCode::Digit7 => Some(6),
            KeyCode::Digit8 => Some(7),
            KeyCode::Digit9 => Some(8),
            _ => None,
        };
        match code {
            KeyCode::End => self.ctrl_alt_del(),
            KeyCode::KeyG => self.toggle_game_mode(),
            KeyCode::KeyO => {
                let on = !self.overlay_visible;
                if on && self.game_mode {
                    self.set_game_mode(false);
                }
                self.set_overlay(on);
            }
            _ if digit.is_some() => self.select_monitor(digit.unwrap()),
            _ => return false,
        }
        true
    }
}

impl ApplicationHandler<UiEvent> for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("Odin's Mirror - connecting...")
            .with_inner_size(winit::dpi::LogicalSize::new(1280.0, 720.0))
            .with_window_icon(crate::branding::winit_icon());
        let attrs = place_for_test(attrs);
        let window = Arc::new(el.create_window(attrs).expect("create window"));
        match crate::render::Renderer::new(window.clone(), self.allow_tearing) {
            Ok(r) => {
                self.gpu_frames.store(r.supports_gpu_frames(), Ordering::Relaxed);
                self.renderer = Some(r);
            }
            Err(e) => {
                self.exit_reason = Some(format!("GPU renderer unavailable: {e:#}"));
                el.exit();
            }
        }
        let ctx = egui::Context::default();
        crate::ui_theme::apply(&ctx);
        let state = egui_winit::State::new(ctx.clone(), egui::ViewportId::ROOT, &window, Some(window.scale_factor() as f32), None, None);
        let logo = crate::branding::logo_texture(&ctx);
        // Its own folder: the app that started us has the other one's port file.
        let automation = crate::automation::Automation::start_if_enabled(&ctx, &crate::config_dir().join("viewer"));
        if automation.is_some() {
            let proxy = self.remote.proxy.clone();
            ctx.set_request_repaint_callback(move |_| {
                let _ = proxy.send_event(UiEvent::Overlay);
            });
        }
        self.overlay = Some(OverlayUi { ctx, state, logo, automation });
        {
            use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(h) = window.window_handle() {
                if let RawWindowHandle::Win32(w) = h.as_raw() {
                    syskeys::set_window(w.hwnd.get());
                }
            }
        }
        self.window = Some(window);
    }

    fn user_event(&mut self, el: &ActiveEventLoop, ev: UiEvent) {
        match ev {
            UiEvent::Waiting(code) => {
                self.waiting = Some(code);
                self.update_title();
            }
            UiEvent::Overlay => self.overlay_dirty = true,
            UiEvent::Connected { host_name, fingerprint, phone } => {
                self.phone = phone;
                self.recall(&fingerprint);
                self.remote.connected(fingerprint);
                self.waiting = None;
                self.host_name = host_name;
                self.update_title();
            }
            UiEvent::Monitors(list) => {
                self.monitors = list;
                self.overlay_dirty = true;
            }
            UiEvent::Stream { monitor, codec, width, height, fps } => {
                self.current_monitor = Some(monitor);
                self.stream_size = (width.max(1), height.max(1));
                let screen = if self.phone { "Phone".into() } else { format!("Monitor {}", monitor + 1) };
                self.stream_desc = format!("{screen} - {width}x{height} - {codec:?} - {fps} fps target");
                self.frame_interval = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
                self.overlay_dirty = true;
                self.update_title();
            }
            UiEvent::Audio(enabled) => {
                self.audio_enabled = enabled;
                self.overlay_dirty = true;
            }
            UiEvent::Frame => {
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            UiEvent::Access { system_keys, ctrl_alt_del, view_only } => {
                self.view_only = view_only;
                self.update_title();
                self.ctrl_alt_del = ctrl_alt_del;
                syskeys::set_enabled(system_keys && self.send_system_keys);
                self.overlay_dirty = true;
            }
            UiEvent::InputAccess(keyboard, mouse) => {
                self.allowed = (keyboard, mouse);
                self.overlay_dirty = true;
                self.update_title();
            }
            UiEvent::Lock(locked) => {
                self.locked = locked;
                self.overlay_dirty = true;
                self.update_title();
            }
            UiEvent::InputStats { delay_us, stalls, worst_stall_ms } => {
                self.input_stats = Some((delay_us, stalls, worst_stall_ms));
                self.overlay_dirty = true;
            }
            UiEvent::CursorShape(s) => {
                if self.cursor.shapes.len() > 64 {
                    self.cursor.shapes.clear();
                }
                self.cursor.shapes.insert(s.id, s);
            }
            UiEvent::Cursor(c) => {
                self.on_host_cursor(c);
                self.update_title();
            }
            UiEvent::Closed(reason) => {
                self.exit_reason = Some(reason);
                el.exit();
            }
            UiEvent::Transfers => {
                self.overlay_dirty = true;
                if !self.egui_on() {
                    if let Some(r) = self.renderer.as_mut() {
                        r.clear_overlay();
                    }
                }
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
        }
        if self.overlay_dirty && self.egui_on() {
            if let Some(w) = &self.window {
                w.request_redraw();
            }
        }
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        if self.cursor.dirty {
            self.apply_cursor(el);
        }
        // Not left to `redraw`: a minimised window or a still screen has none.
        self.revive(el);
        // Keep overlay stats (and a save's progress) ticking even when the
        // host screen is static; and with smooth pacing, wake when the next
        // waiting frame is due.
        let ticking = (self.overlay_visible || self.transfers.busy()).then(|| self.overlay_built + OVERLAY_TICK);
        let paced = {
            let q = self.slot.lock().unwrap();
            (q.pacing && !q.frames.is_empty() && self.revived.caught_up()).then(|| self.pacer.next.unwrap_or_else(Instant::now))
        };
        let check = Instant::now() + DEVICE_CHECK;
        match ticking.into_iter().chain(paced).min() {
            Some(at) => {
                el.set_control_flow(ControlFlow::WaitUntil(at.min(check)));
                if Instant::now() >= at {
                    if let Some(w) = &self.window {
                        w.request_redraw();
                    }
                }
            }
            None => el.set_control_flow(ControlFlow::WaitUntil(check)),
        }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        // Hotkeys first, so they work whatever has focus inside the window.
        if let WindowEvent::KeyboardInput { event: k, is_synthetic: false, .. } = &event {
            if let (PhysicalKey::Code(code), ElementState::Pressed, false) = (k.physical_key, k.state, k.repeat) {
                if self.hotkey(code) {
                    return;
                }
            }
        }
        // Let the overlay (or the file cards) see events while shown; it
        // swallows the ones over it, the rest go to the host.
        if self.egui_on() {
            if let (Some(w), Some(ov)) = (self.window.clone(), self.overlay.as_mut()) {
                let resp = ov.state.on_window_event(&w, &event);
                if resp.repaint {
                    self.overlay_dirty = true;
                    w.request_redraw();
                }
                // Keys pressed in the menu aren't for the host. It always hears
                // about ones let go, though: it may have them down still (Ctrl
                // and Alt of Ctrl+Alt+O).
                let key = match &event {
                    WindowEvent::KeyboardInput { event: k, .. } => Some(k.state),
                    _ => None,
                };
                let ours = resp.consumed || (key.is_some() && self.overlay_local.takes_keys(&ov.ctx));
                if ours && key != Some(ElementState::Released) {
                    return;
                }
            }
        }
        match event {
            WindowEvent::CloseRequested => el.exit(),
            WindowEvent::Resized(size) => {
                if let Some(r) = self.renderer.as_mut() {
                    r.resize(size.width, size.height);
                }
                self.overlay_dirty = true;
                // The pointer follows the size the stream is drawn at.
                self.cursor.dirty = true;
            }
            WindowEvent::RedrawRequested => {
                if let Err(e) = self.redraw(el) {
                    tracing::warn!("redraw: {e:#}");
                }
            }
            WindowEvent::Focused(focused) => {
                self.focused = focused;
                // Whatever is let go of from here on, this window won't hear.
                if !focused {
                    self.keys.let_go();
                }
                if !focused && self.game_mode {
                    self.set_game_mode(false);
                }
            }
            WindowEvent::CursorEntered { .. } => {
                self.inside = true;
                self.auto_game_mode();
            }
            WindowEvent::CursorLeft { .. } => self.inside = false,
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::CursorMoved { position, .. } if !self.game_mode => {
                if let Some((ox, oy, dw, dh)) = self.viewport() {
                    let x = ((position.x - ox) / dw) as f32;
                    let y = ((position.y - oy) / dh) as f32;
                    if (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y) {
                        self.pointer.set_abs(x, y);
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let button = match button {
                    winit::event::MouseButton::Left => MouseButton::Left,
                    winit::event::MouseButton::Right => MouseButton::Right,
                    winit::event::MouseButton::Middle => MouseButton::Middle,
                    winit::event::MouseButton::Back => MouseButton::Back,
                    winit::event::MouseButton::Forward => MouseButton::Forward,
                    _ => return,
                };
                self.send(InputEvent::MouseButton { button, pressed: state == ElementState::Pressed });
                // Clicking into the window while a game has the host's mouse
                // takes the mouse again (focus loss gave it back).
                if state == ElementState::Pressed {
                    self.inside = true;
                    self.auto_game_mode();
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x, y),
                    MouseScrollDelta::PixelDelta(p) => ((p.x / 40.0) as f32, (p.y / 40.0) as f32),
                };
                self.send(InputEvent::Scroll { dx, dy });
            }
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. } => {
                let PhysicalKey::Code(code) = event.physical_key else { return };
                if self.phone && event.state == ElementState::Pressed {
                    // Characters as this keyboard's layout has them: a phone
                    // has no layout of its own.
                    let m = self.modifiers;
                    let shortcut = m.super_key() || m.control_key() != m.alt_key();
                    if let Some(text) = event.text.as_ref().filter(|t| !shortcut && !t.chars().any(char::is_control)) {
                        text.chars().for_each(|c| self.send(InputEvent::Text(c)));
                        return;
                    }
                }
                // A computer makes its own auto-repeat; a phone doesn't.
                let modifier = matches!(code, KeyCode::ShiftLeft | KeyCode::ShiftRight | KeyCode::ControlLeft | KeyCode::ControlRight | KeyCode::AltLeft | KeyCode::AltRight);
                if event.repeat && (!self.phone || modifier) {
                    return;
                }
                if let Some(key) = crate::keys::to_hid(code) {
                    self.send(InputEvent::Key { key, pressed: event.state == ElementState::Pressed });
                }
            }
            _ => {}
        }
    }

    fn device_event(&mut self, _el: &ActiveEventLoop, _id: DeviceId, event: DeviceEvent) {
        // Only where the raw mouse thread isn't doing this already.
        if let (true, false, DeviceEvent::MouseMotion { delta: (dx, dy) }) = (self.game_mode, self.raw_mouse, event) {
            self.pointer.add_rel(dx, dy);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_wait_for_the_decoder_after_a_new_device() {
        let r = Revivals::default();
        assert!(r.caught_up() && r.behind().is_none());
        r.window_did();
        assert!(!r.caught_up());
        let first = r.behind().unwrap();
        // Lost again while the decoder was starting: it has to do it once more.
        r.window_did();
        r.decoder_did(first);
        assert!(!r.caught_up());
        r.decoder_did(r.behind().unwrap());
        assert!(r.caught_up() && r.behind().is_none());
    }
}
