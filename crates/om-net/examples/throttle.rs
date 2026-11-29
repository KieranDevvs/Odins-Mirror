//! Test tool: a UDP relay that behaves like an internet connection, to check
//! how streaming copes with less bandwidth than the video bitrate, with
//! latency, jitter and packet loss.
//!
//!   cargo run --release -p om-net --example throttle -- <listen> <host> <kbit/s> [delay ms] [queue ms] [options]
//!   e.g. throttle 127.0.0.1:47950 127.0.0.1:47812 8000 20 500 --loss 1 --jitter 8
//!
//! Point a viewer at <listen>. Host -> viewer traffic is limited to <kbit/s>
//! (0 = unlimited) through a FIFO queue holding up to [queue ms] of data (a
//! router's buffer; anything beyond is dropped), plus [delay ms] each way.
//!
//! Options (both directions unless noted):
//!   --loss <percent>    drop this share of packets at random (e.g. 0.5)
//!   --jitter <ms>       add 0..ms of random delay to each packet (packets
//!                       stay in order, as on most real paths)
//!   --up <kbit/s>       also limit viewer -> host traffic (default unlimited)

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;
use tokio::sync::{mpsc, Mutex};

#[cfg(windows)]
#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(period: u32) -> u32;
}

/// One direction of the emulated connection.
#[derive(Clone, Copy)]
struct Shape {
    /// Bytes per second; 0 = unlimited.
    rate: u64,
    delay: Duration,
    jitter: Duration,
    /// Probability of dropping a packet, 0..1.
    loss: f64,
    /// Largest queue in bytes before packets are dropped (like a full router buffer).
    max_queue: usize,
}

#[derive(Default)]
struct Counters {
    sent: u64,
    queued: usize,
    dropped_full: u64,
    dropped_loss: u64,
}

/// Small, fast, good-enough randomness for a test tool.
struct XorShift(u64);

impl XorShift {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }
    fn next_f64(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

fn flag(args: &[String], name: &str) -> Option<f64> {
    let i = args.iter().position(|a| a == name)?;
    args.get(i + 1)?.parse().ok()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // 1 ms timer ticks, or every sleep here is 15.6 ms on Windows.
    #[cfg(windows)]
    unsafe {
        timeBeginPeriod(1);
    }
    let all: Vec<String> = std::env::args().collect();
    // Positional arguments are the ones before the first --option.
    let a: Vec<String> = all.iter().take_while(|s| !s.starts_with("--")).cloned().collect();
    if a.len() < 4 {
        anyhow::bail!("usage: throttle <listen> <host> <kbit/s> [delay ms] [queue ms] [--loss %] [--jitter ms] [--up kbit/s]");
    }
    let listen: SocketAddr = a[1].parse()?;
    let host: SocketAddr = a[2].parse()?;
    let kbps: u64 = a[3].parse()?;
    let delay = Duration::from_millis(a.get(4).map_or(Ok(20), |s| s.parse())?);
    let queue_ms: u64 = a.get(5).map_or(Ok(500), |s| s.parse())?;
    let loss = flag(&all, "--loss").unwrap_or(0.0).clamp(0.0, 100.0) / 100.0;
    let jitter = Duration::from_secs_f64(flag(&all, "--jitter").unwrap_or(0.0).max(0.0) / 1000.0);
    let up_kbps = flag(&all, "--up").unwrap_or(0.0).max(0.0) as u64;

    let shape = |kbps: u64| {
        let rate = kbps * 1000 / 8;
        Shape {
            rate,
            delay,
            jitter,
            loss,
            // Unlimited links still get a queue, so a burst isn't dropped.
            max_queue: if rate == 0 { usize::MAX } else { (rate * queue_ms / 1000) as usize },
        }
    };
    let down = shape(kbps);
    let up = shape(up_kbps);

    let front = Arc::new(UdpSocket::bind(listen).await?);
    let back = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
    back.connect(host).await?;
    let viewer: Arc<Mutex<Option<SocketAddr>>> = Arc::default();
    let rate = |k: u64| if k == 0 { "unlimited".to_string() } else { format!("{k} kbit/s") };
    println!(
        "throttle {listen} -> {host}: down {}, up {}, {} ms each way, {} ms jitter, {:.2}% loss, {queue_ms} ms queue",
        rate(kbps),
        rate(up_kbps),
        delay.as_millis(),
        jitter.as_millis(),
        loss * 100.0
    );

    // viewer -> host
    let (up_tx, up_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    {
        let (front, viewer) = (front.clone(), viewer.clone());
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            loop {
                // Windows reports an earlier send to a closed port as an error on
                // the next receive (WSAECONNRESET): ignore it and keep going.
                let Ok((n, from)) = front.recv_from(&mut buf).await else { continue };
                *viewer.lock().await = Some(from);
                if up_tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
    }
    let up_stats: Arc<std::sync::Mutex<Counters>> = Arc::default();
    {
        let back = back.clone();
        tokio::spawn(link(up, up_rx, up_stats.clone(), 0x9E37_79B9_7F4A_7C15, move |p| {
            let back = back.clone();
            async move {
                let _ = back.send(&p).await;
            }
        }));
    }

    // host -> viewer
    let (down_tx, down_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let recv_errors: Arc<std::sync::Mutex<(u64, usize, String)>> = Arc::default();
    {
        let (back, diag) = (back.clone(), recv_errors.clone());
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            loop {
                let n = match back.recv(&mut buf).await {
                    Ok(n) => n,
                    Err(e) => {
                        let mut d = diag.lock().unwrap();
                        d.0 += 1;
                        d.2 = e.to_string();
                        continue;
                    }
                };
                {
                    let mut d = diag.lock().unwrap();
                    d.1 = d.1.max(n);
                }
                if down_tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
    }
    let down_stats: Arc<std::sync::Mutex<Counters>> = Arc::default();
    {
        let (front, viewer) = (front.clone(), viewer.clone());
        tokio::spawn(link(down, down_rx, down_stats.clone(), 0xD1B5_4A32_D192_ED03, move |p| {
            let (front, viewer) = (front.clone(), viewer.clone());
            async move {
                if let Some(v) = *viewer.lock().await {
                    let _ = front.send_to(&p, v).await;
                }
            }
        }));
    }

    let mut report = Instant::now();
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let secs = report.elapsed().as_secs_f64();
        let line = |name: &str, c: &std::sync::Mutex<Counters>, s: &Shape| {
            let mut c = c.lock().unwrap();
            let queue_ms = if s.rate == 0 { 0 } else { c.queued as u64 * 1000 / s.rate };
            let out = format!(
                "{name}: {:.1} Mbit/s, queue {} KB ({queue_ms} ms), {} dropped (queue full), {} lost (--loss)",
                c.sent as f64 * 8.0 / secs / 1e6,
                c.queued / 1024,
                c.dropped_full,
                c.dropped_loss
            );
            c.sent = 0;
            out
        };
        let d = recv_errors.lock().unwrap().clone();
        println!(
            "{} | {} | largest datagram {} B, {} receive errors {}",
            line("down", &down_stats, &down),
            line("up", &up_stats, &up),
            d.1,
            d.0,
            d.2
        );
        report = Instant::now();
    }
}

/// Carry packets from `rx` to `deliver` the way `s` says: random loss, a
/// queue drained at the link rate, then delay plus jitter.
async fn link<F, Fut>(s: Shape, mut rx: mpsc::UnboundedReceiver<Vec<u8>>, stats: Arc<std::sync::Mutex<Counters>>, seed: u64, deliver: F)
where
    F: Fn(Vec<u8>) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut rng = XorShift::new(seed ^ Instant::now().elapsed().as_nanos() as u64);
    let mut queue: VecDeque<Vec<u8>> = VecDeque::new();
    let mut queued = 0usize;
    let mut in_transit: VecDeque<(Instant, Vec<u8>)> = VecDeque::new();
    // Token bucket, topped up every tick: OS timers are far too coarse to pace
    // one packet at a time.
    let mut tokens = 0f64;
    let mut last = Instant::now();
    loop {
        tokio::time::sleep(Duration::from_millis(1)).await;
        let now = Instant::now();
        // Take in what arrived.
        loop {
            match rx.try_recv() {
                Ok(p) => {
                    if s.loss > 0.0 && rng.next_f64() < s.loss {
                        stats.lock().unwrap().dropped_loss += 1;
                    } else if queued + p.len() > s.max_queue {
                        stats.lock().unwrap().dropped_full += 1;
                    } else {
                        queued += p.len();
                        queue.push_back(p);
                    }
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => return,
            }
        }
        // Send what the link rate allows.
        if s.rate == 0 {
            tokens = f64::MAX;
        } else {
            tokens = (tokens + now.duration_since(last).as_secs_f64() * s.rate as f64).min(s.rate as f64 * 0.02 + 3000.0);
        }
        last = now;
        let mut sent = 0u64;
        while queue.front().is_some_and(|p| p.len() as f64 <= tokens) {
            let p = queue.pop_front().unwrap();
            queued -= p.len();
            if s.rate != 0 {
                tokens -= p.len() as f64;
            }
            sent += p.len() as u64;
            let extra = s.jitter.mul_f64(rng.next_f64());
            // Never overtake the packet in front.
            let due = (now + s.delay + extra).max(in_transit.back().map_or(now, |(d, _)| *d));
            in_transit.push_back((due, p));
        }
        {
            let mut c = stats.lock().unwrap();
            c.sent += sent;
            c.queued = queued;
        }
        while in_transit.front().is_some_and(|(due, _)| *due <= now) {
            let (_, p) = in_transit.pop_front().unwrap();
            deliver(p).await;
        }
    }
}
