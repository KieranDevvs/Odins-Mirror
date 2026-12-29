//! Windows per-application capture via WASAPI *process loopback*
//! (Windows 10 2004 / build 19041 or newer).
//!
//! Process loopback captures one process tree per stream, so we:
//! 1. enumerate audio sessions on every active output device to learn which
//!    processes make sound,
//! 2. pick the allowed ones with [`select_targets`],
//! 3. open one capture stream per target tree,
//! 4. mix them into 10 ms frames.
//! This repeats every second, so apps that start or stop are picked up.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use om_proto::AUDIO_SAMPLE_RATE;
use windows::core::{implement, Interface};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemAlloc, BLOB, CLSCTX_ALL, COINIT_MULTITHREADED};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;

use crate::codec::FRAME_LEN;
use crate::filter::{select_targets, ProcInfo};
use crate::{AudioApp, CaptureControl, FrameSink};

/// Per-source backlog cap: anything older is dropped so latency can't grow.
const MAX_BACKLOG: usize = FRAME_LEN * 10;

struct Source {
    pid: u32,
    queue: Mutex<VecDeque<f32>>,
    stop: AtomicBool,
    failed: AtomicBool,
}

pub fn spawn(ctl: Arc<CaptureControl>, mut sink: FrameSink) -> Result<()> {
    let sources: Arc<Mutex<Vec<Arc<Source>>>> = Arc::default();

    // ---- mixer: one 10 ms frame per tick
    {
        let sources = sources.clone();
        let ctl = ctl.clone();
        std::thread::Builder::new().name("om-audio-mix".into()).spawn(move || {
            let tick = Duration::from_millis(10);
            let mut next = Instant::now();
            let mut mix = vec![0.0f32; FRAME_LEN];
            loop {
                next += tick;
                let now = Instant::now();
                if next > now {
                    std::thread::sleep(next - now);
                } else if now - next > tick * 10 {
                    next = now; // stalled (e.g. debugger); don't burst to catch up
                }
                if !ctl.is_active() {
                    ctl.wait_until_active();
                    next = Instant::now();
                    continue;
                }
                mix.fill(0.0);
                for src in sources.lock().unwrap().iter() {
                    let mut q = src.queue.lock().unwrap();
                    let n = q.len().min(FRAME_LEN);
                    for (m, s) in mix.iter_mut().zip(q.drain(..n)) {
                        *m += s;
                    }
                }
                for m in &mut mix {
                    *m = m.clamp(-1.0, 1.0);
                }
                sink(&mix);
            }
        })?;
    }

    // ---- engine: track sessions and (re)target captures
    std::thread::Builder::new().name("om-audio-engine".into()).spawn(move || {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let self_pid = std::process::id();
        let mut seen = 0;
        loop {
            if let Err(e) = refresh(&ctl, &sources, self_pid) {
                *ctl.status.lock().unwrap() = format!("audio error: {e:#}");
                tracing::warn!("audio refresh: {e:#}");
            }
            ctl.rest(Duration::from_secs(1), &mut seen);
        }
    })?;
    Ok(())
}

fn refresh(ctl: &CaptureControl, sources: &Mutex<Vec<Arc<Source>>>, self_pid: u32) -> Result<()> {
    let sessions = enumerate_sessions()?;
    let procs = snapshot_processes()?;
    let filter = ctl.filter.read().unwrap().clone();
    let active = ctl.is_active();
    let pids: Vec<u32> = sessions.keys().copied().collect();
    let sel = if active { select_targets(&filter, &pids, &procs, self_pid) } else { Default::default() };

    // Reconcile running captures with the selection.
    {
        let mut srcs = sources.lock().unwrap();
        srcs.retain(|s| {
            let keep = sel.targets.contains(&s.pid) && !s.failed.load(Ordering::Relaxed);
            if !keep {
                s.stop.store(true, Ordering::Relaxed);
            }
            keep
        });
        for &pid in &sel.targets {
            if srcs.iter().any(|s| s.pid == pid) {
                continue;
            }
            let src = Arc::new(Source {
                pid,
                queue: Mutex::new(VecDeque::with_capacity(MAX_BACKLOG)),
                stop: AtomicBool::new(false),
                failed: AtomicBool::new(false),
            });
            let s = src.clone();
            let name = procs.get(&pid).map(|p| p.name.clone()).unwrap_or_default();
            tracing::info!("audio: capturing {name} (pid {pid})");
            std::thread::Builder::new().name(format!("om-audio-{pid}")).spawn(move || {
                if let Err(e) = capture_process(&s) {
                    tracing::warn!("audio capture of pid {} failed: {e:#}", s.pid);
                    s.failed.store(true, Ordering::Relaxed);
                }
            })?;
            srcs.push(src);
        }
    }

    // Publish the app list for the GUI (one row per process with a session).
    let covered = |pid: u32| {
        sel.targets.contains(&pid) || crate::filter::ancestors(pid, &procs).iter().any(|a| sel.targets.contains(a))
    };
    let mut apps: Vec<AudioApp> = sessions
        .iter()
        .filter(|(&pid, _)| {
            let me = procs.get(&self_pid).map(|p| crate::filter::normalise(&p.name));
            let name = procs.get(&pid).map(|p| crate::filter::normalise(&p.name));
            pid != 0 && pid != self_pid && (me.is_none() || name != me)
        })
        .map(|(&pid, &playing)| AudioApp {
            pid,
            name: procs.get(&pid).map(|p| p.name.clone()).unwrap_or_else(|| format!("pid {pid}")),
            playing,
            captured: covered(pid),
        })
        .collect();
    apps.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.pid.cmp(&b.pid)));
    *ctl.apps.lock().unwrap() = apps;

    let mut status = if !active {
        "idle (no viewers, or audio disabled)".to_string()
    } else {
        format!("capturing {} app(s)", sel.targets.len())
    };
    if !sel.blocked.is_empty() {
        let names: Vec<_> = sel.blocked.iter().filter_map(|p| procs.get(p)).map(|p| p.name.as_str()).collect();
        status.push_str(&format!(
            "; not capturing {} because an excluded app runs inside it",
            names.join(", ")
        ));
    }
    *ctl.status.lock().unwrap() = status;
    Ok(())
}

/// pid -> currently playing, across all active output devices.
fn enumerate_sessions() -> Result<HashMap<u32, bool>> {
    let mut out = HashMap::new();
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let collection = devices.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        for i in 0..collection.GetCount()? {
            let Ok(device) = collection.Item(i) else { continue };
            let Ok(mgr) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
            let Ok(list) = mgr.GetSessionEnumerator() else { continue };
            for j in 0..list.GetCount()? {
                let Ok(ctl) = list.GetSession(j) else { continue };
                let Ok(state) = ctl.GetState() else { continue };
                if state == AudioSessionStateExpired {
                    continue;
                }
                let Ok(ctl2) = ctl.cast::<IAudioSessionControl2>() else { continue };
                // System sounds live in a shared session we can't target.
                if ctl2.IsSystemSoundsSession().0 == 0 {
                    continue;
                }
                let Ok(pid) = ctl2.GetProcessId() else { continue };
                *out.entry(pid).or_insert(false) |= state == AudioSessionStateActive;
            }
        }
    }
    Ok(out)
}

fn snapshot_processes() -> Result<HashMap<u32, ProcInfo>> {
    let mut out = HashMap::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?;
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        if Process32FirstW(snap, &mut e).is_ok() {
            loop {
                let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
                let name = String::from_utf16_lossy(&e.szExeFile[..len]);
                out.insert(e.th32ProcessID, ProcInfo { pid: e.th32ProcessID, parent: e.th32ParentProcessID, name });
                if Process32NextW(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    Ok(out)
}

// ---------------------------------------------------------------- capture

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct ActivationDone(Mutex<Option<mpsc::Sender<()>>>);

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationDone_Impl {
    fn ActivateCompleted(&self, _op: windows_core::Ref<IActivateAudioInterfaceAsyncOperation>) -> windows_core::Result<()> {
        tracing::debug!("activation callback");
        if let Some(tx) = self.0.lock().unwrap().take() {
            let _ = tx.send(());
        }
        Ok(())
    }
}

fn activate_process_loopback(pid: u32) -> Result<IAudioClient> {
    let params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    // The blob must be CoTaskMemAlloc'd: the activation operation frees it with
    // PropVariantClear when it's released (a stack pointer here corrupts the heap).
    let blob = unsafe {
        let p = CoTaskMemAlloc(std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>()) as *mut AUDIOCLIENT_ACTIVATION_PARAMS;
        if p.is_null() {
            bail!("out of memory");
        }
        p.write(params);
        p
    };
    let prop = PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                        pBlobData: blob as *mut u8,
                    },
                },
            }),
        },
    };
    let (tx, rx) = mpsc::channel();
    let handler: IActivateAudioInterfaceCompletionHandler = ActivationDone(Mutex::new(Some(tx))).into();
    unsafe {
        let op = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&prop),
            &handler,
        )
        .context("ActivateAudioInterfaceAsync (needs Windows 10 2004+)")?;
        tracing::debug!("activation requested");
        rx.recv_timeout(Duration::from_secs(5)).map_err(|_| anyhow!("audio activation timed out"))?;
        tracing::debug!("activation signalled");
        let mut hr = windows_core::HRESULT(0);
        let mut unk = None;
        op.GetActivateResult(&mut hr, &mut unk)?;
        tracing::debug!("activate result {hr:?}, iface {}", unk.is_some());
        hr.ok().context("process loopback activation")?;
        Ok(unk.ok_or_else(|| anyhow!("no audio client"))?.cast()?)
    }
}

fn capture_process(src: &Source) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        tracing::debug!("pid {}: activating", src.pid);
        let client = activate_process_loopback(src.pid)?;
        tracing::debug!("pid {}: activated", src.pid);
        // Process loopback doesn't support GetMixFormat: ask for 48 kHz stereo
        // float and let Windows convert.
        let fmt = WAVEFORMATEX {
            wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
            nChannels: 2,
            nSamplesPerSec: AUDIO_SAMPLE_RATE,
            nAvgBytesPerSec: AUDIO_SAMPLE_RATE * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
            200_000, // 20 ms, in 100 ns units
            0,
            &fmt,
            None,
        )?;
        let event: HANDLE = CreateEventW(None, false, false, None)?;
        client.SetEventHandle(event)?;
        tracing::debug!("pid {}: initialized", src.pid);
        let capture: IAudioCaptureClient = client.GetService()?;
        client.Start()?;

        let result = (|| {
            while !src.stop.load(Ordering::Relaxed) {
                if WaitForSingleObject(event, 100) != WAIT_OBJECT_0 {
                    continue;
                }
                loop {
                    let packet = capture.GetNextPacketSize()?;
                    if packet == 0 {
                        break;
                    }
                    let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                    capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                    let n = frames as usize * 2;
                    {
                        let mut q = src.queue.lock().unwrap();
                        if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                            q.extend(std::iter::repeat_n(0.0, n));
                        } else {
                            q.extend(std::slice::from_raw_parts(data as *const f32, n));
                        }
                        if q.len() > MAX_BACKLOG {
                            let drop = q.len() - MAX_BACKLOG / 2;
                            q.drain(..drop);
                        }
                    }
                    capture.ReleaseBuffer(frames)?;
                }
            }
            anyhow::Ok(())
        })();
        let _ = client.Stop();
        let _ = CloseHandle(event);
        result
    }
}

pub fn check_supported() -> Result<()> {
    // Build 19041 introduced process loopback.
    let v = windows_version_build();
    if v != 0 && v < 19041 {
        bail!("per-app audio capture needs Windows 10 version 2004 (build 19041) or newer; this is build {v}");
    }
    Ok(())
}

fn windows_version_build() -> u32 {
    // RtlGetVersion would be exact; the registry value is good enough here.
    std::process::Command::new("cmd")
        .args(["/C", "ver"])
        .output()
        .ok()
        .and_then(|o| {
            let s = String::from_utf8_lossy(&o.stdout).to_string();
            s.split('.').nth(2).and_then(|b| b.trim_end_matches([']', '\r', '\n', ' ']).parse().ok())
        })
        .unwrap_or(0)
}
