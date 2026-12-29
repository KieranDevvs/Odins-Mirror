//! macOS per-application capture via ScreenCaptureKit (macOS 13 Ventura+).
//!
//! ScreenCaptureKit filters audio by application natively, so the filter maps
//! directly onto an `SCContentFilter`:
//! - exclude mode: `excludingApplications:` = listed apps (+ other Odin's Mirror instances);
//! - include mode: `includingApplications:` = listed apps.
//! The stream's own (tiny, 2×2 at 1 fps) video is ignored; only audio is used.
//! Needs the Screen Recording permission (System Settings > Privacy & Security).

use std::collections::VecDeque;
use std::ptr::{self, NonNull};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass};
use objc2_core_audio_types::{AudioBuffer, AudioBufferList};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{CMBlockBuffer, CMSampleBuffer, CMTime, CMTimeFlags};
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCRunningApplication, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamOutput,
    SCStreamOutputType, SCWindow,
};

use crate::codec::FRAME_LEN;
use crate::filter::{normalise, FilterMode};
use crate::{AudioApp, CaptureControl, FrameSink};

const MAX_BACKLOG: usize = FRAME_LEN * 10;

struct Shared {
    queue: Mutex<VecDeque<f32>>,
}

// ---------------------------------------------------------------- output delegate

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "OdinsMirrorAudioOutput"]
    #[ivars = Arc<Shared>]
    struct AudioOutput;

    unsafe impl NSObjectProtocol for AudioOutput {}

    unsafe impl SCStreamOutput for AudioOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        unsafe fn did_output_sample_buffer(
            &self,
            _stream: &SCStream,
            sample_buffer: &CMSampleBuffer,
            kind: SCStreamOutputType,
        ) {
            if kind == SCStreamOutputType::Audio {
                push_samples(self.ivars(), sample_buffer);
            }
        }
    }
);

impl AudioOutput {
    fn new(shared: Arc<Shared>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(shared);
        unsafe { msg_send![super(this), init] }
    }
}

/// Room for a stereo, non-interleaved AudioBufferList (one buffer per channel).
#[repr(C)]
struct StereoBufferList {
    list: AudioBufferList,
    extra: AudioBuffer,
}

fn push_samples(shared: &Shared, sb: &CMSampleBuffer) {
    unsafe {
        let mut abl = StereoBufferList {
            list: AudioBufferList {
                mNumberBuffers: 0,
                mBuffers: [AudioBuffer { mNumberChannels: 0, mDataByteSize: 0, mData: ptr::null_mut() }],
            },
            extra: AudioBuffer { mNumberChannels: 0, mDataByteSize: 0, mData: ptr::null_mut() },
        };
        let mut block: *mut CMBlockBuffer = ptr::null_mut();
        let status = sb.audio_buffer_list_with_retained_block_buffer(
            ptr::null_mut(),
            &mut abl.list,
            std::mem::size_of::<StereoBufferList>(),
            None,
            None,
            0,
            &mut block,
        );
        // Owns the sample memory until we're done reading it.
        let _block = NonNull::new(block).map(|b| CFRetained::from_raw(b));
        if status != 0 {
            return;
        }
        let bufs: &[AudioBuffer] = std::slice::from_raw_parts(abl.list.mBuffers.as_ptr(), abl.list.mNumberBuffers as usize);
        let as_f32 = |b: &AudioBuffer| -> &[f32] {
            if b.mData.is_null() {
                &[]
            } else {
                std::slice::from_raw_parts(b.mData as *const f32, b.mDataByteSize as usize / 4)
            }
        };
        let mut q = shared.queue.lock().unwrap();
        match bufs {
            // Planar stereo (what ScreenCaptureKit delivers): interleave.
            [l, r] => {
                for (a, b) in as_f32(l).iter().zip(as_f32(r)) {
                    q.push_back(*a);
                    q.push_back(*b);
                }
            }
            // Already interleaved stereo, or mono (duplicate to both channels).
            [one] if one.mNumberChannels == 2 => q.extend(as_f32(one)),
            [one] => {
                for s in as_f32(one) {
                    q.push_back(*s);
                    q.push_back(*s);
                }
            }
            _ => {}
        }
        if q.len() > MAX_BACKLOG {
            let drop = q.len() - MAX_BACKLOG / 2;
            q.drain(..drop);
        }
    }
}

// ---------------------------------------------------------------- engine

/// Wrapper so ScreenCaptureKit objects can cross from completion-handler threads.
struct SendBox<T>(T);
unsafe impl<T> Send for SendBox<T> {}

fn shareable_content() -> Result<Retained<SCShareableContent>> {
    let (tx, rx) = mpsc::channel::<Result<SendBox<Retained<SCShareableContent>>, String>>();
    let tx = Mutex::new(Some(tx));
    let block = RcBlock::new(move |content: *mut SCShareableContent, err: *mut NSError| {
        let Some(tx) = tx.lock().unwrap().take() else { return };
        let r = match unsafe { Retained::retain(content) } {
            Some(c) => Ok(SendBox(c)),
            None => Err(unsafe { err.as_ref() }
                .map(|e| e.localizedDescription().to_string())
                .unwrap_or_else(|| "unknown error".into())),
        };
        let _ = tx.send(r);
    });
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&block) };
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(c)) => Ok(c.0),
        Ok(Err(e)) => bail!("ScreenCaptureKit: {e} (grant Screen Recording permission to this app)"),
        Err(_) => bail!("ScreenCaptureKit didn't answer (Screen Recording permission prompt pending?)"),
    }
}

/// Wait for a ScreenCaptureKit completion handler that reports only an error.
fn completion() -> (RcBlock<dyn Fn(*mut NSError)>, mpsc::Receiver<Result<(), String>>) {
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(Some(tx));
    let block = RcBlock::new(move |err: *mut NSError| {
        if let Some(tx) = tx.lock().unwrap().take() {
            let r = match unsafe { err.as_ref() } {
                Some(e) => Err(e.localizedDescription().to_string()),
                None => Ok(()),
            };
            let _ = tx.send(r);
        }
    });
    (block, rx)
}

/// Canonical name for matching: "Discord Helper (Renderer)" -> "Discord".
fn app_name(app: &SCRunningApplication) -> String {
    let name = unsafe { app.applicationName() }.to_string();
    match name.find(" Helper") {
        Some(i) if i > 0 => name[..i].to_string(),
        _ => name,
    }
}

fn app_names(app: &SCRunningApplication) -> Vec<String> {
    let mut v = vec![app_name(app)];
    // Last component of the bundle id ("com.hnc.Discord" -> "Discord").
    let bundle = unsafe { app.bundleIdentifier() }.to_string();
    if let Some(last) = bundle.rsplit('.').next().filter(|s| !s.is_empty()) {
        v.push(last.to_string());
    }
    v
}

struct Capture {
    stream: Retained<SCStream>,
    _output: Retained<AudioOutput>,
    /// Apps currently in the filter (by pid), to know when to update it.
    key: (FilterMode, Vec<i32>),
}

pub fn check_supported() -> Result<()> {
    // SCStreamConfiguration.capturesAudio arrived in macOS 13.
    let v = std::process::Command::new("sw_vers").arg("-productVersion").output().ok();
    let major: u32 = v
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().split('.').next().and_then(|m| m.parse().ok()))
        .unwrap_or(0);
    if major != 0 && major < 13 {
        bail!("per-app audio capture needs macOS 13 Ventura or newer");
    }
    Ok(())
}

pub fn spawn(ctl: Arc<CaptureControl>, mut sink: FrameSink) -> Result<()> {
    let shared = Arc::new(Shared { queue: Mutex::new(VecDeque::with_capacity(MAX_BACKLOG)) });

    // ---- frame clock: hand out 10 ms frames
    {
        let (shared, ctl) = (shared.clone(), ctl.clone());
        std::thread::Builder::new().name("om-audio-mix".into()).spawn(move || {
            let tick = Duration::from_millis(10);
            let mut next = Instant::now();
            let mut frame = vec![0.0f32; FRAME_LEN];
            loop {
                next += tick;
                let now = Instant::now();
                if next > now {
                    std::thread::sleep(next - now);
                } else if now - next > tick * 10 {
                    next = now;
                }
                if !ctl.is_active() {
                    ctl.wait_until_active();
                    next = Instant::now();
                    continue;
                }
                frame.fill(0.0);
                {
                    let mut q = shared.queue.lock().unwrap();
                    let n = q.len().min(FRAME_LEN);
                    for (f, s) in frame.iter_mut().zip(q.drain(..n)) {
                        *f = s;
                    }
                }
                sink(&frame);
            }
        })?;
    }

    // ---- engine: keep the SCStream's filter in sync with the settings
    std::thread::Builder::new().name("om-audio-engine".into()).spawn(move || {
        let self_pid = std::process::id() as i32;
        let mut capture: Option<Capture> = None;
        let mut seen = 0;
        loop {
            if let Err(e) = refresh(&ctl, &shared, &mut capture, self_pid) {
                *ctl.status.lock().unwrap() = format!("audio error: {e:#}");
                tracing::warn!("audio refresh: {e:#}");
                capture = None;
            }
            ctl.rest(Duration::from_secs(2), &mut seen);
        }
    })?;
    Ok(())
}

fn refresh(ctl: &CaptureControl, shared: &Arc<Shared>, capture: &mut Option<Capture>, self_pid: i32) -> Result<()> {
    let content = shareable_content()?;
    let apps = unsafe { content.applications() };
    let filter = ctl.filter.read().unwrap().clone();
    let active = ctl.is_active();

    let self_name = apps
        .iter()
        .find(|a| unsafe { a.processID() } == self_pid)
        .map(|a| normalise(&app_name(&a)));
    let mut listed: Vec<Retained<SCRunningApplication>> = Vec::new();
    let mut ours: Vec<Retained<SCRunningApplication>> = Vec::new();
    let mut gui = Vec::new();
    for app in apps.iter() {
        let pid = unsafe { app.processID() };
        let names = app_names(&app);
        let is_self = pid == self_pid || self_name.as_ref().is_some_and(|me| names.iter().any(|n| normalise(n) == *me));
        if is_self {
            ours.push(app.clone());
            continue;
        }
        let allowed = filter.allows(names.iter().map(String::as_str));
        if filter.contains_any(&names) {
            listed.push(app.clone());
        }
        gui.push(AudioApp { pid: pid as u32, name: names[0].clone(), playing: false, captured: allowed && active });
    }
    gui.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    gui.dedup_by(|a, b| a.name.eq_ignore_ascii_case(&b.name));
    *ctl.apps.lock().unwrap() = gui;

    if !active {
        if let Some(c) = capture.take() {
            let (done, _rx) = completion();
            unsafe { c.stream.stopCaptureWithCompletionHandler(Some(&done)) };
        }
        *ctl.status.lock().unwrap() = "idle (no viewers, or audio disabled)".into();
        return Ok(());
    }

    let mut members: Vec<Retained<SCRunningApplication>> = listed;
    if filter.mode == FilterMode::Exclude {
        members.extend(ours);
    }
    let mut key_pids: Vec<i32> = members.iter().map(|a| unsafe { a.processID() }).collect();
    key_pids.sort_unstable();
    let key = (filter.mode, key_pids);

    let displays = unsafe { content.displays() };
    let display = displays.firstObject().ok_or_else(|| anyhow!("no display to attach the audio stream to"))?;
    let member_refs: Vec<&SCRunningApplication> = members.iter().map(|a| &**a).collect();
    let app_array = NSArray::from_slice(&member_refs);
    let no_windows = NSArray::<SCWindow>::new();
    let content_filter = unsafe {
        match filter.mode {
            FilterMode::Exclude => SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
                SCContentFilter::alloc(),
                &display,
                &app_array,
                &no_windows,
            ),
            FilterMode::Include => SCContentFilter::initWithDisplay_includingApplications_exceptingWindows(
                SCContentFilter::alloc(),
                &display,
                &app_array,
                &no_windows,
            ),
        }
    };

    match capture {
        Some(c) if c.key == key => {}
        Some(c) => {
            let (done, rx) = completion();
            unsafe { c.stream.updateContentFilter_completionHandler(&content_filter, Some(&done)) };
            if let Ok(Err(e)) = rx.recv_timeout(Duration::from_secs(5)) {
                bail!("update audio filter: {e}");
            }
            c.key = key;
        }
        None => *capture = Some(start(&content_filter, shared, key)?),
    }
    let n = members.len();
    *ctl.status.lock().unwrap() = match filter.mode {
        FilterMode::Exclude => format!("capturing all apps except {n} via ScreenCaptureKit"),
        FilterMode::Include => format!("capturing {n} app(s) via ScreenCaptureKit"),
    };
    Ok(())
}

fn start(filter: &SCContentFilter, shared: &Arc<Shared>, key: (FilterMode, Vec<i32>)) -> Result<Capture> {
    unsafe {
        let config = SCStreamConfiguration::new();
        config.setCapturesAudio(true);
        config.setSampleRate(om_proto::AUDIO_SAMPLE_RATE as _);
        config.setChannelCount(2);
        config.setExcludesCurrentProcessAudio(true);
        // We only want audio; keep the mandatory video as cheap as possible.
        config.setWidth(2);
        config.setHeight(2);
        config.setMinimumFrameInterval(CMTime { value: 1, timescale: 1, flags: CMTimeFlags::Valid, epoch: 0 });
        config.setQueueDepth(3);

        let stream = SCStream::initWithFilter_configuration_delegate(SCStream::alloc(), filter, &config, None);
        let output = AudioOutput::new(shared.clone());
        let queue = DispatchQueue::new("odins-mirror.audio", None);
        stream
            .addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*output),
                SCStreamOutputType::Audio,
                Some(&queue),
            )
            .map_err(|e| anyhow!("add audio output: {}", e.localizedDescription()))?;
        let (done, rx) = completion();
        stream.startCaptureWithCompletionHandler(Some(&done));
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => bail!("start audio capture: {e}"),
            Err(_) => bail!("start audio capture timed out"),
        }
        tracing::info!("audio: ScreenCaptureKit stream started");
        Ok(Capture { stream, _output: output, key })
    }
}
