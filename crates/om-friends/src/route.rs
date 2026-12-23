//! Reaching a friend's device: the identity server introduces us, then both
//! sides send to each other at once, which opens both routers.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use om_net::quinn::{Connection, Endpoint};
use om_net::Identity;
use om_proto::identity::{normalise_username, IdEvent, IdRequest};

use crate::account::IdLink;

/// Which device of which friend, and who's asking.
#[derive(Debug, Clone)]
pub struct To {
    pub server: String,
    /// Our sign-in there.
    pub token: String,
    pub friend: String,
    /// None: the only one they're sharing.
    pub machine: Option<u64>,
    /// What it's called, for finding it when it has reconnected since (its
    /// number changes then). Empty: not known.
    pub name: String,
}

/// A connection to a friend's device, proven to be the one the server meant.
pub struct Reached {
    pub endpoint: Endpoint,
    pub conn: Connection,
    /// Tells the host who we are, instead of a name we made up.
    pub ticket: String,
}

/// Turn the errors an incompatible (older) host produces into a readable reason.
pub fn incompatible_or(e: anyhow::Error) -> anyhow::Error {
    let s = format!("{e:#}");
    // An older host rejects our ALPN during TLS, or closes with its own reason.
    if s.contains("no_application_protocol") || s.contains("no application protocol") || s.contains("NoApplicationProtocol") || s.contains("incompatible") {
        anyhow::anyhow!("This host runs a different, incompatible version of Odin's Mirror. Both devices need the same version.")
    } else {
        e.context("connect")
    }
}

pub async fn dial(id: &Identity, to: &To) -> Result<Reached> {
    let friend = &to.friend;
    // Find this socket's public address (STUN) while signing in: the host
    // sends to exactly that address to open its router for us.
    let (endpoint, nat) = om_net::client_endpoint(None, id)?;
    // The other ways to this socket: IPv6, and from the same network.
    let port = endpoint.local_addr()?.port();
    let others: Vec<_> = nat.ipv6().into_iter().chain(om_net::local_ip()).map(|ip| SocketAddr::new(ip, port)).collect();
    let stun = tokio::spawn(async move { tokio::time::timeout(Duration::from_secs(5), nat.public_addr()).await.ok().and_then(|r| r.ok()) });
    let mut link = IdLink::open(&to.server).await?;
    if let Err(reason) = link.sign_in(IdRequest::Resume { token: to.token.clone() }).await? {
        bail!("{reason}");
    }
    let machine = match to.machine {
        Some(m) => m,
        None => only_machine(&mut link, friend).await?,
    };
    let from = stun.await.ok().flatten();
    if from.is_none() {
        tracing::warn!("couldn't find this device's public address (STUN); only a forwarded port, IPv6 or the LAN will work");
    }
    link.send(&if link.can_reach() {
        IdRequest::Reach { username: friend.clone(), machine, name: to.name.clone(), from: from.into_iter().chain(others).collect() }
    } else {
        IdRequest::Connect { username: friend.clone(), machine, from }
    })
    .await?;
    let (ticket, fingerprint, host_name, candidates) = loop {
        match tokio::time::timeout(Duration::from_secs(15), link.recv()).await.context("the identity server didn't answer")? {
            Some(IdEvent::Route { ticket, fingerprint, host_name, candidates }) => break (ticket, fingerprint, host_name, candidates),
            Some(IdEvent::Notice { message }) => bail!("{message}"),
            Some(_) => {}
            None => bail!("lost the connection to the identity server"),
        }
    };
    tracing::info!("introduced to {friend}'s {host_name}; trying {candidates:?}");

    // Race every candidate; the first to complete the handshake wins.
    let cfg = om_net::punching_config(&fingerprint, id)?;
    let mut tries = tokio::task::JoinSet::new();
    for (i, addr) in candidates.iter().copied().enumerate() {
        let connecting = endpoint.connect_with(cfg.clone(), addr, "odins-mirror");
        tries.spawn(async move {
            // Give the first (best) candidate a head start so a reachable LAN
            // address isn't beaten by a hairpinned public one.
            tokio::time::sleep(Duration::from_millis(50 * i as u64)).await;
            let r = match connecting {
                Ok(c) => c.await.map_err(anyhow::Error::from),
                Err(e) => Err(anyhow::Error::from(e)),
            };
            (addr, r)
        });
    }
    let deadline = tokio::time::sleep(Duration::from_secs(12));
    tokio::pin!(deadline);
    let mut last_err = None;
    let mut listening = true;
    let conn: Option<Connection> = loop {
        tokio::select! {
            r = tries.join_next() => match r {
                Some(Ok((addr, Ok(conn)))) => {
                    tracing::info!("reached {friend}'s {host_name} at {addr}");
                    break Some(conn);
                }
                Some(Ok((addr, Err(e)))) => {
                    tracing::debug!("{addr}: {e:#}");
                    if !e.to_string().contains("timed out") {
                        last_err = Some(e);
                    }
                }
                Some(Err(_)) => {}
                None => break None,
            },
            // The server makes sure the host is there, and says so if it isn't.
            ev = link.recv(), if listening => match ev {
                Some(IdEvent::Notice { message }) => bail!("{message}"),
                Some(_) => {}
                None => listening = false,
            },
            _ = &mut deadline => break None,
        }
    };
    // Done with the server; the host connection carries on alone.
    link.close().await;
    let Some(conn) = conn else {
        if let Some(e) = last_err {
            return Err(incompatible_or(e));
        }
        bail!(
            "Couldn't reach {host_name}. The two networks don't let each other in (strict NAT). Turning on UPnP or NAT-PMP on its router, or forwarding UDP {} there, usually fixes this.",
            candidates.first().map_or(47800, |a| a.port())
        );
    };
    tries.abort_all();
    Ok(Reached { endpoint, conn, ticket })
}

/// Pick the friend's device from the friend list sent after sign-in.
async fn only_machine(link: &mut IdLink, friend: &str) -> Result<u64> {
    loop {
        match tokio::time::timeout(Duration::from_secs(10), link.recv()).await.context("the identity server didn't answer")? {
            Some(IdEvent::Friends(list)) => {
                let f = list
                    .friends
                    .iter()
                    .find(|f| f.username == normalise_username(friend))
                    .with_context(|| format!("{friend} isn't one of your friends"))?;
                return match f.machines.as_slice() {
                    [] => bail!("{friend} isn't sharing a computer right now"),
                    [m] => Ok(m.id),
                    many => bail!(
                        "{friend} is sharing several computers; pick one with --machine: {}",
                        many.iter().map(|m| format!("{} = {}", m.id, m.name)).collect::<Vec<_>>().join(", ")
                    ),
                };
            }
            Some(_) => {}
            None => bail!("lost the connection to the identity server"),
        }
    }
}
