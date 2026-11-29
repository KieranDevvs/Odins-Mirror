//! Repair data for video frames (forward error correction).
//!
//! Each frame still travels whole on its own reliable stream. Alongside, the
//! host sends Reed-Solomon recovery shards for it as datagrams (about a tenth
//! more data). The viewer reads the stream out of order; when a packet is
//! lost, the shards that did arrive plus the recovery shards rebuild the frame
//! straight away, instead of a round trip or more later when the lost packet
//! is resent (and every frame after it waits for it).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use om_proto::{FecHeader, FrameHeader};
use quinn::RecvStream;

/// Stop code for a frame the viewer rebuilt: it has the whole frame.
pub const REPAIRED: u32 = 1;

/// Recovery shards per hundred data shards, and at least this many a frame
/// (small frames are cheap to protect, and a lost packet costs them most).
pub const MIN_RECOVERY: usize = 2;
pub const RECOVERY_PERCENT: usize = 10;
/// Bigger frames (rare keyframes at very high bitrates) go without.
pub const MAX_PROTECTED: usize = 4 * 1024 * 1024;
const MAX_SHARD: usize = 1200;
/// Repair data for frames nobody asked about is dropped after this.
const KEEP: Duration = Duration::from_secs(3);

/// Shard size for datagrams of at most `max_datagram` bytes (even, as the
/// Reed-Solomon code needs).
pub fn shard_size(max_datagram: usize) -> usize {
    (max_datagram.saturating_sub(40).min(MAX_SHARD) & !1).max(64)
}

/// The recovery datagrams for one frame's stream bytes.
pub fn recovery_datagrams(stream: u64, bytes: &[u8], shard: usize) -> Vec<Vec<u8>> {
    if bytes.is_empty() || bytes.len() > MAX_PROTECTED || shard % 2 != 0 {
        return Vec::new();
    }
    let data = bytes.len().div_ceil(shard);
    let recovery = (data * RECOVERY_PERCENT).div_ceil(100).max(MIN_RECOVERY);
    if data > u16::MAX as usize || recovery > u16::MAX as usize {
        return Vec::new();
    }
    let shards = (0..data).map(|i| padded(bytes, i, shard));
    let Ok(rec) = reed_solomon_simd::encode(data, recovery, shards) else { return Vec::new() };
    rec.iter()
        .enumerate()
        .map(|(index, s)| {
            let h = FecHeader {
                stream,
                len: bytes.len() as u32,
                shard: shard as u16,
                data: data as u16,
                recovery: recovery as u16,
                index: index as u16,
            };
            om_proto::fec_datagram(&h, s)
        })
        .collect()
}

/// Shard `i` of `bytes`, the last one zero-padded.
fn padded(bytes: &[u8], i: usize, shard: usize) -> Vec<u8> {
    let start = (i * shard).min(bytes.len());
    let end = ((i + 1) * shard).min(bytes.len());
    let mut v = bytes[start..end].to_vec();
    v.resize(shard, 0);
    v
}

/// Repair data that has arrived, by stream.
#[derive(Default)]
pub struct FecInbox {
    frames: Mutex<HashMap<u64, Recovery>>,
    /// Woken whenever repair data arrives.
    notify: tokio::sync::Notify,
}

#[derive(Clone)]
struct Recovery {
    header: FecHeader,
    shards: Vec<(usize, Vec<u8>)>,
    at: Instant,
}

impl FecInbox {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    /// A `DATAGRAM_FEC` datagram arrived.
    pub fn add(&self, datagram: &[u8]) {
        let Some((h, shard)) = om_proto::parse_fec_datagram(datagram) else { return };
        if shard.len() != h.shard as usize || h.index >= h.recovery || h.shard == 0 {
            return;
        }
        let now = Instant::now();
        {
            let mut frames = self.frames.lock().unwrap();
            frames.retain(|_, r| now.duration_since(r.at) < KEEP);
            let r = frames.entry(h.stream).or_insert_with(|| Recovery { header: h, shards: Vec::new(), at: now });
            if r.header != (FecHeader { index: r.header.index, ..h }) {
                return; // doesn't match what came before for this stream
            }
            if !r.shards.iter().any(|(i, _)| *i == h.index as usize) {
                r.shards.push((h.index as usize, shard.to_vec()));
            }
        }
        self.notify.notify_waiters();
    }

    fn get(&self, stream: u64) -> Option<Recovery> {
        self.frames.lock().unwrap().get(&stream).cloned()
    }

    fn forget(&self, stream: u64) {
        self.frames.lock().unwrap().remove(&stream);
    }
}

/// Byte ranges received, merged.
#[derive(Default)]
struct Ranges(Vec<(usize, usize)>);

impl Ranges {
    fn insert(&mut self, start: usize, end: usize) {
        if start >= end {
            return;
        }
        let (mut s, mut e) = (start, end);
        self.0.retain(|&(a, b)| {
            if b < s || a > e {
                true
            } else {
                s = s.min(a);
                e = e.max(b);
                false
            }
        });
        let at = self.0.partition_point(|&(a, _)| a < s);
        self.0.insert(at, (s, e));
    }

    fn covers(&self, start: usize, end: usize) -> bool {
        let i = self.0.partition_point(|&(a, _)| a <= start);
        i > 0 && self.0[i - 1].1 >= end
    }
}

/// Try to rebuild the frame from what arrived plus recovery shards. The bool
/// says recovery shards were needed (false: it had all arrived anyway).
fn repair(buf: &[u8], have: &Ranges, r: &Recovery) -> Option<(Vec<u8>, bool)> {
    let (len, shard, data) = (r.header.len as usize, r.header.shard as usize, r.header.data as usize);
    let complete: Vec<usize> = (0..data).filter(|&i| have.covers(i * shard, ((i + 1) * shard).min(len))).collect();
    let missing = data - complete.len();
    let mut out = buf.get(..len.min(buf.len()))?.to_vec();
    out.resize(len, 0);
    if missing == 0 {
        return Some((out, false));
    }
    if missing > r.shards.len() {
        return None;
    }
    let originals: Vec<(usize, Vec<u8>)> = complete.iter().map(|&i| (i, padded(&out, i, shard))).collect();
    let restored = reed_solomon_simd::decode(data, r.header.recovery as usize, originals, r.shards.iter().map(|(i, s)| (*i, s))).ok()?;
    for (i, s) in restored {
        let start = i * shard;
        let end = ((i + 1) * shard).min(len);
        out[start..end].copy_from_slice(&s[..end - start]);
    }
    Some((out, true))
}

fn parse(buf: Vec<u8>) -> Result<(FrameHeader, Vec<u8>)> {
    if buf.len() < 2 {
        bail!("short frame");
    }
    let hlen = u16::from_le_bytes([buf[0], buf[1]]) as usize;
    if buf.len() < 2 + hlen {
        bail!("truncated frame header");
    }
    let header: FrameHeader = om_proto::decode(&buf[2..2 + hlen])?;
    Ok((header, buf[2 + hlen..].to_vec()))
}

/// Receive one frame (see `send_frame`), rebuilding it from repair data as
/// soon as that's possible. The bool says it was repaired. A repaired
/// frame's stream is stopped with [`REPAIRED`]: the host counts that as
/// delivered (now, not when the lost packets would have been resent) and
/// stops resending them.
pub async fn recv_frame(mut s: RecvStream, inbox: Arc<FecInbox>) -> Result<(FrameHeader, Vec<u8>, bool)> {
    let stream = s.id().index();
    let mut buf = Vec::new();
    let mut have = Ranges::default();
    // (bytes held, recovery shards) at the last repair attempt.
    let mut tried = (usize::MAX, 0usize);
    loop {
        let notified = inbox.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if let Some(r) = inbox.get(stream) {
            let held: usize = have.0.iter().map(|(a, b)| b - a).sum();
            if (held, r.shards.len()) != tried {
                tried = (held, r.shards.len());
                if let Some((bytes, repaired)) = repair(&buf, &have, &r) {
                    inbox.forget(stream);
                    let _ = s.stop(quinn::VarInt::from_u32(REPAIRED));
                    let (h, d) = parse(bytes)?;
                    return Ok((h, d, repaired));
                }
            }
        }
        tokio::select! {
            chunk = s.read_chunk(usize::MAX, false) => match chunk? {
                Some(c) => {
                    let start = c.offset as usize;
                    let end = start + c.bytes.len();
                    if end > crate::MAX_FRAME_BYTES + 1024 {
                        bail!("frame too large");
                    }
                    if buf.len() < end {
                        buf.resize(end, 0);
                    }
                    buf[start..end].copy_from_slice(&c.bytes);
                    have.insert(start, end);
                }
                None => {
                    inbox.forget(stream);
                    let (h, d) = parse(buf)?;
                    return Ok((h, d, false));
                }
            },
            _ = &mut notified => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 7 + i / 300) as u8).collect()
    }

    fn recovery_for(bytes: &[u8], shard: usize) -> Recovery {
        let dgrams = recovery_datagrams(9, bytes, shard);
        let (h, _) = om_proto::parse_fec_datagram(&dgrams[0]).unwrap();
        let shards = dgrams.iter().map(|d| om_proto::parse_fec_datagram(d).unwrap()).map(|(h, s)| (h.index as usize, s.to_vec())).collect();
        Recovery { header: h, shards, at: Instant::now() }
    }

    #[test]
    fn rebuilds_a_frame_with_lost_packets() {
        let bytes = frame(50_000);
        let shard = shard_size(1200);
        let r = recovery_for(&bytes, shard);
        assert_eq!(r.header.data as usize, 50_000usize.div_ceil(shard));
        assert!(r.shards.len() >= 5, "about a tenth more");
        // Everything arrived except two stretches (lost packets), one of
        // them across a shard boundary.
        let mut have = Ranges::default();
        have.insert(0, 3_000);
        have.insert(4_500, 20_000);
        have.insert(21_100, 50_000);
        let mut buf = bytes.clone();
        for b in &mut buf[3_000..4_500] {
            *b = 0;
        }
        assert_eq!(repair(&buf, &have, &r), Some((bytes.clone(), true)));
        // One more stretch lost: more missing shards than recovery shards.
        let mut less = Ranges::default();
        less.insert(0, 3_000);
        less.insert(4_500, 20_000);
        less.insert(21_100, 30_000);
        less.insert(33_000, 50_000);
        assert!(repair(&buf, &less, &r).is_none());
    }

    #[test]
    fn too_much_lost_waits_for_the_stream() {
        let bytes = frame(10_000);
        let r = recovery_for(&bytes, 1000);
        assert_eq!(r.shards.len(), MIN_RECOVERY);
        let mut have = Ranges::default();
        have.insert(0, 1000);
        have.insert(4000, 10_000);
        assert!(repair(&bytes, &have, &r).is_none(), "three shards missing, two recovery shards");
    }

    #[test]
    fn ranges_merge() {
        let mut r = Ranges::default();
        r.insert(10, 20);
        r.insert(30, 40);
        r.insert(20, 30);
        assert_eq!(r.0, vec![(10, 40)]);
        assert!(r.covers(12, 40) && !r.covers(5, 15) && !r.covers(35, 41));
        r.insert(0, 5);
        assert!(!r.covers(0, 10));
    }

    #[test]
    fn inbox_keeps_matching_shards_once() {
        let inbox = FecInbox::new();
        let d = recovery_datagrams(4, &frame(5000), 1000);
        inbox.add(&d[0]);
        inbox.add(&d[0]);
        assert_eq!(inbox.get(4).unwrap().shards.len(), 1);
        inbox.forget(4);
        assert!(inbox.get(4).is_none());
    }
}
