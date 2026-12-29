//! Linux per-application capture via PipeWire (the default sound server on
//! Fedora, Ubuntu 22.10+, Debian 12+, Arch, openSUSE, Pop!_OS, Mint 22+…).
//!
//! Uses PipeWire's own command-line tools rather than linking libpipewire, so
//! nothing extra is needed at build time:
//! - `pw-dump` lists every app's playback stream (`Stream/Output/Audio`) with
//!   its process id and binary;
//! - one `pw-record --target <stream>` per allowed stream records exactly that
//!   app's output (it keeps playing to the speakers as normal);
//! - the streams are mixed into 10 ms frames.
//!
//! Each recorder is pinned to its stream (`node.dont-reconnect`), so when an
//! app closes its stream the recorder stops instead of falling back to the
//! default source, which would be the microphone.

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use om_proto::AUDIO_SAMPLE_RATE;
use serde_json::Value;

use crate::codec::FRAME_LEN;
use crate::filter::{normalise, ProcInfo};
use crate::{AudioApp, CaptureControl, FrameSink};

const MAX_BACKLOG: usize = FRAME_LEN * 10;

pub fn check_supported() -> Result<()> {
    let ok = |cmd: &str| {
        Command::new(cmd)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    if !ok("pw-dump") || !ok("pw-record") {
        bail!(
            "per-app audio needs PipeWire and its tools (pw-dump, pw-record): install `pipewire-utils` \
             (Fedora/openSUSE), `pipewire-bin` (Debian/Ubuntu) or `pipewire` (Arch). PulseAudio-only systems aren't supported"
        );
    }
    Ok(())
}

/// One app playback stream as reported by `pw-dump`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StreamNode {
    pub serial: u64,
    pub pid: u32,
    /// Names to match against the filter: binary, application.name.
    pub names: Vec<String>,
    pub label: String,
    pub running: bool,
}

/// Parse `pw-dump` JSON into app playback streams.
pub(crate) fn parse_streams(json: &str) -> Result<Vec<StreamNode>> {
    let all: Vec<Value> = serde_json::from_str(json).context("parse pw-dump output")?;
    let mut out = Vec::new();
    for obj in &all {
        if obj.get("type").and_then(Value::as_str) != Some("PipeWire:Interface:Node") {
            continue;
        }
        let Some(info) = obj.get("info") else { continue };
        let props = info.get("props").cloned().unwrap_or(Value::Null);
        if props.get("media.class").and_then(Value::as_str) != Some("Stream/Output/Audio") {
            continue;
        }
        let num = |v: Option<&Value>| -> Option<u64> {
            v.and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
        };
        let Some(serial) = num(props.get("object.serial")).or_else(|| num(obj.get("id"))) else { continue };
        let pid = num(props.get("application.process.id")).unwrap_or(0) as u32;
        let s = |k: &str| props.get(k).and_then(Value::as_str).map(str::to_string);
        let binary = s("application.process.binary");
        let app = s("application.name");
        let names: Vec<String> = [binary.clone(), app.clone()].into_iter().flatten().collect();
        let label = binary.or(app).or_else(|| s("node.name")).unwrap_or_else(|| format!("stream {serial}"));
        let running = info.get("state").and_then(Value::as_str) == Some("running");
        out.push(StreamNode { serial, pid, names, label, running });
    }
    Ok(out)
}

/// Process name (from /proc/<pid>/exe, falling back to comm) and parent.
fn proc_info(pid: u32) -> Option<ProcInfo> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // "pid (comm) state ppid ..." — comm may contain spaces/parens; split at the last ')'.
    let close = stat.rfind(')')?;
    let comm = stat[stat.find('(')? + 1..close].to_string();
    let parent = stat[close + 1..].split_whitespace().nth(1)?.parse().ok()?;
    let name = std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or(comm);
    Some(ProcInfo { pid, parent, name })
}

/// Names of `pid` and its ancestors.
fn chain(pid: u32, cache: &mut HashMap<u32, Option<ProcInfo>>) -> Vec<String> {
    let mut names = Vec::new();
    let mut cur = pid;
    for _ in 0..64 {
        if cur <= 1 {
            break;
        }
        let Some(info) = cache.entry(cur).or_insert_with(|| proc_info(cur)).clone() else { break };
        names.push(info.name);
        if info.parent == cur {
            break;
        }
        cur = info.parent;
    }
    names
}

struct Source {
    serial: u64,
    queue: Mutex<VecDeque<f32>>,
    stop: AtomicBool,
    failed: AtomicBool,
    child: Mutex<Option<Child>>,
}

impl Drop for Source {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.lock().unwrap().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

pub fn spawn(ctl: Arc<CaptureControl>, mut sink: FrameSink) -> Result<()> {
    let sources: Arc<Mutex<Vec<Arc<Source>>>> = Arc::default();

    // ---- mixer
    {
        let (sources, ctl) = (sources.clone(), ctl.clone());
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
                    next = now;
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

    // ---- engine
    std::thread::Builder::new().name("om-audio-engine".into()).spawn(move || {
        let self_pid = std::process::id();
        let self_name = proc_info(self_pid).map(|p| normalise(&p.name));
        let mut seen = 0;
        loop {
            if let Err(e) = refresh(&ctl, &sources, self_pid, self_name.as_deref()) {
                *ctl.status.lock().unwrap() = format!("audio error: {e:#}");
                tracing::warn!("audio refresh: {e:#}");
            }
            ctl.rest(Duration::from_secs(1), &mut seen);
        }
    })?;
    Ok(())
}

fn refresh(
    ctl: &CaptureControl,
    sources: &Mutex<Vec<Arc<Source>>>,
    self_pid: u32,
    self_name: Option<&str>,
) -> Result<()> {
    let out = Command::new("pw-dump").output().context("run pw-dump")?;
    if !out.status.success() {
        bail!("pw-dump failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let streams = parse_streams(&String::from_utf8_lossy(&out.stdout))?;
    let filter = ctl.filter.read().unwrap().clone();
    let active = ctl.is_active();
    let mut cache = HashMap::new();

    let mut apps = Vec::new();
    let mut targets = Vec::new();
    for s in &streams {
        let mut names = s.names.clone();
        names.extend(chain(s.pid, &mut cache));
        let is_self = s.pid == self_pid
            || self_name.is_some_and(|me| names.iter().any(|n| normalise(n) == me));
        if is_self {
            continue;
        }
        let allowed = filter.allows(names.iter().map(String::as_str));
        if allowed && active {
            targets.push(s.serial);
        }
        apps.push(AudioApp { pid: s.pid, name: s.label.clone(), playing: s.running, captured: allowed && active });
    }

    {
        let mut srcs = sources.lock().unwrap();
        srcs.retain(|s| {
            let keep = targets.contains(&s.serial) && !s.failed.load(Ordering::Relaxed);
            if !keep {
                s.stop.store(true, Ordering::Relaxed);
                if let Some(c) = s.child.lock().unwrap().as_mut() {
                    let _ = c.kill();
                }
            }
            keep
        });
        for &serial in &targets {
            if srcs.iter().any(|s| s.serial == serial) {
                continue;
            }
            match start_recorder(serial) {
                Ok(src) => {
                    tracing::info!("audio: capturing stream {serial}");
                    srcs.push(src);
                }
                Err(e) => tracing::warn!("audio: can't record stream {serial}: {e:#}"),
            }
        }
    }

    apps.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    *ctl.apps.lock().unwrap() = apps;
    *ctl.status.lock().unwrap() = if active {
        format!("capturing {} stream(s) via PipeWire", targets.len())
    } else {
        "idle (no viewers, or audio disabled)".into()
    };
    Ok(())
}

fn start_recorder(serial: u64) -> Result<Arc<Source>> {
    let mut child = Command::new("pw-record")
        .args([
            "--target",
            &serial.to_string(),
            "--format",
            "f32",
            "--rate",
            &AUDIO_SAMPLE_RATE.to_string(),
            "--channels",
            "2",
            "--latency",
            "10ms",
            "-P",
            "{ node.dont-reconnect = true node.name = odins-mirror-capture media.role = Production }",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("spawn pw-record")?;
    let mut stdout = child.stdout.take().context("pw-record stdout")?;
    let src = Arc::new(Source {
        serial,
        queue: Mutex::new(VecDeque::with_capacity(MAX_BACKLOG)),
        stop: AtomicBool::new(false),
        failed: AtomicBool::new(false),
        child: Mutex::new(Some(child)),
    });
    let s = src.clone();
    std::thread::Builder::new().name(format!("om-pw-{serial}")).spawn(move || {
        let mut buf = [0u8; 4096];
        let mut carry = Vec::<u8>::with_capacity(4);
        while !s.stop.load(Ordering::Relaxed) {
            let n = match stdout.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            carry.extend_from_slice(&buf[..n]);
            let whole = carry.len() / 4 * 4;
            let mut q = s.queue.lock().unwrap();
            q.extend(carry[..whole].chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])));
            if q.len() > MAX_BACKLOG {
                let drop = q.len() - MAX_BACKLOG / 2;
                q.drain(..drop);
            }
            drop(q);
            carry.drain(..whole);
        }
        s.failed.store(true, Ordering::Relaxed);
    })?;
    Ok(src)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DUMP: &str = r#"[
      {"id": 30, "type": "PipeWire:Interface:Node", "info": {"state": "running", "props": {
        "media.class": "Audio/Sink", "node.name": "alsa_output.pci", "object.serial": 30}}},
      {"id": 81, "type": "PipeWire:Interface:Node", "info": {"state": "running", "props": {
        "media.class": "Stream/Output/Audio", "application.name": "WEBRTC VoiceEngine",
        "application.process.binary": "Discord", "application.process.id": 4242, "object.serial": 812}}},
      {"id": 90, "type": "PipeWire:Interface:Node", "info": {"state": "idle", "props": {
        "media.class": "Stream/Output/Audio", "application.name": "Firefox",
        "application.process.binary": "firefox", "application.process.id": "5151", "object.serial": "901"}}},
      {"id": 95, "type": "PipeWire:Interface:Node", "info": {"state": "running", "props": {
        "media.class": "Stream/Input/Audio", "application.name": "OBS"}}},
      {"id": 2, "type": "PipeWire:Interface:Client", "info": {"props": {}}}
    ]"#;

    #[test]
    fn parses_only_app_playback_streams() {
        let s = parse_streams(DUMP).unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!(s[0], StreamNode {
            serial: 812,
            pid: 4242,
            names: vec!["Discord".into(), "WEBRTC VoiceEngine".into()],
            label: "Discord".into(),
            running: true,
        });
        // Numbers sometimes arrive as strings.
        assert_eq!((s[1].serial, s[1].pid, s[1].running), (901, 5151, false));
    }

    #[test]
    fn discord_voice_stream_matches_discord_filter() {
        let s = parse_streams(DUMP).unwrap();
        let f = crate::AudioFilter::default();
        assert!(!f.allows(s[0].names.iter().map(String::as_str)));
        assert!(f.allows(s[1].names.iter().map(String::as_str)));
    }
}
