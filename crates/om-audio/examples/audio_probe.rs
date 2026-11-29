//! Diagnostic: list apps with audio sessions and show the level of the mixed
//! capture for a few seconds.
//!
//!   cargo run -p om-audio --example audio_probe -- [exclude|include] [app ...]

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use om_audio::{AudioFilter, CaptureControl, FilterMode};

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).with_writer(std::io::stderr).init();
    let mut args = std::env::args().skip(1);
    let filter = match args.next().as_deref() {
        Some("include") => AudioFilter { mode: FilterMode::Include, apps: args.collect() },
        Some("exclude") => AudioFilter { mode: FilterMode::Exclude, apps: args.collect() },
        _ => AudioFilter::default(),
    };
    println!("filter: {filter:?}");
    let ctl = CaptureControl::new(filter);
    ctl.active.store(true, Ordering::Relaxed);
    let peak = Arc::new(Mutex::new((0.0f32, 0u32)));
    let p = peak.clone();
    om_audio::spawn_capture(
        ctl.clone(),
        Box::new(move |pcm| {
            let mut g = p.lock().unwrap();
            g.0 = pcm.iter().fold(g.0, |m, s| m.max(s.abs()));
            g.1 += 1;
        }),
    )?;
    for _ in 0..6 {
        std::thread::sleep(Duration::from_secs(1));
        let (pk, frames) = std::mem::take(&mut *peak.lock().unwrap());
        println!("--- {} | {frames} frames, peak {:.3}", ctl.status.lock().unwrap(), pk);
        for a in ctl.apps.lock().unwrap().iter() {
            println!(
                "    {:<28} pid {:<6} {:<8} {}",
                a.name,
                a.pid,
                if a.playing { "playing" } else { "idle" },
                if a.captured { "CAPTURED" } else { "-" }
            );
        }
    }
    Ok(())
}
