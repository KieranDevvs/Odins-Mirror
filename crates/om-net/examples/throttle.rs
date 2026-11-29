//! Test tool: a UDP relay that behaves like a slow home connection, to check
//! how streaming copes with less bandwidth than the video bitrate.
//!
//!   cargo run --release -p om-net --example throttle -- <listen> <host> <kbit/s> [delay ms] [queue ms]
//!   e.g. throttle 127.0.0.1:47950 127.0.0.1:47812 8000 20 500
//!
//! Point a viewer at <listen>. Host -> viewer traffic is limited to <kbit/s>
//! through a FIFO queue holding up to [queue ms] of data (a router's buffer;
//! anything beyond is dropped), plus [delay ms] each way.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;
use tokio::sync::Mutex;

#[cfg(windows)]
#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(period: u32) -> u32;
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // 1 ms timer ticks, or every sleep here is 15.6 ms on Windows.
    #[cfg(windows)]
    unsafe {
        timeBeginPeriod(1);
    }
    let a: Vec<String> = std::env::args().collect();
    let listen: SocketAddr = a[1].parse()?;
    let host: SocketAddr = a[2].parse()?;
    let kbps: u64 = a[3].parse()?;
    let delay = Duration::from_millis(a.get(4).map_or(Ok(20), |s| s.parse())?);
    let queue_ms: u64 = a.get(5).map_or(Ok(500), |s| s.parse())?;
    let bytes_per_sec = kbps * 1000 / 8;
    let max_queue = (bytes_per_sec * queue_ms / 1000) as usize;

    let front = Arc::new(UdpSocket::bind(listen).await?);
    let back = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
    back.connect(host).await?;
    let viewer: Arc<Mutex<Option<SocketAddr>>> = Arc::default();
    println!("throttle {listen} -> {host}: {kbps} kbit/s, {} ms each way, {queue_ms} ms queue", delay.as_millis());

    // viewer -> host: just delayed.
    {
        let (front, back, viewer) = (front.clone(), back.clone(), viewer.clone());
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            loop {
                // Windows reports an earlier send to a closed port as an error on
                // the next receive (WSAECONNRESET): ignore it and keep going.
                let Ok((n, from)) = front.recv_from(&mut buf).await else { continue };
                *viewer.lock().await = Some(from);
                let (d, back) = (buf[..n].to_vec(), back.clone());
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    let _ = back.send(&d).await;
                });
            }
        });
    }

    // host -> viewer: queued, sent at the link rate, then delayed.
    let queue: Arc<Mutex<(VecDeque<Vec<u8>>, usize, u64)>> = Arc::default();
    let diag: Arc<std::sync::Mutex<(u64, usize, String)>> = Arc::default();
    {
        let queue = queue.clone();
        let diag = diag.clone();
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
                let mut q = queue.lock().await;
                if q.1 + n > max_queue {
                    q.2 += 1; // dropped, like a full router buffer
                    continue;
                }
                q.1 += n;
                q.0.push_back(buf[..n].to_vec());
            }
        });
    }
    // Token bucket, topped up every tick: OS timers (15 ms on Windows) are far
    // too coarse to pace one packet at a time.
    let mut tokens = 0f64;
    let mut last = Instant::now();
    let mut in_transit: VecDeque<(Instant, Vec<u8>)> = VecDeque::new();
    let mut report = Instant::now();
    let mut sent = 0u64;
    loop {
        tokio::time::sleep(Duration::from_millis(1)).await;
        let now = Instant::now();
        tokens = (tokens + now.duration_since(last).as_secs_f64() * bytes_per_sec as f64).min(bytes_per_sec as f64 * 0.02 + 3000.0);
        last = now;
        {
            let mut q = queue.lock().await;
            while q.0.front().is_some_and(|p| p.len() as f64 <= tokens) {
                let p = q.0.pop_front().unwrap();
                q.1 -= p.len();
                tokens -= p.len() as f64;
                sent += p.len() as u64;
                in_transit.push_back((now + delay, p));
            }
        }
        if let Some(v) = *viewer.lock().await {
            while in_transit.front().is_some_and(|(due, _)| *due <= now) {
                let (_, p) = in_transit.pop_front().unwrap();
                let _ = front.send_to(&p, v).await;
            }
        }
        if report.elapsed() >= Duration::from_secs(5) {
            let q = queue.lock().await;
            let d = diag.lock().unwrap().clone();
            println!(
                "{:.1} Mbit/s out, queue {} KB ({} ms), {} dropped; largest datagram {} B, {} receive errors {}",
                sent as f64 * 8.0 / report.elapsed().as_secs_f64() / 1e6,
                q.1 / 1024,
                q.1 as u64 * 1000 / bytes_per_sec.max(1),
                q.2,
                d.1,
                d.0,
                d.2
            );
            (report, sent) = (Instant::now(), 0);
        }
    }
}
