//! Video pipelines: one capture + encode thread per monitor that at least one
//! client is watching. Started on demand, stopped a few seconds after the last
//! viewer leaves or switches away, and restarted when the monitor layout
//! changes (monitor plugged in/out, resolution or arrangement changed).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use om_input::{Rect, ScreenMap};
use om_proto::{Codec, ColorInfo, FrameHeader, MonitorDesc};
use om_video::{CaptureKind, Captured, EncoderSettings, MonitorInfo};
use tokio::sync::{broadcast, watch, Mutex};

/// The host's clock for frame timestamps and pongs, in microseconds.
pub fn clock_us() -> u64 {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_micros() as u64
}

pub struct Packet {
    pub header: FrameHeader,
    pub data: Vec<u8>,
}

pub struct Pipeline {
    pub stream_id: u32,
    pub monitor: MonitorInfo,
    pub codec: Codec,
    pub color: ColorInfo,
    pub fps: u32,
    pub encoder_name: String,
    pub capture_name: String,
    pub map: ScreenMap,
    pub frames: broadcast::Sender<Arc<Packet>>,
    pub force_keyframe: Arc<AtomicBool>,
    /// Bitrate ceilings from each viewer's connection; the encoder follows the lowest.
    pub rate: Arc<RateLimits>,
    /// Set when the monitor layout changed; the thread stops and viewers re-subscribe.
    retired: Arc<AtomicBool>,
}

/// The encoder's bitrate: the configured one, lowered to what the slowest
/// viewer's connection can carry (see the host's video forwarder).
pub struct RateLimits {
    configured_kbps: AtomicU32,
    per_viewer: std::sync::Mutex<HashMap<u64, u32>>,
}

impl RateLimits {
    pub fn new(configured_kbps: u32) -> Self {
        Self { configured_kbps: AtomicU32::new(configured_kbps), per_viewer: std::sync::Mutex::new(HashMap::new()) }
    }

    /// The bitrate set on the host (changes live from the settings).
    pub fn configured(&self) -> u32 {
        self.configured_kbps.load(Ordering::Relaxed)
    }

    pub fn set_configured(&self, kbps: u32) {
        self.configured_kbps.store(kbps, Ordering::Relaxed);
    }

    pub fn set(&self, viewer: u64, kbps: u32) {
        self.per_viewer.lock().unwrap().insert(viewer, kbps);
    }

    pub fn remove(&self, viewer: u64) {
        self.per_viewer.lock().unwrap().remove(&viewer);
    }

    pub fn effective(&self) -> u32 {
        let lowest = self.per_viewer.lock().unwrap().values().copied().min();
        let configured = self.configured();
        lowest.map_or(configured, |l| l.min(configured))
    }
}

struct Layout {
    monitors: Vec<MonitorInfo>,
    desktop: Rect,
}

pub struct Pipelines {
    /// Capture method and encoder settings for pipelines started from now on.
    settings: RwLock<(CaptureKind, EncoderSettings)>,
    layout: RwLock<Layout>,
    /// Bumped on every layout change; sessions watch it to re-send the monitor list.
    pub generation: watch::Sender<u64>,
    /// Running pipelines, keyed by monitor name (stable across re-enumeration).
    active: Mutex<HashMap<String, Arc<Pipeline>>>,
    next_stream: AtomicU32,
}

/// What identifies a layout: if any of this changes, pipelines restart.
fn same_layout(a: &[MonitorInfo], b: &[MonitorInfo]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| {
            (x.name.as_str(), x.x, x.y, x.width, x.height, x.primary)
                == (y.name.as_str(), y.x, y.y, y.width, y.height, y.primary)
        })
}

/// How many more times a screen's last picture is sent once it goes still.
const SETTLE_FRAMES: u32 = 8;

impl Pipelines {
    pub fn new(capture: CaptureKind, settings: EncoderSettings) -> Result<Arc<Self>> {
        let monitors = om_video::list_monitors()?;
        if monitors.is_empty() {
            anyhow::bail!("no monitors found");
        }
        let desktop = desktop_bounds(&monitors);
        Ok(Arc::new(Self {
            settings: RwLock::new((capture, settings)),
            layout: RwLock::new(Layout { monitors, desktop }),
            generation: watch::channel(0).0,
            active: Mutex::new(HashMap::new()),
            next_stream: AtomicU32::new(1),
        }))
    }

    pub fn default_monitor(&self) -> usize {
        self.layout.read().unwrap().monitors.iter().position(|m| m.primary).unwrap_or(0)
    }

    /// Monitor `index`'s rectangle in desktop pixels (x, y, width, height).
    pub fn monitor_rect(&self, index: usize) -> Option<(i32, i32, u32, u32)> {
        self.layout.read().unwrap().monitors.get(index).map(|m| (m.x, m.y, m.width, m.height))
    }

    /// Current index of the monitor called `name`, if it's still connected.
    pub fn index_of(&self, name: &str) -> Option<usize> {
        self.layout.read().unwrap().monitors.iter().position(|m| m.name == name)
    }

    pub fn descs(&self) -> Vec<MonitorDesc> {
        self.layout
            .read()
            .unwrap()
            .monitors
            .iter()
            .map(|m| MonitorDesc {
                index: m.index as u32,
                name: m.name.clone(),
                width: m.width,
                height: m.height,
                primary: m.primary,
            })
            .collect()
    }

    /// Re-enumerate monitors. On a change, retire every pipeline (their
    /// coordinates and capture targets may be stale) and bump `generation`.
    pub async fn refresh(&self) -> Result<bool> {
        let fresh = tokio::task::spawn_blocking(om_video::list_monitors).await??;
        Ok(self.apply_layout(fresh).await)
    }

    async fn apply_layout(&self, fresh: Vec<MonitorInfo>) -> bool {
        if fresh.is_empty() || same_layout(&self.layout.read().unwrap().monitors, &fresh) {
            return false;
        }
        let names: Vec<_> = fresh.iter().map(|m| format!("{} {}x{}", m.name, m.width, m.height)).collect();
        tracing::info!("monitor layout changed: {}", names.join(", "));
        {
            let mut l = self.layout.write().unwrap();
            l.desktop = desktop_bounds(&fresh);
            l.monitors = fresh;
        }
        for (_, p) in self.active.lock().await.drain() {
            p.retired.store(true, Ordering::Relaxed);
        }
        self.generation.send_modify(|g| *g += 1);
        true
    }

    /// Use new capture/encoder settings without disconnecting anyone. A
    /// bitrate change is followed by the running encoders; anything else
    /// restarts the pipelines and viewers are moved to the new streams (as
    /// after a monitor change), which shows as a short pause. Returns whether
    /// pipelines restarted.
    pub async fn apply_settings(&self, capture: CaptureKind, settings: EncoderSettings) -> bool {
        let restart = {
            let mut cur = self.settings.write().unwrap();
            let old = std::mem::replace(&mut *cur, (capture, settings.clone()));
            old.0 != capture || EncoderSettings { bitrate_kbps: settings.bitrate_kbps, ..old.1 } != settings
        };
        let mut active = self.active.lock().await;
        if !restart {
            for p in active.values() {
                p.rate.set_configured(settings.bitrate_kbps);
            }
            return false;
        }
        tracing::info!(
            "video settings changed ({} fps, {:?} {:?}, capture {:?}); restarting streams",
            settings.fps,
            settings.kind,
            settings.codec,
            capture
        );
        for (_, p) in active.drain() {
            p.retired.store(true, Ordering::Relaxed);
        }
        drop(active);
        self.generation.send_modify(|g| *g += 1);
        true
    }

    /// Pipelines currently running, for the GUI.
    pub async fn running(&self) -> Vec<Arc<Pipeline>> {
        self.active.lock().await.values().cloned().collect()
    }

    /// Get (starting if needed) the pipeline for `index` and subscribe to it.
    pub async fn subscribe(
        self: &Arc<Self>,
        index: usize,
    ) -> Result<(Arc<Pipeline>, broadcast::Receiver<Arc<Packet>>)> {
        let (info, desktop) = {
            let l = self.layout.read().unwrap();
            (l.monitors.get(index).cloned().ok_or_else(|| anyhow!("no monitor #{index}"))?, l.desktop)
        };
        // Held across start-up so two clients asking for the same monitor share one pipeline.
        let mut active = self.active.lock().await;
        if let Some(p) = active.get(&info.name) {
            let rx = p.frames.subscribe();
            p.force_keyframe.store(true, Ordering::Relaxed);
            return Ok((p.clone(), rx));
        }
        let (frames, rx) = broadcast::channel::<Arc<Packet>>(8);
        let force = Arc::new(AtomicBool::new(true));
        let (capture, settings) = self.settings.read().unwrap().clone();
        let rate = Arc::new(RateLimits::new(settings.bitrate_kbps));
        let retired = Arc::new(AtomicBool::new(false));
        let stream_id = self.next_stream.fetch_add(1, Ordering::Relaxed);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        {
            let (frames, force, retired, me, rate) = (frames.clone(), force.clone(), retired.clone(), self.clone(), rate.clone());
            let settings = settings.clone();
            let info = info.clone();
            std::thread::Builder::new().name(format!("om-video-{index}")).spawn(move || {
                video_loop(me, capture, info, settings, stream_id, frames, force, rate, retired, ready_tx)
            })?;
        }
        let ready = ready_rx.await.context("video thread died")??;
        let p = Arc::new(Pipeline {
            stream_id,
            map: ScreenMap { monitor: rect(&ready.monitor), desktop },
            monitor: ready.monitor,
            codec: ready.codec,
            color: ready.color,
            fps: settings.fps,
            encoder_name: ready.encoder_name,
            capture_name: ready.capture_name,
            frames,
            force_keyframe: force,
            rate,
            retired,
        });
        active.insert(info.name, p.clone());
        Ok((p, rx))
    }
}

struct Ready {
    monitor: MonitorInfo,
    codec: Codec,
    color: ColorInfo,
    encoder_name: String,
    capture_name: String,
}

#[allow(clippy::too_many_arguments)]
fn video_loop(
    pipelines: Arc<Pipelines>,
    capture: CaptureKind,
    info: MonitorInfo,
    settings: EncoderSettings,
    stream_id: u32,
    frames: broadcast::Sender<Arc<Packet>>,
    force_keyframe: Arc<AtomicBool>,
    rate: Arc<RateLimits>,
    retired: Arc<AtomicBool>,
    ready: tokio::sync::oneshot::Sender<Result<Ready>>,
) {
    let index = info.index;
    let name = info.name.clone();
    let setup = (|| {
        let (mut cap, info) = om_video::open_capturer(capture, Some(index), settings.fps)?;
        let (enc, gpu) = open_encoder_for(cap.as_mut(), &settings, info.width, info.height)?;
        tracing::info!(
            "stream {stream_id}: monitor #{index} {} {}x{} @ {} fps, {} kbps | {} | {}{}",
            info.name,
            info.width,
            info.height,
            settings.fps,
            settings.bitrate_kbps,
            cap.name(),
            enc.name(),
            if gpu { " | frames stay on the GPU" } else { "" }
        );
        anyhow::Ok((cap, enc, info, gpu))
    })();
    let (mut cap, mut enc, info, gpu) = match setup {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let codec = enc.codec();
    let (mon_x, mon_y) = (info.x, info.y);
    let _ = ready.send(Ok(Ready {
        monitor: info,
        codec,
        color: enc.color(),
        encoder_name: enc.name(),
        capture_name: cap.name().to_string(),
    }));
    let mut settings = EncoderSettings { codec, ..settings };

    let interval = Duration::from_secs_f64(1.0 / settings.fps.max(1) as f64);
    let mut next = Instant::now();
    let mut idle_since: Option<Instant> = None;
    let mut seq = 0u64;
    let mut settle = 0u32;
    let mut enc_dims = (0u32, 0u32);
    let mut stats = Stats::new(stream_id);
    // UAC prompts and the lock screen: frames come from the system helper.
    let mut secure = SecureView::default();
    loop {
        if retired.load(Ordering::Relaxed) {
            tracing::info!("stream {stream_id}: monitor layout or video settings changed; stopped");
            return;
        }
        if frames.receiver_count() == 0 {
            let since = *idle_since.get_or_insert_with(Instant::now);
            if since.elapsed() > Duration::from_secs(3) {
                // Re-check under the lock so a subscriber can't sneak in.
                let mut active = pipelines.active.blocking_lock();
                if frames.receiver_count() == 0 {
                    if active.get(&name).is_some_and(|p| p.stream_id == stream_id) {
                        active.remove(&name);
                    }
                    tracing::info!("stream {stream_id}: no viewers; stopped");
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
            next = Instant::now();
            continue;
        }
        idle_since = None;
        // Capture on a steady clock. (Waking on every present instead was
        // measured: no less latency, since the compositor presents at the
        // monitor's refresh rate anyway, and fewer frames.)
        let now = Instant::now();
        if now < next {
            std::thread::sleep(next - now);
        }
        next += interval;
        if Instant::now() > next + interval * 4 {
            next = Instant::now();
        }

        let t0 = Instant::now();
        let force = force_keyframe.load(Ordering::Relaxed);
        let got = cap.capture().map(|c| matches!(c, Captured::New(_)));
        let new = match got {
            Ok(new) => {
                if secure.leave() {
                    tracing::info!("stream {stream_id}: back on the normal desktop");
                    force_keyframe.store(true, Ordering::Relaxed);
                }
                new
            }
            Err(e) => {
                // The secure desktop (UAC prompt, lock screen) can't be
                // captured from here; the system helper can, if allowed.
                if let Some(f) = secure.frame(mon_x, mon_y) {
                    let dims = (f.width & !1, f.height & !1);
                    if dims != enc_dims {
                        match reopen_encoder(cap.as_ref(), gpu, &settings, f.width, f.height) {
                            Ok(e) => enc = e,
                            Err(e) => {
                                tracing::warn!("encoder for the secure desktop: {e:#}");
                                std::thread::sleep(Duration::from_millis(500));
                                continue;
                            }
                        }
                        enc_dims = dims;
                        force_keyframe.store(true, Ordering::Relaxed);
                    }
                    let force = force_keyframe.swap(false, Ordering::Relaxed);
                    let captured_us = clock_us();
                    match secure.encode(cap.as_ref(), enc.as_mut(), gpu, &f, force) {
                        Ok(Some(encoded)) => {
                            let header = FrameHeader {
                                stream_id,
                                seq,
                                capture_us: captured_us,
                                keyframe: encoded.keyframe,
                                width: dims.0,
                                height: dims.1,
                            };
                            seq += 1;
                            let _ = frames.send(Arc::new(Packet { header, data: encoded.data }));
                        }
                        Ok(None) => {}
                        Err(e) => tracing::warn!("encode secure desktop frame: {e:#}"),
                    }
                    continue;
                }
                if secure.should_log() {
                    tracing::warn!("capture failed: {e:#}");
                }
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
        };
        let t1 = Instant::now();
        // Decoders may hold a frame until more come (phones' do), so when the
        // screen goes still, its last picture is sent a few times more.
        settle = if new || force { SETTLE_FRAMES } else { settle.saturating_sub(1) };
        // When the frame was really on screen: the present time if the API
        // gives it, else when we started capturing.
        let presented = cap.presented_at().filter(|_| new).unwrap_or(t0);
        let captured_us = clock_us().saturating_sub(t1.saturating_duration_since(presented).as_micros() as u64);
        let frame = match cap.last() {
            Some(f) if new || force || settle > 0 => f,
            _ => continue,
        };
        let dims = (frame.width & !1, frame.height & !1);
        if enc_dims != (0, 0) && dims != enc_dims {
            tracing::info!("stream {stream_id}: resolution changed to {}x{}; reopening encoder", dims.0, dims.1);
            match reopen_encoder(cap.as_ref(), gpu, &settings, frame.width, frame.height) {
                Ok(e) => enc = e,
                Err(e) => {
                    tracing::error!("reopen encoder: {e:#}");
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }
            }
            force_keyframe.store(true, Ordering::Relaxed);
        }
        enc_dims = dims;

        // Follow the viewers' connections: lower the bitrate when one can't keep
        // up, back towards the configured rate as it recovers.
        let want = rate.effective();
        if want != settings.bitrate_kbps {
            let from = settings.bitrate_kbps;
            if enc.set_bitrate(want) {
                settings.bitrate_kbps = want;
                tracing::info!("stream {stream_id}: bitrate {from} -> {want} kbps");
            } else if want < from || want >= from + from / 4 {
                // Reopening costs a keyframe: follow drops at once, rises in big steps.
                settings.bitrate_kbps = want;
                match reopen_encoder(cap.as_ref(), gpu, &settings, frame.width, frame.height) {
                    Ok(e) => {
                        enc = e;
                        force_keyframe.store(true, Ordering::Relaxed);
                        tracing::info!("stream {stream_id}: bitrate {from} -> {want} kbps (encoder reopened)");
                    }
                    Err(e) => tracing::warn!("reopen encoder at {want} kbps: {e:#}"),
                }
            }
        }
        let force = force_keyframe.swap(false, Ordering::Relaxed);
        let result = if gpu { encode_gpu(cap.as_ref(), enc.as_mut(), force) } else { enc.encode(frame, force) };
        let encoded = match result {
            Ok(Some(e)) => e,
            Ok(None) => continue,
            Err(e) => {
                tracing::warn!("encode failed: {e:#}");
                continue;
            }
        };
        stats.add(t1.saturating_duration_since(presented), t1.elapsed(), encoded.data.len());
        let header = FrameHeader {
            stream_id,
            seq,
            capture_us: captured_us,
            keyframe: encoded.keyframe,
            width: dims.0,
            height: dims.1,
        };
        seq += 1;
        let _ = frames.send(Arc::new(Packet { header, data: encoded.data }));
    }
}

/// Shows the secure desktop (UAC prompts, lock screen) through the system
/// helper while ordinary capture can't see it, if the host allows it.
#[derive(Default)]
struct SecureView {
    on: bool,
    #[cfg(windows)]
    upload: om_video::TextureUpload,
    last_log: Option<Instant>,
}

impl SecureView {
    fn frame(&mut self, x: i32, y: i32) -> Option<om_video::Frame> {
        if !crate::host::access::get().secure_desktop {
            return None;
        }
        let f = crate::helper::secure_frame(x, y)?;
        if !self.on {
            tracing::info!("showing the secure desktop (UAC prompt or lock screen) through the system helper");
            self.on = true;
            crate::host::access::set_secure_active(true);
        }
        Some(f)
    }

    /// True if it was showing the secure desktop.
    fn leave(&mut self) -> bool {
        let was = std::mem::take(&mut self.on);
        if was {
            crate::host::access::set_secure_active(false);
        }
        was
    }

    /// Capture errors repeat every frame; log them at most every 10 s.
    fn should_log(&mut self) -> bool {
        let due = self.last_log.is_none_or(|t| t.elapsed() > Duration::from_secs(10));
        if due {
            self.last_log = Some(Instant::now());
        }
        due
    }

    fn encode(
        &mut self,
        cap: &dyn om_video::Capturer,
        enc: &mut dyn om_video::VideoEncoder,
        gpu: bool,
        f: &om_video::Frame,
        force: bool,
    ) -> Result<Option<om_video::EncodedFrame>> {
        #[cfg(windows)]
        if gpu {
            let dev = cap.d3d11_device().ok_or_else(|| anyhow!("capture device gone"))?;
            let tex = self.upload.upload(&dev, f)?;
            return enc.encode_texture(tex, force);
        }
        let _ = (cap, gpu);
        enc.encode(f, force)
    }
}

/// Open an encoder for this capturer: on Windows, one that takes the captured
/// GPU textures directly if possible (the image never goes through CPU
/// memory), otherwise one fed CPU frames. Returns whether frames stay on the GPU.
fn open_encoder_for(
    cap: &mut dyn om_video::Capturer,
    s: &EncoderSettings,
    w: u32,
    h: u32,
) -> Result<(Box<dyn om_video::VideoEncoder>, bool)> {
    #[cfg(not(windows))]
    let _ = &cap;
    #[cfg(windows)]
    {
        use om_video::EncoderKind;
        // ODINS_MIRROR_CPU_FRAMES=1 forces the CPU path (troubleshooting drivers).
        let allowed = std::env::var_os("ODINS_MIRROR_CPU_FRAMES").is_none();
        if allowed && matches!(s.kind, EncoderKind::Auto | EncoderKind::Nvenc | EncoderKind::Amf) {
            if let Some(dev) = cap.d3d11_device() {
                match om_video::open_encoder_d3d11(s, w, h, &dev) {
                    Ok(e) => {
                        cap.set_gpu_output(true);
                        return Ok((e, true));
                    }
                    // e.g. the monitor is on a different GPU from the encoder.
                    Err(e) => tracing::info!("GPU frame hand-off unavailable ({e:#}); using CPU frames"),
                }
            }
        }
        cap.set_gpu_output(false);
    }
    Ok((om_video::open_encoder(s, w, h)?, false))
}

/// Reopen in the same mode (resolution or bitrate change).
fn reopen_encoder(
    cap: &dyn om_video::Capturer,
    gpu: bool,
    s: &EncoderSettings,
    w: u32,
    h: u32,
) -> Result<Box<dyn om_video::VideoEncoder>> {
    #[cfg(windows)]
    if gpu {
        let dev = cap.d3d11_device().ok_or_else(|| anyhow!("capture device gone"))?;
        return om_video::open_encoder_d3d11(s, w, h, &dev);
    }
    let _ = (cap, gpu);
    om_video::open_encoder(s, w, h)
}

fn encode_gpu(
    cap: &dyn om_video::Capturer,
    enc: &mut dyn om_video::VideoEncoder,
    force: bool,
) -> Result<Option<om_video::EncodedFrame>> {
    #[cfg(windows)]
    {
        let tex = cap.last_texture().ok_or_else(|| anyhow!("no captured texture yet"))?;
        enc.encode_texture(tex, force)
    }
    #[cfg(not(windows))]
    {
        let _ = (cap, enc, force);
        anyhow::bail!("GPU frames are Windows-only")
    }
}

struct Stats {
    stream_id: u32,
    since: Instant,
    frames: u32,
    bytes: usize,
    capture: Duration,
    encode: Duration,
}

impl Stats {
    fn new(stream_id: u32) -> Self {
        Self { stream_id, since: Instant::now(), frames: 0, bytes: 0, capture: Duration::ZERO, encode: Duration::ZERO }
    }

    fn add(&mut self, capture: Duration, encode: Duration, bytes: usize) {
        self.frames += 1;
        self.bytes += bytes;
        self.capture += capture;
        self.encode += encode;
        let secs = self.since.elapsed().as_secs_f64();
        if secs >= 5.0 {
            let n = self.frames.max(1) as f64;
            tracing::info!(
                "stream {}: {:.1} fps, {:.1} Mbit/s, on screen to captured {:.2} ms, encode {:.2} ms (avg per frame)",
                self.stream_id,
                self.frames as f64 / secs,
                self.bytes as f64 * 8.0 / secs / 1e6,
                self.capture.as_secs_f64() * 1e3 / n,
                self.encode.as_secs_f64() * 1e3 / n,
            );
            *self = Self::new(self.stream_id);
        }
    }
}

fn rect(m: &MonitorInfo) -> Rect {
    Rect { x: m.x as f64, y: m.y as f64, w: m.width as f64, h: m.height as f64 }
}

fn desktop_bounds(all: &[MonitorInfo]) -> Rect {
    let x0 = all.iter().map(|m| m.x).min().unwrap_or(0);
    let y0 = all.iter().map(|m| m.y).min().unwrap_or(0);
    let x1 = all.iter().map(|m| m.x + m.width as i32).max().unwrap_or(1);
    let y1 = all.iter().map(|m| m.y + m.height as i32).max().unwrap_or(1);
    Rect { x: x0 as f64, y: y0 as f64, w: (x1 - x0) as f64, h: (y1 - y0) as f64 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon(index: usize, name: &str, x: i32, primary: bool) -> MonitorInfo {
        MonitorInfo { index, name: name.into(), primary, x, y: 0, width: 2560, height: 1440, scale: 1.0 }
    }

    fn pipelines(monitors: Vec<MonitorInfo>) -> Arc<Pipelines> {
        let desktop = desktop_bounds(&monitors);
        Arc::new(Pipelines {
            settings: RwLock::new((
                CaptureKind::Xcap,
                EncoderSettings { kind: om_video::EncoderKind::Software, codec: Codec::H264, bitrate_kbps: 1, fps: 1 },
            )),
            layout: RwLock::new(Layout { monitors, desktop }),
            generation: watch::channel(0).0,
            active: Mutex::new(HashMap::new()),
            next_stream: AtomicU32::new(1),
        })
    }

    fn fake_pipeline(m: &MonitorInfo) -> Arc<Pipeline> {
        Arc::new(Pipeline {
            stream_id: 7,
            monitor: m.clone(),
            codec: Codec::H264,
            color: ColorInfo { matrix: om_proto::ColorMatrix::Bt601, full_range: false },
            fps: 60,
            encoder_name: String::new(),
            capture_name: String::new(),
            map: ScreenMap { monitor: rect(m), desktop: rect(m) },
            frames: broadcast::channel(1).0,
            force_keyframe: Arc::default(),
            rate: Arc::new(RateLimits::new(1000)),
            retired: Arc::default(),
        })
    }

    #[tokio::test]
    async fn unplugging_a_monitor_retires_pipelines_and_reindexes() {
        let a = mon(0, "DISPLAY2", 0, true);
        let b = mon(1, "DISPLAY1", 2560, false);
        let p = pipelines(vec![a.clone(), b.clone()]);
        let running = fake_pipeline(&b);
        p.active.lock().await.insert(b.name.clone(), running.clone());
        let gen = p.generation.subscribe();

        // Same layout: nothing happens.
        assert!(!p.apply_layout(vec![a.clone(), b.clone()]).await);
        assert!(!running.retired.load(Ordering::Relaxed));

        // DISPLAY2 unplugged: DISPLAY1 is now index 0 and primary.
        let b2 = MonitorInfo { index: 0, primary: true, x: 0, ..b.clone() };
        assert!(p.apply_layout(vec![b2]).await);
        assert!(running.retired.load(Ordering::Relaxed), "old pipeline must stop");
        assert!(p.active.lock().await.is_empty());
        assert!(gen.has_changed().unwrap());
        assert_eq!(p.index_of("DISPLAY1"), Some(0));
        assert_eq!(p.index_of("DISPLAY2"), None);
        assert_eq!(p.default_monitor(), 0);
        assert_eq!(p.descs().len(), 1);
    }

    #[tokio::test]
    async fn bitrate_changes_live_and_other_settings_restart() {
        let a = mon(0, "DISPLAY1", 0, true);
        let p = pipelines(vec![a.clone()]);
        let running = fake_pipeline(&a);
        p.active.lock().await.insert(a.name.clone(), running.clone());
        let gen = p.generation.subscribe();
        let base = p.settings.read().unwrap().1.clone();

        assert!(!p.apply_settings(CaptureKind::Xcap, EncoderSettings { bitrate_kbps: 5000, ..base.clone() }).await);
        assert_eq!(running.rate.configured(), 5000, "running encoder follows the new bitrate");
        assert!(!running.retired.load(Ordering::Relaxed));
        assert!(!gen.has_changed().unwrap());

        assert!(p.apply_settings(CaptureKind::Xcap, EncoderSettings { bitrate_kbps: 5000, fps: 120, ..base }).await);
        assert!(running.retired.load(Ordering::Relaxed), "fps change restarts the stream");
        assert!(p.active.lock().await.is_empty());
        assert!(gen.has_changed().unwrap(), "viewers are told to re-attach");
    }

    #[tokio::test]
    async fn resolution_change_counts_as_layout_change() {
        let a = mon(0, "DISPLAY1", 0, true);
        let p = pipelines(vec![a.clone()]);
        assert!(p.apply_layout(vec![MonitorInfo { width: 1920, height: 1080, ..a }]).await);
    }

    #[tokio::test]
    async fn empty_enumeration_is_ignored() {
        // A transient empty list (e.g. during a mode switch) must not drop everyone.
        let p = pipelines(vec![mon(0, "DISPLAY1", 0, true)]);
        assert!(!p.apply_layout(vec![]).await);
        assert_eq!(p.descs().len(), 1);
    }
}