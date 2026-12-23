//! NAT traversal on the QUIC socket itself.
//!
//! To be reached through a home router without port forwarding, a computer
//! needs to know the public address and port its router assigns to its
//! streaming socket, and the other side needs to send to exactly that. So
//! both STUN (asking a public server "what address do you see me as?") and
//! hole punching (sending a few packets toward a friend so our router lets
//! their reply in) must use the **same UDP socket** QUIC streams on.
//!
//! [`NatSocket`] wraps quinn's socket: our own STUN/punch packets go out next
//! to QUIC's, and on the way in, STUN answers and punch packets are taken out
//! before quinn sees them. They're recognised exactly (STUN's magic cookie,
//! or our 4-byte punch), never by a heuristic: anything else is QUIC's, even
//! with the "fixed bit" clear (QUIC may clear it, RFC 9287; our endpoints
//! turn that off too).

use std::collections::HashMap;
use std::fmt;
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{ready, Context, Poll};
use std::time::Duration;

use anyhow::{bail, Context as _, Result};
use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, UdpPoller};
use tokio::sync::oneshot;

/// Public STUN servers, tried in order. They only learn this computer's
/// public IP (which any site it talks to sees anyway).
pub const STUN_SERVERS: &[&str] = &["stun.cloudflare.com:3478", "stun.l.google.com:19302"];

const MAGIC_COOKIE: u32 = 0x2112_A442;
const BINDING_REQUEST: u16 = 0x0001;
const BINDING_RESPONSE: u16 = 0x0101;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

type Waiters = Mutex<HashMap<[u8; 12], oneshot::Sender<SocketAddr>>>;

pub struct NatSocket {
    inner: Arc<dyn AsyncUdpSocket>,
    waiters: Waiters,
    /// It's an IPv6 socket, which may carry IPv4 as well.
    v6: bool,
    /// Show IPv4 peers as such, not as the IPv6 addresses such a socket makes of
    /// them. Only for hosts: when connecting, QUIC expects the latter.
    plain: bool,
}

impl fmt::Debug for NatSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NatSocket").finish_non_exhaustive()
    }
}

/// Handle for STUN and punching on an endpoint's socket.
#[derive(Clone, Debug)]
pub struct Nat(Arc<NatSocket>);

impl NatSocket {
    pub fn wrap(socket: std::net::UdpSocket, host: bool) -> io::Result<Arc<Self>> {
        let v6 = socket.local_addr()?.is_ipv6();
        let inner = quinn::Runtime::wrap_udp_socket(&quinn::TokioRuntime, socket)?;
        Ok(Arc::new(Self { inner, waiters: Mutex::new(HashMap::new()), v6, plain: v6 && host }))
    }

    pub fn handle(self: &Arc<Self>) -> Nat {
        Nat(self.clone())
    }

    /// A non-QUIC datagram arrived: a STUN answer we may be waiting for, or a
    /// punch packet from a friend (nothing to do: it already did its job by
    /// getting through their router).
    fn on_foreign(&self, data: &[u8], from: SocketAddr) {
        let Some((txid, addr)) = parse_binding_response(data) else { return };
        let _ = from;
        if let Some(tx) = self.waiters.lock().unwrap().remove(&txid) {
            let _ = tx.send(addr);
        }
    }
}

impl AsyncUdpSocket for NatSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        self.inner.clone().create_io_poller()
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        match transmit.destination.ip() {
            // An IPv6 socket needs IPv4 destinations in mapped form.
            IpAddr::V4(v4) if self.v6 => {
                let destination = SocketAddr::new(IpAddr::V6(v4.to_ipv6_mapped()), transmit.destination.port());
                self.inner.try_send(&Transmit { destination, ecn: transmit.ecn, contents: transmit.contents, segment_size: transmit.segment_size, src_ip: transmit.src_ip })
            }
            _ => self.inner.try_send(transmit),
        }
    }

    fn poll_recv(&self, cx: &mut Context, bufs: &mut [IoSliceMut<'_>], meta: &mut [RecvMeta]) -> Poll<io::Result<usize>> {
        loop {
            let n = ready!(self.inner.poll_recv(cx, bufs, meta))?;
            // Drop non-QUIC datagrams, keeping the rest packed at the front.
            let mut kept = 0;
            for i in 0..n {
                if self.plain {
                    meta[i].addr = canonical(meta[i].addr);
                }
                let m = meta[i];
                let foreign = m.len == m.stride && is_ours(&bufs[i][..m.len]);
                if foreign {
                    self.on_foreign(&bufs[i][..m.len], m.addr);
                    continue;
                }
                if kept != i {
                    let (dst, src) = bufs.split_at_mut(i);
                    dst[kept][..m.len].copy_from_slice(&src[0][..m.len]);
                    meta[kept] = m;
                }
                kept += 1;
            }
            if kept > 0 {
                return Poll::Ready(Ok(kept));
            }
            // Everything was ours: poll again (registers the waker if nothing's left).
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        self.inner.max_transmit_segments()
    }

    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

impl Nat {
    /// Send one raw datagram from the QUIC socket.
    async fn send_raw(&self, to: SocketAddr, data: &[u8]) -> Result<()> {
        let t = Transmit { destination: to, ecn: None, contents: data, segment_size: None, src_ip: None };
        for _ in 0..20 {
            match self.0.try_send(&t) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => tokio::time::sleep(Duration::from_millis(5)).await,
                Err(e) => return Err(e.into()),
            }
        }
        bail!("socket busy")
    }

    /// This device's IPv6 address, if it has one that's good anywhere and the
    /// socket can use it.
    pub fn ipv6(&self) -> Option<IpAddr> {
        if !self.0.v6 {
            return None;
        }
        let s = std::net::UdpSocket::bind("[::]:0").ok()?;
        // Set aside for documentation. Nothing is sent: this only picks a route.
        s.connect("[2001:db8::1]:9").ok()?;
        s.local_addr().ok().map(|a| a.ip()).filter(|ip| om_proto::identity::is_public(*ip))
    }

    /// This socket's public address as seen from the internet, from the
    /// first STUN server that answers.
    pub async fn public_addr(&self) -> Result<SocketAddr> {
        let mut last = None;
        for server in STUN_SERVERS {
            match self.query(server).await {
                Ok(a) => return Ok(a),
                Err(e) => last = Some(e.context(format!("STUN {server}"))),
            }
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("no STUN servers")))
    }

    async fn query(&self, server: &str) -> Result<SocketAddr> {
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host(server).await.with_context(|| format!("look up {server}"))?.collect();
        // Only IPv4 is translated on the way.
        let to = addrs.iter().find(|a| a.is_ipv4()).copied().context("no IPv4 address")?;
        for attempt in 0..3u32 {
            let mut txid = [0u8; 12];
            getrandom::fill(&mut txid).map_err(|e| anyhow::anyhow!("random: {e}"))?;
            let (tx, rx) = oneshot::channel();
            self.0.waiters.lock().unwrap().insert(txid, tx);
            self.send_raw(to, &binding_request(&txid)).await?;
            let wait = Duration::from_millis(500 << attempt);
            match tokio::time::timeout(wait, rx).await {
                Ok(Ok(addr)) => return Ok(canonical(addr)),
                _ => {
                    self.0.waiters.lock().unwrap().remove(&txid);
                }
            }
        }
        bail!("no answer")
    }

    /// Open our router toward `peer`: send a few small packets so its replies
    /// are let in. Theirs may be dropped by their own router until they send
    /// to us, so keep at it for a few seconds.
    pub fn punch(&self, peer: SocketAddr) {
        let nat = self.clone();
        tokio::spawn(async move {
            for delay in [0u64, 50, 100, 200, 400, 800, 1500, 2500] {
                tokio::time::sleep(Duration::from_millis(delay)).await;
                // A zero-length-ish non-QUIC datagram: receivers drop it.
                if let Err(e) = nat.send_raw(peer, &PUNCH).await {
                    tracing::debug!("punch {peer}: {e:#}");
                    return;
                }
            }
        });
    }
}

/// A punch packet: small, so it can never be mistaken for QUIC (whose
/// packets are at least 21 bytes).
const PUNCH: [u8; 4] = [0, 0, 0, 0];

/// Our own traffic: a STUN message (first two bits 00, magic cookie) or a punch.
fn is_ours(d: &[u8]) -> bool {
    d == PUNCH || (d.len() >= 20 && d[0] & 0xC0 == 0 && d[4..8] == MAGIC_COOKIE.to_be_bytes())
}

fn canonical(a: SocketAddr) -> SocketAddr {
    SocketAddr::new(a.ip().to_canonical(), a.port())
}

fn binding_request(txid: &[u8; 12]) -> Vec<u8> {
    let mut b = Vec::with_capacity(20);
    b.extend_from_slice(&BINDING_REQUEST.to_be_bytes());
    b.extend_from_slice(&0u16.to_be_bytes()); // no attributes
    b.extend_from_slice(&MAGIC_COOKIE.to_be_bytes());
    b.extend_from_slice(txid);
    b
}

/// (transaction id, mapped address) from a STUN Binding success response.
fn parse_binding_response(b: &[u8]) -> Option<([u8; 12], SocketAddr)> {
    if b.len() < 20 || u16::from_be_bytes([b[0], b[1]]) != BINDING_RESPONSE {
        return None;
    }
    if u32::from_be_bytes(b[4..8].try_into().ok()?) != MAGIC_COOKIE {
        return None;
    }
    let len = u16::from_be_bytes([b[2], b[3]]) as usize;
    let txid: [u8; 12] = b[8..20].try_into().ok()?;
    let body = b.get(20..20 + len)?;
    let (mut xor, mut plain) = (None, None);
    let mut i = 0;
    while i + 4 <= body.len() {
        let t = u16::from_be_bytes([body[i], body[i + 1]]);
        let l = u16::from_be_bytes([body[i + 2], body[i + 3]]) as usize;
        let v = body.get(i + 4..i + 4 + l)?;
        match t {
            ATTR_XOR_MAPPED_ADDRESS => xor = parse_address(v, Some(&txid)),
            ATTR_MAPPED_ADDRESS => plain = parse_address(v, None),
            _ => {}
        }
        i += 4 + l.div_ceil(4) * 4;
    }
    Some((txid, xor.or(plain)?))
}

fn parse_address(v: &[u8], xor_txid: Option<&[u8; 12]>) -> Option<SocketAddr> {
    let family = *v.get(1)?;
    let mut port = u16::from_be_bytes([*v.get(2)?, *v.get(3)?]);
    let cookie = MAGIC_COOKIE.to_be_bytes();
    if xor_txid.is_some() {
        port ^= (MAGIC_COOKIE >> 16) as u16;
    }
    match family {
        0x01 => {
            let mut ip: [u8; 4] = v.get(4..8)?.try_into().ok()?;
            if xor_txid.is_some() {
                for (b, k) in ip.iter_mut().zip(cookie) {
                    *b ^= k;
                }
            }
            Some(SocketAddr::new(IpAddr::from(ip), port))
        }
        0x02 => {
            let mut ip: [u8; 16] = v.get(4..20)?.try_into().ok()?;
            if let Some(txid) = xor_txid {
                let key: Vec<u8> = cookie.iter().chain(txid.iter()).copied().collect();
                for (b, k) in ip.iter_mut().zip(key) {
                    *b ^= k;
                }
            }
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(ip)), port))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_xor_mapped_address() {
        // RFC 5769 section 2.2 test vector (IPv4 response), minus fingerprint checks.
        let txid = [0xb7, 0xe7, 0xa7, 0x01, 0xbc, 0x34, 0xd6, 0x86, 0xfa, 0x87, 0xdf, 0xae];
        let mut b = vec![0x01, 0x01, 0x00, 0x0c];
        b.extend_from_slice(&MAGIC_COOKIE.to_be_bytes());
        b.extend_from_slice(&txid);
        b.extend_from_slice(&[0x00, 0x20, 0x00, 0x08, 0x00, 0x01, 0xa1, 0x47, 0xe1, 0x12, 0xa6, 0x43]);
        let (id, addr) = parse_binding_response(&b).unwrap();
        assert_eq!(id, txid);
        assert_eq!(addr, "192.0.2.1:32853".parse().unwrap());
    }

    #[test]
    fn only_stun_and_punches_are_ours() {
        assert!(is_ours(&PUNCH));
        assert!(is_ours(&binding_request(&[7; 12])));
        // A QUIC short-header packet with the fixed bit cleared (greased) is QUIC's.
        let mut quic = vec![0x1d; 40];
        quic[4..8].copy_from_slice(&[9, 9, 9, 9]);
        assert!(!is_ours(&quic));
        assert!(!is_ours(&[0x41; 1200]));
        assert!(!is_ours(&[0, 0, 0]));
    }

    #[test]
    fn rejects_other_packets() {
        assert!(parse_binding_response(&[0x40; 40]).is_none());
        assert!(parse_binding_response(&binding_request(&[1; 12])).is_none()); // a request, not a response
    }
}
