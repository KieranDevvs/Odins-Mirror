//! Odin's Mirror identity server.
//!
//! Accounts, friends and presence, plus introductions so friends can connect
//! to each other's computers without knowing IP addresses. Video never passes
//! through it: it only tells the two computers where to find each other.
//!
//! Speaks WebSockets over plain HTTP, meant to sit behind an HTTPS proxy
//! (Cloudflare Tunnel, or any reverse proxy) that terminates TLS and hides the
//! server's own address. With `--trust-proxy` the client's real IP is taken
//! from the proxy's header, for rate limits.
//!
//! Built to sit on a very small VM (1 vCPU, 512 MB): one thread, everything in
//! memory, a few KB per connected user, one small database file.

mod db;
mod hub;
mod keepbusy;

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

#[derive(Parser)]
#[command(name = "odins-mirror-identity", version, about = "Odin's Mirror identity server")]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,
    /// TCP address to listen on. Keep it on 127.0.0.1 behind a tunnel or
    /// reverse proxy on the same machine.
    #[arg(long, env = "OM_ID_BIND", default_value = "127.0.0.1:47900")]
    bind: SocketAddr,
    /// Where the database is kept.
    #[arg(long, env = "OM_ID_DATA", default_value = "identity-data", global = true)]
    data: PathBuf,
    /// Take the client's IP from the proxy's CF-Connecting-IP / X-Forwarded-For
    /// header. Only safe when nothing but the proxy can reach --bind.
    #[arg(long, env = "OM_ID_TRUST_PROXY")]
    trust_proxy: bool,
    /// Don't let new accounts be created.
    #[arg(long, env = "OM_ID_NO_REGISTER")]
    no_register: bool,
    /// Most connections at once (each running app holds one; older versions, one more per shared PC).
    #[arg(long, env = "OM_ID_MAX_CONNECTIONS", default_value_t = 5000)]
    max_connections: usize,
    /// Most connections from one IP address (a household's PCs share one).
    #[arg(long, env = "OM_ID_MAX_PER_IP", default_value_t = 20)]
    max_per_ip: usize,
    /// Keep the machine's CPU use at least this many percent busy with
    /// lowest-priority busy work (0 = off). Stops cloud free tiers that shut
    /// down idle VMs (Oracle: under 20%) from treating this one as idle.
    #[arg(long, env = "OM_ID_MIN_CPU", default_value_t = 0, value_parser = clap::value_parser!(u32).range(0..=90))]
    min_cpu: u32,
}

#[derive(Subcommand)]
enum Command {
    /// Give someone who forgot their password a code to choose a new one with.
    ///
    /// Works while the server runs. The code works once, for an hour, under
    /// "Forgot password?" in the app. Make sure it's really them who's asking.
    Reset { username: String },
}

/// Where deploy/odins-mirror-identity.service keeps the database.
const SERVICE_DATA: &str = "/var/lib/odins-mirror-identity";

fn reset(mut data: PathBuf, username: &str) -> Result<()> {
    use om_proto::identity::{normalise_username, show_code};
    if !data.join("identity.db").exists() && std::path::Path::new(SERVICE_DATA).exists() {
        data = SERVICE_DATA.into();
    }
    let path = data.join("identity.db");
    if !path.try_exists().with_context(|| format!("look in {} (try with sudo)", data.display()))? {
        anyhow::bail!("there's no database in {}: say where it is with --data", data.display());
    }
    let name = normalise_username(username);
    // Only read: the running server has it in memory and writes it.
    if !db::Db::load(&path)?.users.contains_key(&name) {
        anyhow::bail!("there's no account '{name}'");
    }
    let code = db::new_code();
    db::write_reset(&data, &name, &code).context("try with sudo")?;
    println!("Reset code for {name}: {}", show_code(&code));
    println!("It works once, within an hour, under \"Forgot password?\" in the app. It signs {name} out on every device.");
    Ok(())
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        // Plain text under systemd/journald; colours only in a terminal.
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .init();
    let args = Args::parse();
    if let Some(Command::Reset { username }) = &args.command {
        return reset(args.data, username);
    }
    if args.min_cpu > 0 {
        keepbusy::start(args.min_cpu);
    }
    // One worker thread for everything; at most one extra for password hashing
    // and file writes.
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().max_blocking_threads(1).build()?;
    rt.block_on(run(args))
}

/// Messages are a few hundred bytes; keep per-connection buffers small.
fn ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .read_buffer_size(4 * 1024)
        .write_buffer_size(0)
        .max_write_buffer_size(256 * 1024)
        .max_message_size(Some(om_proto::MAX_CONTROL_MSG))
        .max_frame_size(Some(om_proto::MAX_CONTROL_MSG))
}

async fn run(args: Args) -> Result<()> {
    std::fs::create_dir_all(&args.data).with_context(|| format!("create {}", args.data.display()))?;
    let db_path = args.data.join("identity.db");
    db::keep_older_format(&db_path)?;
    let db = db::Db::load(&db_path)?;
    let hub = hub::Hub::new(db, db_path, !args.no_register, args.max_connections, args.max_per_ip);
    let listener = tokio::net::TcpListener::bind(args.bind).await.with_context(|| format!("listen on {}", args.bind))?;

    let (users, _, _) = hub.stats();
    tracing::info!(
        "identity server on ws://{}{} ({users} accounts{})",
        listener.local_addr()?,
        om_proto::identity::ID_PATH,
        if args.trust_proxy { ", client IPs from proxy headers" } else { "" }
    );
    if args.no_register {
        tracing::info!("new accounts are disabled");
    }

    tokio::spawn(hub.clone().saver());
    {
        let hub = hub.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(600)).await;
                let (users, conns, sessions) = hub.stats();
                tracing::info!("{users} accounts, {conns} connections, {sessions} signed in");
            }
        });
    }

    // Unfinished HTTP handshakes are cheap to start, so cap them separately.
    let handshakes = Arc::new(tokio::sync::Semaphore::new(256));
    let trust_proxy = args.trust_proxy;
    let hub_accept = hub.clone();
    let server = tokio::spawn(async move {
        loop {
            let (tcp, peer) = match listener.accept().await {
                Ok(x) => x,
                Err(e) => {
                    tracing::warn!("accept: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let Ok(permit) = handshakes.clone().try_acquire_owned() else { continue };
            let hub = hub_accept.clone();
            tokio::spawn(async move {
                let _ = tcp.set_nodelay(true);
                let forwarded: Arc<Mutex<Option<IpAddr>>> = Arc::default();
                let seen = forwarded.clone();
                let check = move |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
                    if req.uri().path() != om_proto::identity::ID_PATH {
                        let mut r = ErrorResponse::new(Some("not found".into()));
                        *r.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::NOT_FOUND;
                        return Err(r);
                    }
                    *seen.lock().unwrap() = client_ip_header(req);
                    Ok(resp)
                };
                let ws = tokio::time::timeout(
                    Duration::from_secs(10),
                    tokio_tungstenite::accept_hdr_async_with_config(tcp, check, Some(ws_config())),
                )
                .await;
                drop(permit);
                let ws = match ws {
                    Ok(Ok(ws)) => ws,
                    Ok(Err(e)) => return tracing::debug!("handshake from {peer}: {e}"),
                    Err(_) => return,
                };
                let header_ip = *forwarded.lock().unwrap();
                let ip = match (trust_proxy, header_ip) {
                    (true, Some(ip)) => ip,
                    _ => peer.ip().to_canonical(),
                };
                if !hub.admit(ip) {
                    return;
                }
                if let Err(e) = hub.clone().serve(ws, ip).await {
                    tracing::debug!("{e:#}");
                }
                hub.release(ip);
            });
        }
    });

    shutdown_signal().await;
    tracing::info!("shutting down");
    server.abort();
    hub.save_now().await?;
    Ok(())
}

/// The original client's address, as reported by the proxy in front of us.
fn client_ip_header(req: &Request) -> Option<IpAddr> {
    let h = req.headers();
    let get = |name: &str| h.get(name).and_then(|v| v.to_str().ok());
    get("cf-connecting-ip")
        .or_else(|| get("x-forwarded-for").and_then(|v| v.split(',').next()))
        .and_then(|v| v.trim().parse::<IpAddr>().ok())
        .map(|ip| ip.to_canonical())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}
