//! Client audio output (cpal: WASAPI / CoreAudio / ALSA-PulseAudio-PipeWire)
//! with a small jitter buffer.
//!
//! The buffer aims for ~30 ms. It refills to 20 ms after an underrun and trims
//! back to 40 ms if it grows past 100 ms (clock drift, network burst), so
//! latency can't creep up over a long session.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use om_proto::{AUDIO_CHANNELS, AUDIO_SAMPLE_RATE};

const MS: usize = AUDIO_SAMPLE_RATE as usize / 1000 * AUDIO_CHANNELS;
const RESUME_AT: usize = 20 * MS;
const TRIM_ABOVE: usize = 100 * MS;
const TRIM_TO: usize = 40 * MS;

struct Shared {
    buf: Mutex<VecDeque<f32>>,
    primed: AtomicBool,
    volume: AtomicU32,
    muted: AtomicBool,
}

/// Owns the output stream. Not `Send` on every platform: create it on the
/// thread that feeds it.
pub struct Player {
    shared: Arc<Shared>,
    _stream: cpal::Stream,
}

#[derive(Clone)]
pub struct PlayerControls(Arc<Shared>);

impl PlayerControls {
    pub fn set_volume(&self, v: f32) {
        self.0.volume.store(v.clamp(0.0, 2.0).to_bits(), Ordering::Relaxed);
    }
    pub fn volume(&self) -> f32 {
        f32::from_bits(self.0.volume.load(Ordering::Relaxed))
    }
    pub fn set_muted(&self, m: bool) {
        self.0.muted.store(m, Ordering::Relaxed);
    }
    pub fn muted(&self) -> bool {
        self.0.muted.load(Ordering::Relaxed)
    }
    /// Buffered audio, in milliseconds.
    pub fn buffered_ms(&self) -> f32 {
        self.0.buf.lock().unwrap().len() as f32 / MS as f32
    }
}

impl Player {
    pub fn start() -> Result<Self> {
        let host = cpal::default_host();
        let device = host.default_output_device().ok_or_else(|| anyhow!("no audio output device"))?;
        let cfg = device.default_output_config().context("query output format")?;
        let shared = Arc::new(Shared {
            buf: Mutex::new(VecDeque::with_capacity(TRIM_ABOVE * 2)),
            primed: AtomicBool::new(false),
            volume: AtomicU32::new(1.0f32.to_bits()),
            muted: AtomicBool::new(false),
        });
        let channels = cfg.channels() as usize;
        let rate = cfg.sample_rate() as f64;
        tracing::info!("audio out: {} ch @ {rate} Hz, {:?}", channels, cfg.sample_format());
        let stream_cfg: cpal::StreamConfig = cfg.clone().into();
        let stream = match cfg.sample_format() {
            cpal::SampleFormat::F32 => build::<f32>(&device, &stream_cfg, shared.clone(), channels, rate)?,
            cpal::SampleFormat::I16 => build::<i16>(&device, &stream_cfg, shared.clone(), channels, rate)?,
            cpal::SampleFormat::U16 => build::<u16>(&device, &stream_cfg, shared.clone(), channels, rate)?,
            other => return Err(anyhow!("unsupported output sample format {other:?}")),
        };
        stream.play()?;
        Ok(Self { shared, _stream: stream })
    }

    pub fn controls(&self) -> PlayerControls {
        PlayerControls(self.shared.clone())
    }

    /// Queue interleaved 48 kHz stereo samples.
    pub fn push(&self, pcm: &[f32]) {
        let mut buf = self.shared.buf.lock().unwrap();
        buf.extend(pcm);
        if buf.len() > TRIM_ABOVE {
            let drop = buf.len() - TRIM_TO;
            buf.drain(..drop);
        }
        if buf.len() >= RESUME_AT {
            self.shared.primed.store(true, Ordering::Relaxed);
        }
    }
}

fn build<T>(
    device: &cpal::Device,
    cfg: &cpal::StreamConfig,
    shared: Arc<Shared>,
    channels: usize,
    out_rate: f64,
) -> Result<cpal::Stream>
where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    // Linear-interpolating resampler from 48 kHz to the device rate.
    let step = AUDIO_SAMPLE_RATE as f64 / out_rate;
    let (mut prev, mut next, mut frac) = ([0.0f32; 2], [0.0f32; 2], 1.0f64);
    let stream = device.build_output_stream(
        cfg.clone(),
        move |out: &mut [T], _| {
            let vol = if shared.muted.load(Ordering::Relaxed) {
                0.0
            } else {
                f32::from_bits(shared.volume.load(Ordering::Relaxed))
            };
            let mut buf = shared.buf.lock().unwrap();
            for frame in out.chunks_mut(channels) {
                while frac >= 1.0 {
                    prev = next;
                    next = if shared.primed.load(Ordering::Relaxed) && buf.len() >= 2 {
                        [buf.pop_front().unwrap(), buf.pop_front().unwrap()]
                    } else {
                        shared.primed.store(false, Ordering::Relaxed);
                        [0.0, 0.0]
                    };
                    frac -= 1.0;
                }
                let t = frac as f32;
                let l = (prev[0] + (next[0] - prev[0]) * t) * vol;
                let r = (prev[1] + (next[1] - prev[1]) * t) * vol;
                frac += step;
                for (i, s) in frame.iter_mut().enumerate() {
                    let v = match (channels, i) {
                        (1, _) => (l + r) * 0.5,
                        (_, 0) => l,
                        (_, 1) => r,
                        _ => 0.0,
                    };
                    *s = T::from_sample(v);
                }
            }
        },
        |e| tracing::warn!("audio output error: {e}"),
        None,
    )?;
    Ok(stream)
}

/// Opus decode + playback. The output device opens on the first packet.
/// `volume` and `muted` hold from the very first sound.
pub fn spawn(ctl_out: Arc<Mutex<Option<PlayerControls>>>, volume: f32, muted: bool) -> Result<mpsc::Sender<Vec<u8>>> {
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::Builder::new().name("om-audio".into()).spawn(move || {
        let mut player: Option<Player> = None;
        let mut dec = match crate::codec::OpusDecoder::new() {
            Ok(d) => d,
            Err(e) => return tracing::warn!("opus decoder: {e:#}"),
        };
        let mut expected: Option<u32> = None;
        let (mut since, mut packets, mut concealed) = (Instant::now(), 0u32, 0u32);
        while let Ok(d) = rx.recv() {
            let Some((seq, payload)) = om_proto::parse_audio_datagram(&d) else { continue };
            if player.is_none() {
                match Player::start() {
                    Ok(p) => {
                        p.controls().set_volume(volume);
                        p.controls().set_muted(muted);
                        *ctl_out.lock().unwrap() = Some(p.controls());
                        player = Some(p);
                    }
                    Err(e) => {
                        tracing::warn!("audio output unavailable: {e:#}");
                        return;
                    }
                }
            }
            let p = player.as_ref().unwrap();
            if let Some(exp) = expected {
                let gap = seq.wrapping_sub(exp);
                if gap > u32::MAX / 2 {
                    continue; // late/duplicate packet
                }
                // Conceal a few lost packets; after a long gap just resync.
                if (1..=5).contains(&gap) {
                    concealed += gap;
                    for _ in 0..gap {
                        if let Ok(pcm) = dec.decode(None) {
                            p.push(pcm);
                        }
                    }
                }
            }
            expected = Some(seq.wrapping_add(1));
            packets += 1;
            if since.elapsed() >= Duration::from_secs(5) {
                let c = p.controls();
                tracing::info!("audio in: {packets} packets, {concealed} concealed, buffer {:.0} ms", c.buffered_ms());
                (since, packets, concealed) = (Instant::now(), 0, 0);
            }
            match dec.decode(Some(payload)) {
                Ok(pcm) => p.push(pcm),
                Err(e) => tracing::debug!("opus decode: {e}"),
            }
        }
    })?;
    Ok(tx)
}
