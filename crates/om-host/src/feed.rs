//! Encoded video on its way to one viewer.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Instant;

use om_net::quinn::Connection;
use om_proto::FrameHeader;
use tokio::sync::broadcast;

use crate::congestion;

pub struct Packet {
    pub header: FrameHeader,
    pub data: Vec<u8>,
}

/// The encoder's bitrate: the configured one, lowered to what the slowest
/// viewer's connection can carry (see the host's video forwarder).
pub struct RateLimits {
    configured_kbps: AtomicU32,
    per_viewer: std::sync::Mutex<HashMap<u64, u32>>,
}

impl RateLimits {
    pub fn new(configured_kbps: u32) -> Self {
        Self { configured_kbps: AtomicU32::new(configured_kbps), per_viewer: std::sync::Mutex::new(HashMap::new()) }
    }

    /// The bitrate set on the host (changes live from the settings).
    pub fn configured(&self) -> u32 {
        self.configured_kbps.load(Ordering::Relaxed)
    }

    pub fn set_configured(&self, kbps: u32) {
        self.configured_kbps.store(kbps, Ordering::Relaxed);
    }

    pub fn set(&self, viewer: u64, kbps: u32) {
        self.per_viewer.lock().unwrap().insert(viewer, kbps);
    }

    pub fn remove(&self, viewer: u64) {
        self.per_viewer.lock().unwrap().remove(&viewer);
    }

    pub fn effective(&self) -> u32 {
        let lowest = self.per_viewer.lock().unwrap().values().copied().min();
        let configured = self.configured();
        lowest.map_or(configured, |l| l.min(configured))
    }
}

/// Send repair data with video frames (see `om_net::fec`).
/// `ODINS_MIRROR_NO_FEC=1` turns it off, to compare.
fn repair_data() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("ODINS_MIRROR_NO_FEC").is_none();
        if !on {
            tracing::info!("video repair data is off (ODINS_MIRROR_NO_FEC)");
        }
        on
    })
}

/// Send one viewer the encoder's `frames`, never letting them fall more than about
/// a round trip behind (see `congestion`).
/// `force_keyframe` asks the encoder for a keyframe; `rate` tells it what this
/// viewer's connection can take.
pub fn spawn_video_forwarder(
    conn: Connection,
    mut frames: broadcast::Receiver<Arc<Packet>>,
    force_keyframe: Arc<AtomicBool>,
    rate: Arc<RateLimits>,
    viewer: u64,
) -> tokio::task::JoinHandle<()> {
    force_keyframe.store(true, Ordering::Relaxed);
    tokio::spawn(async move {
        // This viewer's ceiling stops counting when the forwarder ends (or is aborted).
        struct Release(Arc<RateLimits>, u64);
        impl Drop for Release {
            fn drop(&mut self) {
                self.0.remove(self.1);
            }
        }
        let _release = Release(rate.clone(), viewer);
        let flight = Arc::new(congestion::InFlight::default());
        let mut rc = congestion::RateControl::new(rate.configured(), Instant::now());
        let mut need_key = true;
        let mut skipping = false;
        loop {
            match frames.recv().await {
                Ok(pkt) => {
                    let now = Instant::now();
                    let configured = rate.configured();
                    if configured != rc.max {
                        rc.set_max(configured);
                        rate.set(viewer, rc.limit);
                    }
                    let overdue = flight.overdue(now, conn.rtt(), rc.limit);
                    if overdue > congestion::SLACK {
                        // Data is queueing: adding more would only add delay.
                        // Skip, and restart from a keyframe once it's drained.
                        if !skipping {
                            tracing::debug!(
                                "viewer {viewer}: frames {} ms overdue (normal ack {} ms, rtt {} ms, {} unacknowledged, delivered {} kbps); skipping",
                                overdue.as_millis(),
                                flight.baseline().unwrap_or_default().as_millis(),
                                conn.rtt().as_millis(),
                                flight.pending_count(),
                                flight.delivered_kbps(now)
                            );
                            skipping = true;
                        }
                        need_key = true;
                        if let Some(kbps) = rc.congested(now) {
                            tracing::info!("viewer {viewer}: connection can't keep up; bitrate ceiling {kbps} kbps");
                            rate.set(viewer, kbps);
                        }
                        continue;
                    }
                    skipping = false;
                    if need_key && !pkt.header.keyframe {
                        force_keyframe.store(true, Ordering::Relaxed);
                        continue;
                    }
                    need_key = false;
                    match om_net::send_frame(&conn, &pkt.header, &pkt.data, repair_data()).await {
                        Ok(stream) => flight.track(stream, pkt.header.seq, pkt.data.len()),
                        Err(e) => {
                            tracing::debug!("send frame: {e}");
                            break;
                        }
                    }
                    if let Some(kbps) = rc.keeping_up(now) {
                        tracing::info!("viewer {viewer}: connection keeping up; bitrate ceiling {kbps} kbps");
                        rate.set(viewer, kbps);
                    }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    tracing::debug!("client lagged by {n} frames; waiting for keyframe");
                    need_key = true;
                    force_keyframe.store(true, Ordering::Relaxed);
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}
