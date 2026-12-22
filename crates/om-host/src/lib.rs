//! What every host shares, whether it's a computer or a phone:
//! - [`door`]: who gets in, and who is watching;
//! - [`trust`]: devices that get in without asking;
//! - [`input`]: viewers' mouse and keys, with the host's own user first;
//! - [`pads`]: viewers' controllers;
//! - [`feed`]: sending a viewer video without falling behind.
//!
//! Capturing, encoding and pressing keys is up to each app.

pub mod congestion;
pub mod door;
pub mod feed;
pub mod input;
pub mod pads;
pub mod trust;

use std::sync::{Arc, OnceLock};
use std::time::Instant;

use om_proto::CursorShape;

/// The host's clock for frame timestamps and pongs, in microseconds.
pub fn clock_us() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_micros() as u64
}

/// This machine's LAN address (the one used for outbound traffic). No packets
/// are sent: connecting a UDP socket only picks a route.
pub fn local_ip() -> Option<std::net::IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    s.local_addr().ok().map(|a| a.ip())
}

/// The usual arrow, for hosts that have no pointer of their own to show.
pub fn arrow(id: u64) -> Arc<CursorShape> {
    const SIZE: i32 = 32;
    let inside = |x: i32, y: i32| x >= 0 && y >= 0 && x <= y && y < 19 && (x + y < 26) || ((14..25).contains(&y) && (x - y / 2 + 1).abs() <= 2 && x > 3);
    let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for y in 0..SIZE {
        for x in 0..SIZE {
            let edge = [(-1, 0), (1, 0), (0, -1), (0, 1)].iter().any(|(dx, dy)| !inside(x + dx, y + dy));
            rgba.extend(match (inside(x, y), edge) {
                (true, true) => [0, 0, 0, 255],
                (true, false) => [255; 4],
                _ => [0; 4],
            });
        }
    }
    Arc::new(CursorShape { id, width: SIZE as u32, height: SIZE as u32, hot_x: 0, hot_y: 0, rgba })
}
