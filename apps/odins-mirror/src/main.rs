// A GUI app on Windows: double-clicking the exe opens the app window with no
// console behind it. Run from a terminal, it re-attaches to that console so
// the CLI still prints (see `attach_console`).
#![cfg_attr(windows, windows_subsystem = "windows")]

mod app;
mod approval_popup;
mod automation;
mod gpu;
mod helper;
mod setup;
mod tray;
mod update;
mod branding;
mod client;
mod clipboard;
mod controls;
mod crash;
mod host;
mod keys;
mod launcher;
mod render;
#[cfg(windows)]
mod window_shape;

use om_ui as ui_theme;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use om_proto::Codec;
use om_video::{CaptureKind, EncoderKind};

#[derive(Parser)]
#[command(
    name = "odins-mirror",
    version,
    about = "Remote desktop and game streaming. Run with no arguments to open the app."
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Share this machine's screen (opens the app with sharing on; --headless for no window).
    Host(HostArgs),
    /// Open a viewer connected to a host.
    Connect(ConnectArgs),
    /// List monitors that can be streamed.
    Monitors,
    /// Sign in to an identity server and manage friends (the app does this too).
    Account {
        #[command(subcommand)]
        cmd: AccountCmd,
    },
    /// Control a running app window from a script (testing). The app must be
    /// started with ODINS_MIRROR_AUTOMATION=1. `odins-mirror ui help` lists commands.
    Ui {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// The system helper for admin windows, UAC prompts, the lock screen and
    /// Ctrl+Alt+Del (Windows): install | uninstall | status. Needs administrator.
    Service {
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },
    /// Started by the system helper service; not for running by hand.
    #[command(hide = true)]
    Agent,
    /// Release signing (for releasing): keygen <file> | sign <file> | verify <file>.
    #[command(hide = true)]
    Release {
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },
    /// Install this copy for your user (shows the installer window).
    Install,
    /// Remove the installed app (shows the uninstaller window).
    Uninstall,
}

#[derive(Subcommand)]
enum AccountCmd {
    /// Create an account. Password from ODINS_MIRROR_ACCOUNT_PASSWORD, or typed in.
    Register { server: String, username: String },
    /// Sign in. Password from ODINS_MIRROR_ACCOUNT_PASSWORD, or typed in.
    Login { server: String, username: String },
    /// Set a new password with your recovery code, or a reset code from whoever
    /// runs the server. Both from ODINS_MIRROR_ACCOUNT_PASSWORD and
    /// ODINS_MIRROR_ACCOUNT_CODE, or typed in.
    Recover { server: String, username: String },
    /// Sign out (revokes this computer's sign-in).
    Logout,
    /// Show friends, requests and the machines they're sharing.
    Friends,
    /// Send a friend request (or accept theirs).
    Add { username: String },
    /// Unfriend, decline or cancel a request.
    Remove { username: String },
}

/// Command-line overrides for hosting. Anything not given uses the saved
/// settings from the app.
#[derive(clap::Args, Clone)]
pub struct HostArgs {
    /// Address to listen on (default 0.0.0.0 and the saved port, 47800).
    #[arg(long)]
    pub bind: Option<std::net::SocketAddr>,
    #[arg(long)]
    pub fps: Option<u32>,
    /// Target video bitrate in kbit/s.
    #[arg(long)]
    pub bitrate: Option<u32>,
    /// auto | nvenc | amf | qsv | vaapi | videotoolbox | software
    #[arg(long)]
    pub encoder: Option<EncoderKind>,
    /// h264 | h265 | av1. HEVC/AV1 give better quality per bit but need a
    /// GPU that can encode them (AV1: RTX 40xx, RX 7000, Arc).
    #[arg(long)]
    pub codec: Option<CodecArg>,
    /// Screen capture backend: auto | dxgi | xcap
    #[arg(long)]
    pub capture: Option<CaptureKind>,
    /// How long the host must leave the mouse alone before remote input resumes.
    #[arg(long)]
    pub cooldown_ms: Option<u64>,
    /// Also block remote keyboard input while the host is active.
    #[arg(long)]
    pub block_keyboard: bool,
    /// Run without a window (servers, autostart).
    #[arg(long)]
    pub headless: bool,
}

#[derive(clap::Args, Clone)]
pub struct ConnectArgs {
    /// Host address, e.g. 192.168.1.20:47800 (or use --friend when signed in).
    #[arg(required_unless_present = "friend")]
    pub host: Option<String>,
    /// Connect to a friend's machine through the identity server instead of an address.
    #[arg(long)]
    pub friend: Option<String>,
    /// The friend's machine id, if they share more than one (see `odins-mirror account friends`).
    #[arg(long)]
    pub machine: Option<u64>,
    /// What that machine is called, in case its id has changed since (they do when it reconnects).
    #[arg(long, default_value = "")]
    pub machine_name: String,
    /// Identity server address (default: the one you're signed in to).
    #[arg(long)]
    pub identity: Option<String>,
    /// Sign-in token (set by the app; see `odins-mirror account`).
    #[arg(long, env = "ODINS_MIRROR_TOKEN", hide = true, hide_env_values = true)]
    pub token: Option<String>,
    /// Expected host certificate fingerprint (printed by the host). Strongly
    /// recommended over the internet.
    #[arg(long)]
    pub fingerprint: Option<String>,
    /// Host monitor to view (1-based, as shown in the overlay). Switch any time with Ctrl+Alt+1..9.
    #[arg(long)]
    pub monitor: Option<u32>,
    /// Report connection status on stdout for the app that launched this viewer.
    #[arg(long, hide = true)]
    pub status_pipe: bool,
    /// Open the overlay (Ctrl+Alt+O) as soon as the window appears.
    #[arg(long)]
    pub show_overlay: bool,
    /// Show frames the moment they arrive instead of at the next screen refresh:
    /// lowest latency, but fast motion can tear.
    #[arg(long)]
    pub allow_tearing: bool,
    /// Keep the Windows key, Alt+Tab, Ctrl+Esc… on this PC instead of sending
    /// them to the host.
    #[arg(long)]
    pub keep_system_keys: bool,
    /// Show frames evenly spaced instead of the moment each arrives (smoother
    /// motion on an uneven connection, about one frame more delay).
    #[arg(long)]
    pub smooth_video: bool,
    /// Don't remember this computer's mute, volume, screen and picture settings
    /// for next time, or use what was remembered.
    #[arg(long)]
    pub no_remember: bool,
    /// Name shown to the host.
    #[arg(long, default_value = "client")]
    pub name: String,
}

#[derive(Clone, Copy, Debug)]
pub struct CodecArg(pub Codec);

impl std::str::FromStr for CodecArg {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        Ok(CodecArg(match s.to_ascii_lowercase().as_str() {
            "h264" | "avc" => Codec::H264,
            "h265" | "hevc" => Codec::H265,
            "av1" => Codec::Av1,
            o => return Err(format!("unknown codec '{o}'")),
        }))
    }
}

pub fn config_dir() -> PathBuf {
    // Lets one PC run several independent setups (e.g. two accounts for testing).
    if let Some(dir) = std::env::var_os("ODINS_MIRROR_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support"))
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
    };
    base.unwrap_or_else(|| PathBuf::from(".")).join("odins-mirror")
}

/// Windows GUI-subsystem builds start without a console. When launched from a
/// terminal, attach to it so `--help`, CLI output and logs appear there.
#[cfg(windows)]
fn attach_console() -> bool {
    use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
    unsafe { AttachConsole(ATTACH_PARENT_PROCESS).is_ok() }
}

#[cfg(not(windows))]
fn attach_console() -> bool {
    true
}

/// Log to the terminal if there is one, else to `<config>/logs/<name>.log`.
fn init_logging(has_console: bool, name: &str) {
    let filter = || {
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,quinn=warn,wgpu_hal=warn".into())
    };
    let file = (!has_console)
        .then(|| {
            let dir = config_dir().join("logs");
            std::fs::create_dir_all(&dir).ok()?;
            let path = dir.join(format!("{name}.log"));
            // Keep logs from growing forever.
            if std::fs::metadata(&path).is_ok_and(|m| m.len() > 5 * 1024 * 1024) {
                let _ = std::fs::remove_file(&path);
            }
            std::fs::OpenOptions::new().create(true).append(true).open(path).ok()
        })
        .flatten();
    match file {
        Some(f) => tracing_subscriber::fmt().with_env_filter(filter()).with_ansi(false).with_writer(std::sync::Mutex::new(f)).init(),
        // stderr, never stdout: stdout carries the viewer's status lines to the app.
        None => tracing_subscriber::fmt().with_env_filter(filter()).with_writer(std::io::stderr).init(),
    }
}

/// Windows rounds every timer wait (sleeps, socket timeouts) up to the system
/// tick, 15.6 ms by default. QUIC paces packets and schedules ACKs with
/// timers, and capture runs on a frame clock, so at the default tick a stream
/// gains tens of milliseconds of delay and jitter. Ask for 1 ms ticks, as
/// games and other streaming apps do (since Windows 10 2004 this only affects
/// this process).
#[cfg(windows)]
fn fine_timers() {
    #[link(name = "winmm")]
    extern "system" {
        fn timeBeginPeriod(period: u32) -> u32;
    }
    unsafe {
        timeBeginPeriod(1);
    }
}

#[cfg(not(windows))]
fn fine_timers() {}

fn main() -> anyhow::Result<()> {
    fine_timers();
    // Viewers launched by the app have no console and report on a pipe instead.
    let has_console = std::env::args().len() > 1 && attach_console();
    let cli = Cli::parse();
    let log_name = match &cli.cmd {
        Some(Cmd::Connect(_)) => "viewer",
        Some(Cmd::Service { .. }) => "service",
        Some(Cmd::Agent) => "agent",
        _ => "app",
    };
    init_logging(has_console, log_name);
    let part = match &cli.cmd {
        Some(Cmd::Connect(_)) => "viewer",
        Some(Cmd::Service { .. }) => "helper service",
        Some(Cmd::Agent) => "helper",
        None => "app",
        _ => "command line",
    };
    crash::record_panics(part);
    om_input::init_process();

    let result = run(cli.cmd);
    if let Err(e) = &result {
        // On a terminal it's printed there instead. A viewer that couldn't
        // connect hasn't crashed, and tells the app why itself.
        if !has_console && part != "viewer" {
            crash::record_fatal(part, e);
        }
    }
    result
}

fn run(cmd: Option<Cmd>) -> anyhow::Result<()> {
    match cmd {
        // The downloaded setup file: install.
        None if setup::is_setup_exe() => setup::run_window(false),
        // Double-clicked (or no subcommand): the app window, host and viewers both available.
        None => {
            // Just updated: wait for the old version to exit, tidy up after it.
            update::after_update();
            app::run(app::Options::default())
        }
        Some(Cmd::Monitors) => {
            for m in om_video::list_monitors()? {
                println!(
                    "#{} {}{} {}x{} at ({}, {}) scale {}",
                    m.index,
                    m.name,
                    if m.primary { " [primary]" } else { "" },
                    m.width,
                    m.height,
                    m.x,
                    m.y,
                    m.scale
                );
            }
            Ok(())
        }
        Some(Cmd::Host(args)) => host_command(args),
        Some(Cmd::Account { cmd }) => account_command(cmd),
        Some(Cmd::Service { args }) => helper::command(&args),
        Some(Cmd::Agent) => helper::run_agent(),
        Some(Cmd::Release { args }) => om_sign::command(&args),
        Some(Cmd::Install) => setup::run_window(false),
        Some(Cmd::Uninstall) => setup::run_window(true),
        Some(Cmd::Ui { args }) => {
            let reply = automation::client(&config_dir(), &args)?;
            println!("{reply}");
            if reply.starts_with("error") {
                std::process::exit(1);
            }
            Ok(())
        }
        // The window must own the main thread (required on macOS).
        Some(Cmd::Connect(args)) => client::run(args),
    }
}

fn host_command(args: HostArgs) -> anyhow::Result<()> {
    let config_path = config_dir().join("host.toml");
    let mut cfg = host::HostConfig::load(&config_path);
    if let Some(ms) = args.cooldown_ms {
        cfg.input.cooldown_ms = ms;
    }
    if args.block_keyboard {
        cfg.input.block_keyboard = true;
    }
    let mut video = cfg.video.clone();
    let mut video_changed = false;
    let mut set = |changed: bool| video_changed |= changed;
    if let Some(v) = args.fps {
        video.fps = v;
        set(true);
    }
    if let Some(v) = args.bitrate {
        video.bitrate_kbps = v;
        set(true);
    }
    if let Some(v) = args.encoder {
        video.encoder = format!("{v:?}").to_lowercase();
        set(true);
    }
    if let Some(v) = args.codec {
        video.codec = match v.0 {
            Codec::H264 => "h264",
            Codec::H265 => "h265",
            Codec::Av1 => "av1",
        }
        .into();
        set(true);
    }
    if let Some(v) = args.capture {
        video.capture = format!("{v:?}").to_lowercase();
        set(true);
    }
    let overrides = host::Overrides {
        bind: args.bind,
        video: video_changed.then_some(video),
    };

    if !args.headless {
        return app::run(app::Options { overrides, initial_config: Some(cfg) });
    }

    let rt = tokio::runtime::Runtime::new()?;
    let (config_tx, _) = tokio::sync::watch::channel(cfg);
    // Signed in with `odins-mirror account login`: friends can find this host.
    let account = launcher::ClientConfig::load(&config_dir().join("client.toml")).account;
    let signed_in = account.as_ref().map(|a| format!("{} on {}", a.username, a.server));
    let account = om_friends::account::Account::start(rt.handle(), account, om_friends::account::Stay::Always, host::hostname, || {});
    let service = host::HostService::new(rt.handle().clone(), config_tx, config_path, overrides, account.line())?;
    let addr = service.start()?;
    println!("Odin's Mirror host listening on {addr}");
    println!("  fingerprint: {}", service.state.fingerprint);
    if let Some(s) = signed_in {
        println!("  friends:     signed in as {s}");
    }
    approve_from_terminal(service.clone());
    service.wait();
    Ok(())
}

/// Headless hosts ask in the terminal before letting anyone in. Without a
/// terminal there's nobody to ask, so everyone is turned away.
fn approve_from_terminal(service: std::sync::Arc<host::HostService>) {
    use std::io::{IsTerminal, Write};
    let interactive = std::io::stdin().is_terminal();
    if interactive {
        println!("  approvals:   you'll be asked here before anyone can connect");
    } else {
        println!("  approvals:   no terminal to ask in, so every viewer will be declined");
    }
    std::thread::Builder::new()
        .name("om-approvals".into())
        .spawn(move || {
            let mut asked = std::collections::HashSet::new();
            loop {
                std::thread::sleep(std::time::Duration::from_millis(250));
                for r in service.state.pending_approvals() {
                    if !asked.insert(r.id) {
                        continue;
                    }
                    if !interactive {
                        service.state.answer(r.id, false);
                        continue;
                    }
                    let who = match &r.friend {
                        Some(_) if r.own => format!("Your own device '{}'", r.name),
                        Some(f) => format!("Your friend {f} ({})", r.name),
                        None => format!("'{}'", r.name),
                    };
                    if r.pairing {
                        println!("\n{who} (from {}) wants this PC to trust it: to connect, control it and turn it off at any time without asking.", r.addr.ip());
                        println!("Its screen must show {}. If it shows a different code, someone is intercepting the connection.", r.code);
                        print!("Type 'trust' if the codes match, anything else to decline: ");
                    } else {
                        print!("\n{who} wants to view and control this PC (from {}). Allow? [y/N] ", r.addr.ip());
                    }
                    let _ = std::io::stdout().flush();
                    let mut line = String::new();
                    let _ = std::io::stdin().read_line(&mut line);
                    if r.pairing {
                        let r = if line.trim().eq_ignore_ascii_case("trust") { service.state.trust(r.id) } else { Err("Declined.".into()) }
                            .map_err(|e| {
                                service.state.answer(r.id, false);
                                e
                            });
                        println!("{}", r.map_or_else(|e| e, |()| "Trusted.".into()));
                        continue;
                    }
                    let yes = matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes");
                    service.state.answer(r.id, yes);
                }
            }
        })
        .expect("spawn thread");
}

fn read_account_password() -> anyhow::Result<String> {
    typed("ODINS_MIRROR_ACCOUNT_PASSWORD", "Password: ")
}

/// Typed twice, unless it's given.
fn new_account_password() -> anyhow::Result<String> {
    let password = typed("ODINS_MIRROR_ACCOUNT_PASSWORD", "New password: ")?;
    if password != typed("ODINS_MIRROR_ACCOUNT_PASSWORD", "Repeat password: ")? {
        anyhow::bail!("the passwords don't match");
    }
    Ok(password)
}

fn typed(var: &str, prompt: &str) -> anyhow::Result<String> {
    if let Ok(p) = std::env::var(var) {
        return Ok(p);
    }
    use std::io::Write;
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

fn account_command(cmd: AccountCmd) -> anyhow::Result<()> {
    use anyhow::Context;
    use om_proto::identity::{IdEvent, IdRequest};
    let path = config_dir().join("client.toml");
    let mut client = launcher::ClientConfig::load(&path);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let request = match cmd {
        AccountCmd::Register { server, username } => {
            let pw = new_account_password()?;
            let acc = rt.block_on(om_friends::account::sign_in(&server, &username, &pw, true))?;
            println!("Created '{}' on {} and signed in. Make a recovery code in the app: Settings > Account.", acc.username, acc.server);
            client.account = Some(acc);
            return client.save(&path);
        }
        AccountCmd::Login { server, username } => {
            let pw = read_account_password()?;
            let acc = rt.block_on(om_friends::account::sign_in(&server, &username, &pw, false))?;
            println!("Signed in as '{}' on {}.", acc.username, acc.server);
            client.account = Some(acc);
            return client.save(&path);
        }
        AccountCmd::Recover { server, username } => {
            let code = typed("ODINS_MIRROR_ACCOUNT_CODE", "Recovery or reset code: ")?;
            let pw = new_account_password()?;
            let acc = rt.block_on(om_friends::account::recover(&server, &username, &code, &pw))?;
            println!("New password set; signed in as '{}' on {}. Make a new recovery code in the app: Settings > Account.", acc.username, acc.server);
            client.account = Some(acc);
            return client.save(&path);
        }
        AccountCmd::Logout => Some(IdRequest::Logout),
        AccountCmd::Friends => None,
        AccountCmd::Add { username } => Some(IdRequest::AddFriend { username }),
        AccountCmd::Remove { username } => Some(IdRequest::RemoveFriend { username }),
    };
    let acc = client.account.clone().context("not signed in: run `odins-mirror account login <server> <username>` first")?;
    let logout = request == Some(IdRequest::Logout);
    let result: anyhow::Result<()> = rt.block_on(async {
        let mut link = om_friends::account::IdLink::open(&acc.server).await?;
        if let Err(reason) = link.sign_in(IdRequest::Resume { token: acc.token.clone() }).await? {
            anyhow::bail!("{reason}");
        }
        // The first friend list arrives right after sign-in.
        let mut list = None;
        while let Ok(Some(ev)) = tokio::time::timeout(std::time::Duration::from_secs(5), link.recv()).await {
            if let IdEvent::Friends(l) = ev {
                list = Some(l);
                break;
            }
        }
        if let Some(req) = request {
            link.send(&req).await?;
            // Wait for the answer: a new list, a notice, or the sign-out.
            while let Ok(Some(ev)) = tokio::time::timeout(std::time::Duration::from_secs(5), link.recv()).await {
                match ev {
                    IdEvent::Friends(l) => {
                        list = Some(l);
                        break;
                    }
                    IdEvent::Notice { message } => anyhow::bail!("{message}"),
                    IdEvent::SignedOut => break,
                    _ => {}
                }
            }
        }
        if !logout {
            let l = list.unwrap_or_default();
            println!("Signed in as {} on {}", acc.username, acc.server);
            if link.knows_devices() {
                link.send(&IdRequest::Here { name: host::hostname() }).await?;
                while let Ok(Some(ev)) = tokio::time::timeout(std::time::Duration::from_secs(5), link.recv()).await {
                    let IdEvent::MyDevices(mine) = ev else { continue };
                    for d in &mine {
                        match &d.shared {
                            Some(s) => println!("  Your {}  connect: odins-mirror connect --friend {} --machine {}", d.name, acc.username, s.machine),
                            None => println!("  Your {}  not shared", d.name),
                        }
                    }
                    break;
                }
            }
            if l.friends.is_empty() {
                println!("No friends yet. Add one with `odins-mirror account add <username>`.");
            }
            for f in &l.friends {
                println!("  {} {}", if f.online { "●" } else { "○" }, f.username);
                for m in &f.machines {
                    println!("      {}  connect: odins-mirror connect --friend {} --machine {}", m.name, f.username, m.id);
                }
            }
            for u in &l.incoming {
                println!("  {u} wants to be friends (accept with `odins-mirror account add {u}`)");
            }
            for u in &l.outgoing {
                println!("  waiting for {u} to accept");
            }
        }
        link.close().await;
        Ok(())
    });
    if logout {
        client.account = None;
        client.save(&path)?;
        println!("Signed out.");
        return result.or(Ok(()));
    }
    result
}
