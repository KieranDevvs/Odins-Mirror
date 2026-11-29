//! Plays a quiet 440 Hz tone for N seconds (default 8). Used to test capture.
//!   cargo run -p om-audio --example tone -- 8

use std::time::{Duration, Instant};

use om_audio::playback::Player;
use om_proto::{AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE};

fn main() -> anyhow::Result<()> {
    let secs: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(8);
    let player = Player::start()?;
    let start = Instant::now();
    let mut n = 0usize;
    while start.elapsed() < Duration::from_secs(secs) {
        let frame: Vec<f32> = (0..AUDIO_FRAME_SAMPLES)
            .flat_map(|i| {
                let t = (n + i) as f32 / AUDIO_SAMPLE_RATE as f32;
                let s = (t * 440.0 * std::f32::consts::TAU).sin() * 0.03;
                [s, s]
            })
            .collect();
        n += AUDIO_FRAME_SAMPLES;
        player.push(&frame);
        // Stay ~30 ms ahead of real time.
        let ahead = Duration::from_secs_f64(n as f64 / AUDIO_SAMPLE_RATE as f64).saturating_sub(start.elapsed());
        if ahead > Duration::from_millis(30) {
            std::thread::sleep(ahead - Duration::from_millis(30));
        }
    }
    Ok(())
}
