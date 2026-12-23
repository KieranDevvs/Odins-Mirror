//! A trusted device's side: pair with a host once, then send it commands
//! (sleep, turn off…) without watching it. Used by both apps.
//!
//! The device only ever *asks* to be trusted. The host's decision lives on
//! the host, keyed by this device's proven certificate; nothing kept here
//! grants anything, and the host can take it back at any time.

pub mod fleet;
pub mod remember;
pub mod media;
pub mod pads;
pub mod pointer;
pub mod releases;
pub mod view;

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use fleet::Target;
use om_friends::route;
use om_net::quinn::{Connection, ConnectionError, Endpoint, RecvStream, SendStream};
use om_net::Identity;
use om_proto::{ClientMsg, HostCommand, HostMsg, HostStatus};

pub const DEFAULT_PORT: u16 = 47800;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("No reply. It may be asleep, off or on another network.")]
    Unreachable,
    #[error("It doesn't trust this device. Pair again to ask.")]
    NotTrusted,
    #[error("A different computer answered at this address, so nothing was sent.")]
    WrongHost,
    #[error("{0}")]
    Other(String),
}

impl From<anyhow::Error> for Error {
    fn from(e: anyhow::Error) -> Self {
        Self::Other(format!("{e:#}"))
    }
}

/// "192.168.1.20" -> "192.168.1.20:47800"; addresses with a port stay as they are.
pub fn with_default_port(address: &str) -> String {
    let a = address.trim();
    if a.parse::<SocketAddr>().is_ok() {
        return a.into();
    }
    if let Ok(ip) = a.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        return SocketAddr::new(ip, DEFAULT_PORT).to_string();
    }
    match a.rsplit_once(':') {
        Some((_, port)) if port.parse::<u16>().is_ok() => a.into(),
        _ => format!("{a}:{DEFAULT_PORT}"),
    }
}

struct Link {
    _endpoint: Endpoint,
    conn: Connection,
    send: SendStream,
    recv: RecvStream,
}

async fn dial(id: &Identity, address: &str, pin: Option<&str>) -> Result<Link, Error> {
    let address = with_default_port(address);
    let addr = tokio::time::timeout(Duration::from_secs(5), tokio::net::lookup_host(&address))
        .await
        .map_err(|_| Error::Unreachable)?
        .map_err(|_| Error::Other(format!("Can't find {address}.")))?
        .next()
        .ok_or(Error::Unreachable)?;
    let (endpoint, _nat) = om_net::client_endpoint(pin, id)?;
    let connecting = endpoint.connect(addr, "odins-mirror").map_err(|e| Error::Other(e.to_string()))?;
    let conn = match tokio::time::timeout(Duration::from_secs(5), connecting).await {
        Ok(Ok(c)) => c,
        Err(_) | Ok(Err(ConnectionError::TimedOut)) => return Err(Error::Unreachable),
        // Our own check of the host's certificate, before anything is sent.
        Ok(Err(e)) if e.to_string().contains("does not match pinned") => return Err(Error::WrongHost),
        Ok(Err(e)) => return Err(Error::Other(e.to_string())),
    };
    greet(endpoint, conn).await
}

/// The version check every connection starts with.
async fn greet(endpoint: Endpoint, conn: Connection) -> Result<Link, Error> {
    let (mut send, mut recv) = conn.open_bi().await.map_err(|e| Error::Other(e.to_string()))?;
    om_net::send_version(&mut send).await?;
    let reply = tokio::time::timeout(Duration::from_secs(10), om_net::read_handshake_reply(&mut recv))
        .await
        .map_err(|_| Error::Unreachable)??;
    if !reply.accepted {
        return Err(Error::Other(reply.reason));
    }
    Ok(Link { _endpoint: endpoint, conn, send, recv })
}

/// Get to `to`: by its address, or else (`server`) through the identity server.
/// `by_address`: whether to try that at all; it may be known not to work.
async fn reach(id: &Identity, to: &Target, by_address: bool, server: bool) -> Result<Link, Error> {
    let mut failed = Error::Unreachable;
    if let Some(address) = to.address.as_ref().filter(|_| by_address) {
        match dial(id, address, to.fingerprint.as_deref()).await {
            Ok(l) => return Ok(l),
            Err(e) => failed = e,
        }
    }
    let Some(through) = to.through.as_ref().filter(|_| server) else { return Err(failed) };
    let r = route::dial(id, through).await?;
    // The server said who to expect there; what's known here comes first.
    if to.fingerprint.is_some() && om_net::peer_fingerprint(&r.conn) != to.fingerprint {
        return Err(Error::WrongHost);
    }
    greet(r.endpoint, r.conn).await
}

impl Link {
    async fn next(&mut self) -> Result<HostMsg, Error> {
        next(&self.conn, &mut self.recv).await
    }
}

async fn next(conn: &Connection, recv: &mut RecvStream) -> Result<HostMsg, Error> {
    match om_net::read_msg::<HostMsg>(recv).await {
        Ok(Some(HostMsg::Bye { reason })) if reason == om_proto::NOT_TRUSTED => Err(Error::NotTrusted),
        Ok(Some(HostMsg::Bye { reason })) => Err(Error::Other(format!("Refused: {reason}."))),
        Ok(Some(m)) => Ok(m),
        Ok(None) => Err(Error::Other("It hung up.".into())),
        Err(e) => match conn.close_reason() {
            Some(ConnectionError::ApplicationClosed(c)) if c.reason == om_proto::REVOKED.as_bytes() => Err(Error::NotTrusted),
            Some(ConnectionError::ApplicationClosed(c)) if c.reason.as_ref() == b"host stopped sharing" => Err(Error::Other("It's no longer shared.".into())),
            Some(ConnectionError::ApplicationClosed(c)) if c.reason.as_ref() == b"disconnected by the host" => Err(Error::Other("You were disconnected there.".into())),
            Some(ConnectionError::TimedOut) => Err(Error::Unreachable),
            _ => Err(e.into()),
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paired {
    pub host_name: String,
    /// The host's own fingerprint: only ever talk to this computer from now on.
    pub fingerprint: String,
}

/// Ask a host to trust this device. `code` is called with the code to show;
/// the person at the host compares it with theirs before saying yes, which
/// proves to both sides that nobody sits in between. Waits for the answer.
/// If its fingerprint is known already, only that very host is asked.
pub async fn pair(id: &Identity, to: &Target, name: &str, code: impl FnOnce(String)) -> Result<Paired, Error> {
    let mut l = reach(id, to, true, true).await?;
    let fingerprint = om_net::peer_fingerprint(&l.conn).ok_or(Error::Other("The computer has no key.".into()))?;
    om_net::write_msg(&mut l.send, &ClientMsg::Pair { name: name.into() }).await?;
    let mut code = Some(code);
    loop {
        match l.next().await? {
            HostMsg::AwaitingApproval => {
                if let Some(f) = code.take() {
                    f(om_net::pairing_code(&l.conn)?);
                }
            }
            HostMsg::Trusted { host_name } => {
                l.conn.close(0u32.into(), b"done");
                return Ok(Paired { host_name, fingerprint });
            }
            _ => return Err(Error::Other("Unexpected answer.".into())),
        }
    }
}

/// An open line for commands to a host that trusts this device.
pub struct Remote {
    link: Link,
    pub status: HostStatus,
}

impl Remote {
    /// Anyone but the host meant is refused before a single command is sent:
    /// known by its fingerprint, from pairing, or else vouched for by the
    /// identity server. For `by_address` and `server`, see `reach`.
    pub async fn open(id: &Identity, to: &Target, by_address: bool, server: bool) -> Result<Self, Error> {
        if to.fingerprint.as_ref().map_or(to.through.is_none(), |f| f.is_empty()) {
            return Err(Error::WrongHost);
        }
        let mut link = reach(id, to, by_address, server).await?;
        om_net::write_msg(&mut link.send, &ClientMsg::Control).await?;
        match link.next().await? {
            HostMsg::Status(status) => Ok(Self { link, status }),
            _ => Err(Error::Other("Unexpected answer.".into())),
        }
    }

    pub async fn command(&mut self, cmd: HostCommand) -> Result<(), Error> {
        om_net::write_msg(&mut self.link.send, &ClientMsg::Command(cmd)).await?;
        match tokio::time::timeout(Duration::from_secs(15), self.link.next()).await.map_err(|_| Error::Unreachable)?? {
            HostMsg::CommandResult(r) => r.map_err(Error::Other),
            _ => Err(Error::Other("Unexpected answer.".into())),
        }
    }

    pub fn close(self) {
        self.link.conn.close(0u32.into(), b"done");
    }
}

/// Wake-on-LAN: works on the same network, if the computer has it turned on.
/// Nothing answers, so all this can say is that it was sent.
pub async fn wake(addresses: &[[u8; 6]]) -> Result<(), Error> {
    if addresses.is_empty() {
        return Err(Error::Other("This computer's network address isn't known yet.".into()));
    }
    let s = tokio::net::UdpSocket::bind("0.0.0.0:0").await.map_err(|e| Error::Other(e.to_string()))?;
    s.set_broadcast(true).map_err(|e| Error::Other(e.to_string()))?;
    let mut sent = Err(Error::Other("No network to send it on.".into()));
    for _ in 0..3 {
        for a in addresses {
            if s.send_to(&magic_packet(a), (Ipv4Addr::BROADCAST, 9)).await.is_ok() {
                sent = Ok(());
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    sent
}

fn magic_packet(address: &[u8; 6]) -> Vec<u8> {
    let mut p = vec![0xff; 6];
    for _ in 0..16 {
        p.extend_from_slice(address);
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports() {
        assert_eq!(with_default_port(" 192.168.1.20 "), "192.168.1.20:47800");
        assert_eq!(with_default_port("192.168.1.20:5000"), "192.168.1.20:5000");
        assert_eq!(with_default_port("my-pc.local"), "my-pc.local:47800");
        assert_eq!(with_default_port("my-pc.local:1"), "my-pc.local:1");
        assert_eq!(with_default_port("fe80::1"), "[fe80::1]:47800");
        assert_eq!(with_default_port("[fe80::1]:9"), "[fe80::1]:9");
    }

    #[test]
    fn magic() {
        let p = magic_packet(&[1, 2, 3, 4, 5, 6]);
        assert_eq!(p.len(), 102);
        assert_eq!(&p[..12], &[255, 255, 255, 255, 255, 255, 1, 2, 3, 4, 5, 6]);
    }
}
