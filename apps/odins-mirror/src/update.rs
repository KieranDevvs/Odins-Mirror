//! Updating from GitHub Releases.
//!
//! The installed app (see `setup`) looks at the repository's latest release
//! now and then. When it's newer, the app offers it; on "Update and restart"
//! it downloads this platform's file, checks it against the SHA-256 published
//! next to it (`<file>.sha256`), swaps it in for the running program and
//! starts it. The new copy waits for this one to exit (so they don't both try
//! to share on the same port), then carries on as usual.
//!
//! Copies that aren't installed (a build in `target/`, a setup file) never
//! update themselves.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// The public repository releases come from.
pub const REPO: &str = "KieranDevvs/Odins-Mirror";
/// How often the app looks for a new release.
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

/// The release file for this platform.
pub fn asset_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("Odins-Mirror-Setup-windows-x86_64.exe"),
        ("linux", "x86_64") => Some("odins-mirror-linux-x86_64"),
        ("macos", "aarch64") => Some("odins-mirror-macos-aarch64"),
        ("macos", "x86_64") => Some("odins-mirror-macos-x86_64"),
        _ => None,
    }
}

pub fn current_version() -> semver::Version {
    semver::Version::parse(om_proto::APP_VERSION).unwrap_or_else(|_| semver::Version::new(0, 0, 0))
}

/// Only the installed copy updates itself (`ODINS_MIRROR_UPDATES=1` forces it, for testing).
pub fn applies_here() -> bool {
    crate::setup::is_installed_copy() || std::env::var("ODINS_MIRROR_UPDATES").ok().as_deref() == Some("1")
}

#[derive(Clone, Debug)]
pub struct Release {
    pub version: semver::Version,
    /// The release's page on GitHub ("what's new").
    pub page: String,
    asset_url: String,
    sha_url: String,
    pub size: u64,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    size: u64,
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(30))
        .user_agent(&format!("odins-mirror-updater/{}", om_proto::APP_VERSION))
        .build()
}

/// The latest release, if it's newer than this one and has a file for this platform.
pub fn check() -> Result<Option<Release>> {
    // ODINS_MIRROR_RELEASES_URL: a stand-in for GitHub's "latest release" (testing).
    let url = std::env::var("ODINS_MIRROR_RELEASES_URL").unwrap_or_else(|_| format!("https://api.github.com/repos/{REPO}/releases/latest"));
    let resp = match agent().get(&url).set("Accept", "application/vnd.github+json").call() {
        Ok(r) => r,
        // No releases yet.
        Err(ureq::Error::Status(404, _)) => return Ok(None),
        Err(e) => return Err(anyhow!("{e}")).context("ask GitHub for the latest release"),
    };
    let rel: GhRelease = serde_json::from_reader(resp.into_reader()).context("read the release")?;
    if rel.draft || rel.prerelease {
        return Ok(None);
    }
    let version = semver::Version::parse(rel.tag_name.trim_start_matches('v')).with_context(|| format!("release tag '{}'", rel.tag_name))?;
    if version <= current_version() {
        return Ok(None);
    }
    let Some(name) = asset_name() else { return Ok(None) };
    let file = rel.assets.iter().find(|a| a.name == name);
    let sha = rel.assets.iter().find(|a| a.name == format!("{name}.sha256"));
    let (Some(file), Some(sha)) = (file, sha) else {
        tracing::info!("release {version} has no {name} (or its checksum) yet");
        return Ok(None);
    };
    Ok(Some(Release {
        version,
        page: rel.html_url,
        asset_url: file.browser_download_url.clone(),
        sha_url: sha.browser_download_url.clone(),
        size: file.size,
    }))
}

/// Download the release next to the running program and check it.
/// `progress` counts per mille.
fn download(rel: &Release, progress: &AtomicU32) -> Result<PathBuf> {
    let me = std::env::current_exe()?;
    let expected = {
        let text = agent().get(&rel.sha_url).call().map_err(|e| anyhow!("{e}")).context("download the checksum")?.into_string()?;
        let hex = text.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
        if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("the release's checksum file is malformed");
        }
        hex
    };
    let new = me.with_extension("update");
    let resp = agent().get(&rel.asset_url).call().map_err(|e| anyhow!("{e}")).context("download the update")?;
    let total = resp.header("Content-Length").and_then(|v| v.parse::<u64>().ok()).unwrap_or(rel.size).max(1);
    let mut reader = resp.into_reader();
    let mut out = std::fs::File::create(&new).with_context(|| format!("write {}", new.display()))?;
    let mut hash = Sha256::new();
    let (mut buf, mut done) = (vec![0u8; 256 * 1024], 0u64);
    loop {
        let n = reader.read(&mut buf).context("download the update")?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])?;
        hash.update(&buf[..n]);
        done += n as u64;
        progress.store(((done * 1000) / total).min(1000) as u32, Ordering::Relaxed);
    }
    out.flush()?;
    drop(out);
    let got: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if got != expected {
        let _ = std::fs::remove_file(&new);
        bail!("the download doesn't match the release's checksum; not installing it");
    }
    // A signed release only updates to another signed release.
    if crate::signing::running_is_signed() && !crate::signing::is_signed(&new) {
        let _ = std::fs::remove_file(&new);
        bail!("the download isn't signed with the release key; not installing it");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(new)
}

/// Put `new` in place of the running program and start it. The caller then exits.
fn swap_and_start(new: &Path) -> Result<()> {
    let me = std::env::current_exe()?;
    let old = me.with_extension("old");
    let _ = std::fs::remove_file(&old);
    // Windows can't overwrite a running program but can rename it.
    std::fs::rename(&me, &old).context("move the running program aside")?;
    if let Err(e) = std::fs::rename(new, &me) {
        let _ = std::fs::rename(&old, &me);
        return Err(e).context("put the update in place");
    }
    std::process::Command::new(&me)
        .current_dir(me.parent().unwrap_or(Path::new(".")))
        .env("ODINS_MIRROR_WAIT_PID", std::process::id().to_string())
        .spawn()
        .context("start the new version")?;
    Ok(())
}

/// At start-up: if we're the new version, wait for the old one to exit, then
/// tidy up what it left.
pub fn after_update() {
    if let Some(pid) = std::env::var("ODINS_MIRROR_WAIT_PID").ok().and_then(|p| p.parse::<u32>().ok()) {
        std::env::remove_var("ODINS_MIRROR_WAIT_PID");
        wait_for_exit(pid, Duration::from_secs(30));
        crate::setup::record_version();
        tracing::info!("updated to {}", om_proto::APP_VERSION);
    }
    cleanup_old();
}

/// Delete the previous version's file (it may still be busy for a moment).
pub fn cleanup_old() {
    if let Ok(me) = std::env::current_exe() {
        for ext in ["old", "update"] {
            let p = me.with_extension(ext);
            if p.exists() {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
}

fn wait_for_exit(pid: u32, timeout: Duration) {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
        if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            WaitForSingleObject(h, timeout.as_millis() as u32);
            let _ = windows::Win32::Foundation::CloseHandle(h);
        }
    }
    #[cfg(not(windows))]
    {
        let start = Instant::now();
        while Path::new(&format!("/proc/{pid}")).exists() && start.elapsed() < timeout {
            std::thread::sleep(Duration::from_millis(100));
        }
        // No /proc (macOS): give the old one a moment to let go of the port.
        if !Path::new("/proc").exists() {
            std::thread::sleep(Duration::from_secs(2));
        }
    }
}

// ---------------------------------------------------------------- app side

#[derive(Clone, Debug)]
pub enum State {
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Downloading(Release),
    /// Downloaded and swapped in: the app should exit now.
    Restart,
    Failed(String),
}

enum Cmd {
    Check,
    Install(Release),
}

/// Runs checks and downloads on a background thread for the app window.
pub struct Updater {
    pub state: Arc<Mutex<State>>,
    pub progress: Arc<AtomicU32>,
    tx: mpsc::Sender<Cmd>,
    /// A version the person said "Later" to: not offered again this session.
    pub dismissed: Option<semver::Version>,
}

impl Updater {
    pub fn start(ctx: &egui::Context, auto: bool) -> Self {
        let state = Arc::new(Mutex::new(State::Idle));
        let progress = Arc::new(AtomicU32::new(0));
        let (tx, rx) = mpsc::channel::<Cmd>();
        let (st, pr, ctx) = (state.clone(), progress.clone(), ctx.clone());
        std::thread::Builder::new()
            .name("om-updater".into())
            .spawn(move || {
                let enabled = applies_here() && asset_name().is_some();
                // First automatic check shortly after start, then every few hours.
                let mut next = auto.then(|| Instant::now() + Duration::from_secs(10));
                loop {
                    let wait = next.map_or(Duration::from_secs(3600), |n| n.saturating_duration_since(Instant::now()));
                    let cmd = match rx.recv_timeout(wait) {
                        Ok(c) => Some(c),
                        Err(mpsc::RecvTimeoutError::Timeout) => next.is_some().then_some(Cmd::Check),
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    };
                    let set = |s: State| {
                        *st.lock().unwrap() = s;
                        ctx.request_repaint();
                    };
                    match cmd {
                        Some(Cmd::Check) if enabled => {
                            next = auto.then(|| Instant::now() + CHECK_EVERY);
                            set(State::Checking);
                            match check() {
                                Ok(Some(r)) => {
                                    tracing::info!("update available: {}", r.version);
                                    set(State::Available(r));
                                }
                                Ok(None) => set(State::UpToDate),
                                Err(e) => {
                                    tracing::info!("update check: {e:#}");
                                    set(State::Failed(format!("Couldn't check for updates: {e:#}")));
                                }
                            }
                        }
                        Some(Cmd::Check) => {
                            next = None;
                            set(State::Failed("Only the installed app updates itself.".into()));
                        }
                        Some(Cmd::Install(r)) => {
                            pr.store(0, Ordering::Relaxed);
                            set(State::Downloading(r.clone()));
                            let watch = {
                                let ctx = ctx.clone();
                                let st = st.clone();
                                std::thread::spawn(move || {
                                    while matches!(*st.lock().unwrap(), State::Downloading(_)) {
                                        ctx.request_repaint();
                                        std::thread::sleep(Duration::from_millis(200));
                                    }
                                })
                            };
                            match download(&r, &pr).and_then(|new| swap_and_start(&new)) {
                                Ok(()) => set(State::Restart),
                                Err(e) => {
                                    tracing::warn!("update to {}: {e:#}", r.version);
                                    set(State::Failed(format!("The update didn't install: {e:#}")));
                                }
                            }
                            let _ = watch.join();
                        }
                        None => {}
                    }
                }
            })
            .expect("spawn updater");
        Self { state, progress, tx, dismissed: None }
    }

    pub fn check_now(&self) {
        let _ = self.tx.send(Cmd::Check);
    }

    pub fn install(&self, r: Release) {
        let _ = self.tx.send(Cmd::Install(r));
    }

    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }
}
