//! The other ways to have a router forward a port, for those without UPnP:
//! PCP (RFC 6887) and the older NAT-PMP (RFC 6886). Both are one small packet
//! to the router and one back.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use tokio::net::UdpSocket;

const PORT: u16 = 5351;
const UDP: u8 = 17;

/// A port the router forwards. Asking again with the same one renews it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Forward {
    router: SocketAddr,
    /// This device, and the port it's on.
    local: SocketAddr,
    pub public: SocketAddr,
    /// Told to PCP routers, so only we can change it. `None`: it's NAT-PMP.
    nonce: Option<[u8; 12]>,
    /// The router keeps it for this long.
    pub lease: Duration,
}

/// Ask the router to forward UDP to `local`.
pub async fn map(local: SocketAddr, lease_secs: u32) -> Result<Forward, String> {
    let IpAddr::V4(me) = local.ip() else { return Err("no IPv4 address".into()) };
    map_at(SocketAddr::new(IpAddr::V4(gateway(me)), PORT), local, lease_secs).await
}

async fn map_at(router: SocketAddr, local: SocketAddr, lease_secs: u32) -> Result<Forward, String> {
    let IpAddr::V4(me) = local.ip() else { return Err("no IPv4 address".into()) };
    let mut nonce = [0u8; 12];
    getrandom::fill(&mut nonce).map_err(|e| e.to_string())?;
    // Both at once: a router that knows neither is silent, and waiting for that
    // twice takes long.
    let (pcp, pmp) = tokio::join!(pcp(router, me, local.port(), local.port(), nonce, lease_secs), pmp(router, me, local.port(), local.port(), lease_secs));
    let (found, nonce) = match (pcp, pmp) {
        (Ok(f), _) => (f, Some(nonce)),
        (_, Ok(f)) => (f, None),
        (Err(e), _) => return Err(e),
    };
    Ok(Forward { router, local, public: found.0, nonce, lease: Duration::from_secs(found.1.into()) })
}

impl Forward {
    pub async fn renew(&self, lease_secs: u32) -> Result<Self, String> {
        let IpAddr::V4(me) = self.local.ip() else { return Err("no IPv4 address".into()) };
        let (port, public) = (self.local.port(), self.public.port());
        let (public, lease) = match self.nonce {
            Some(n) => pcp(self.router, me, port, public, n, lease_secs).await?,
            None => pmp(self.router, me, port, public, lease_secs).await?,
        };
        Ok(Self { public, lease: Duration::from_secs(lease.into()), ..*self })
    }

    pub async fn remove(&self) -> Result<(), String> {
        let IpAddr::V4(me) = self.local.ip() else { return Ok(()) };
        match self.nonce {
            Some(n) => pcp(self.router, me, self.local.port(), 0, n, 0).await.map(drop),
            None => ask(self.router, me, &pmp_map(self.local.port(), 0, 0), |b| parse_pmp_map(b, self.local.port())).await.map(drop),
        }
    }
}

/// Send `question` until `read` makes something of what the router answers.
async fn ask<T>(router: SocketAddr, me: Ipv4Addr, question: &[u8], read: impl Fn(&[u8]) -> Option<Result<T, String>>) -> Result<T, String> {
    let s = UdpSocket::bind((me, 0)).await.map_err(|e| e.to_string())?;
    // Connected: answers from anyone else don't count.
    s.connect(router).await.map_err(|e| e.to_string())?;
    let mut buf = [0u8; 1100];
    for wait in [250, 500, 1000] {
        s.send(question).await.map_err(|e| e.to_string())?;
        let answer = async {
            loop {
                match s.recv(&mut buf).await {
                    Ok(n) => {
                        if let Some(r) = read(&buf[..n]) {
                            return r;
                        }
                    }
                    // Nothing listens there.
                    Err(e) => return Err(e.to_string()),
                }
            }
        };
        if let Ok(r) = tokio::time::timeout(Duration::from_millis(wait), answer).await {
            return r;
        }
    }
    Err("the router didn't answer".into())
}

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_be_bytes([b[i], b[i + 1]])
}

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

// ------------------------------------------------------------------ NAT-PMP

async fn pmp(router: SocketAddr, me: Ipv4Addr, local: u16, wanted: u16, lease: u32) -> Result<(SocketAddr, u32), String> {
    let ip = ask(router, me, &[0, 0], parse_pmp_address).await?;
    let (port, lease) = ask(router, me, &pmp_map(local, wanted, lease), |b| parse_pmp_map(b, local)).await?;
    Ok((SocketAddr::new(IpAddr::V4(ip), port), lease))
}

fn pmp_map(local: u16, wanted: u16, lease: u32) -> Vec<u8> {
    let mut b = vec![0, 1, 0, 0]; // version, map UDP
    b.extend(local.to_be_bytes());
    b.extend(wanted.to_be_bytes());
    b.extend(lease.to_be_bytes());
    b
}

fn pmp_refused(b: &[u8]) -> Option<String> {
    Some(u16_at(b, 2)).filter(|code| *code != 0).map(|code| format!("NAT-PMP error {code}"))
}

fn parse_pmp_address(b: &[u8]) -> Option<Result<Ipv4Addr, String>> {
    if b.len() < 4 || b[0] != 0 || b[1] != 128 {
        return None;
    }
    if let Some(e) = pmp_refused(b) {
        return Some(Err(e));
    }
    (b.len() >= 12).then(|| Ok(Ipv4Addr::new(b[8], b[9], b[10], b[11])))
}

/// The public port, and for how many seconds.
fn parse_pmp_map(b: &[u8], local: u16) -> Option<Result<(u16, u32), String>> {
    if b.len() < 4 || b[0] != 0 || b[1] != 129 {
        return None;
    }
    if let Some(e) = pmp_refused(b) {
        return Some(Err(e));
    }
    (b.len() >= 16 && u16_at(b, 8) == local).then(|| Ok((u16_at(b, 10), u32_at(b, 12))))
}

// ---------------------------------------------------------------------- PCP

async fn pcp(router: SocketAddr, me: Ipv4Addr, local: u16, wanted: u16, nonce: [u8; 12], lease: u32) -> Result<(SocketAddr, u32), String> {
    ask(router, me, &pcp_map(me, local, wanted, nonce, lease), |b| parse_pcp_map(b, local, &nonce)).await
}

fn pcp_map(me: Ipv4Addr, local: u16, wanted: u16, nonce: [u8; 12], lease: u32) -> Vec<u8> {
    let mut b = vec![2, 1, 0, 0]; // version, MAP
    b.extend(lease.to_be_bytes());
    b.extend(me.to_ipv6_mapped().octets());
    b.extend(nonce);
    b.extend([UDP, 0, 0, 0]);
    b.extend(local.to_be_bytes());
    b.extend(wanted.to_be_bytes());
    b.extend(Ipv4Addr::UNSPECIFIED.to_ipv6_mapped().octets()); // any public address
    b
}

fn parse_pcp_map(b: &[u8], local: u16, nonce: &[u8; 12]) -> Option<Result<(SocketAddr, u32), String>> {
    if b.len() < 4 || b[0] != 2 || b[1] != 0x81 {
        return None;
    }
    if b[3] != 0 {
        return Some(Err(format!("PCP error {}", b[3])));
    }
    if b.len() < 60 || b[24..36] != nonce[..] || b[36] != UDP || u16_at(b, 40) != local {
        return None;
    }
    let ip: [u8; 16] = b[44..60].try_into().ok()?;
    Some(Ok((SocketAddr::new(Ipv6Addr::from(ip).to_canonical(), u16_at(b, 42)), u32_at(b, 4))))
}

// ------------------------------------------------------------------- router

/// The router's address. Where the system won't say: the first one of this
/// network, where home routers are.
fn gateway(me: Ipv4Addr) -> Ipv4Addr {
    let [a, b, c, _] = me.octets();
    system_gateway().filter(|g| !g.is_unspecified()).unwrap_or(Ipv4Addr::new(a, b, c, 1))
}

#[cfg(windows)]
fn system_gateway() -> Option<Ipv4Addr> {
    use windows::Win32::NetworkManagement::IpHelper::{GetBestRoute2, MIB_IPFORWARD_ROW2};
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_INET};
    let mut to = SOCKADDR_INET::default();
    let (mut row, mut from) = (MIB_IPFORWARD_ROW2::default(), SOCKADDR_INET::default());
    // SAFETY: plain structs that live through the call; the family says which
    // part of each union counts.
    unsafe {
        to.Ipv4.sin_family = AF_INET;
        to.Ipv4.sin_addr.S_un.S_addr = u32::from_ne_bytes([192, 0, 2, 1]);
        GetBestRoute2(None, 0, None, &to, 0, &mut row, &mut from).ok().ok()?;
        (row.NextHop.si_family == AF_INET).then(|| Ipv4Addr::from(row.NextHop.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes()))
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn system_gateway() -> Option<Ipv4Addr> {
    // (Android doesn't let apps read it.)
    parse_routes(&std::fs::read_to_string("/proc/net/route").ok()?)
}

#[cfg(target_os = "macos")]
fn system_gateway() -> Option<Ipv4Addr> {
    let out = std::process::Command::new("/sbin/route").args(["-n", "get", "default"]).output().ok()?;
    String::from_utf8_lossy(&out.stdout).lines().find_map(|l| l.trim().strip_prefix("gateway:")?.trim().parse().ok())
}

#[cfg(not(any(windows, target_os = "linux", target_os = "android", target_os = "macos")))]
fn system_gateway() -> Option<Ipv4Addr> {
    None
}

/// The default route with the lowest metric.
#[cfg(any(target_os = "linux", target_os = "android", test))]
fn parse_routes(table: &str) -> Option<Ipv4Addr> {
    let routes = table.lines().skip(1).filter_map(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        let (to, via, metric) = (f.get(1)?, f.get(2)?, f.get(6)?.parse::<u32>().ok()?);
        let via = u32::from_str_radix(via, 16).ok().filter(|v| *v != 0)?;
        // As the kernel has it in memory: the address's own order, on any machine.
        (*to == "00000000").then(|| (metric, Ipv4Addr::from(via.to_ne_bytes())))
    });
    routes.min_by_key(|r| r.0).map(|r| r.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A router on this machine, that knows one of the two.
    async fn router(pcp: bool) -> SocketAddr {
        let s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let at = s.local_addr().unwrap();
        tokio::spawn(async move {
            let mut b = [0u8; 100];
            while let Ok((n, from)) = s.recv_from(&mut b).await {
                let q = &b[..n];
                let answer = match (q[0], pcp) {
                    (0, false) if q[1] == 0 => vec![0, 128, 0, 0, 0, 0, 0, 1, 81, 2, 69, 160],
                    (0, false) => [&[0, 129, 0, 0, 0, 0, 0, 1][..], &q[4..6], &4000u16.to_be_bytes(), &q[8..12]].concat(),
                    (2, true) => {
                        let mut a = q.to_vec();
                        (a[1], a[3]) = (0x81, 0);
                        a[8..24].fill(0);
                        a[42..44].copy_from_slice(&5000u16.to_be_bytes());
                        a[44..60].copy_from_slice(&Ipv4Addr::new(81, 2, 69, 160).to_ipv6_mapped().octets());
                        a
                    }
                    // What NAT-PMP routers say to PCP: version 0, unsupported.
                    (_, false) => vec![0, 128 + q[1], 0, 1, 0, 0, 0, 1],
                    _ => continue,
                };
                let _ = s.send_to(&answer, from).await;
            }
        });
        at
    }

    #[tokio::test]
    async fn either_kind_of_router_forwards() {
        let local = "127.0.0.1:47800".parse().unwrap();
        for (pcp, port) in [(false, 4000), (true, 5000)] {
            let f = map_at(router(pcp).await, local, 3600).await.unwrap();
            assert_eq!((f.public, f.lease.as_secs()), (SocketAddr::from(([81, 2, 69, 160], port)), 3600));
            assert_eq!(f.nonce.is_some(), pcp);
            assert_eq!(f.renew(3600).await.unwrap(), f);
            f.remove().await.unwrap();
        }
    }

    #[test]
    fn refusals_and_strangers() {
        assert!(matches!(parse_pmp_map(&[0, 129, 0, 2, 0, 0, 0, 1], 47800), Some(Err(_))));
        assert!(parse_pmp_map(&[0, 128, 0, 0], 47800).is_none());
        let mut other = pcp_map(Ipv4Addr::LOCALHOST, 47800, 47800, [1; 12], 60);
        (other[1], other[3]) = (0x81, 0);
        assert!(parse_pcp_map(&other, 47800, &[2; 12]).is_none());
        assert!(matches!(parse_pcp_map(&other, 47800, &[1; 12]), Some(Ok(_))));
        other[3] = 8;
        assert!(matches!(parse_pcp_map(&other[..24], 47800, &[1; 12]), Some(Err(_))));
    }

    #[test]
    fn finds_the_default_route() {
        let table = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\nwlan0\t00000000\t0101A8C0\t3\t0\t0\t600\t0\neth0\t00000000\t0201A8C0\t3\t0\t0\t100\t0\neth0\t0001A8C0\t00000000\t1\t0\t0\t100\t0\n";
        if cfg!(target_endian = "little") {
            assert_eq!(parse_routes(table), Some(Ipv4Addr::new(192, 168, 1, 2)));
        }
        assert_eq!(parse_routes(""), None);
    }
}
