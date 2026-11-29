//! While sharing and signed in: tell the identity server this PC is
//! available to friends, and open the router for each friend it introduces.
//!
//! The server sits behind an HTTPS proxy and never sees our UDP traffic, so
//! this PC finds its own public address: every 20 s it asks a STUN server
//! **from the sharing socket** what address the router gave that socket.
//! That's where a friend's packets need to go, and the regular traffic also
//! stops the router forgetting the mapping.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use om_net::Nat;
use om_proto::identity::{HostAd, IdEvent, IdRequest};
use tokio::sync::watch;

use super::upnp::UpnpStatus;
use super::HostState;
use crate::account::{IdLink, SavedAccount};

#[derive(Debug, Clone, PartialEq, Default)]
pub enum PresenceStatus {
    /// Not signed in (or not sharing).
    #[default]
    Off,
    Connecting,
    /// Friends see this PC.
    Online { username: String },
    Failed(String),
}

/// One-time tickets the identity server handed out for friends about to connect.
pub const TICKET_TTL: Duration = Duration::from_secs(60);
const STUN_EVERY: Duration = Duration::from_secs(20);

pub fn spawn(
    rt: &tokio::runtime::Handle,
    nat: Nat,
    port: u16,
    state: Arc<HostState>,
    mut login: watch::Receiver<Option<SavedAccount>>,
    upnp: Arc<Mutex<UpnpStatus>>,
    status: Arc<Mutex<PresenceStatus>>,
) -> tokio::task::JoinHandle<()> {
    rt.spawn(async move {
        // Public address of the sharing socket, kept fresh in the background.
        let (public_tx, public) = watch::channel(None::<SocketAddr>);
        let stun = {
            let nat = nat.clone();
            let mut signed_in = login.clone();
            tokio::spawn(async move {
                loop {
                    // Only signed-in hosts need (or ask for) their public address.
                    if signed_in.borrow_and_update().is_none() {
                        if signed_in.changed().await.is_err() {
                            return;
                        }
                        continue;
                    }
                    match nat.public_addr().await {
                        Ok(a) => {
                            public_tx.send_if_modified(|p| (*p != Some(a)).then(|| *p = Some(a)).is_some());
                        }
                        Err(e) => tracing::debug!("public address: {e:#}"),
                    }
                    tokio::time::sleep(STUN_EVERY).await;
                }
            })
        };
        let _stop_stun = AbortOnDrop(stun);

        let set = |s: PresenceStatus| *status.lock().unwrap() = s;
        let mut backoff = Duration::from_secs(1);
        loop {
            let Some(acc) = login.borrow_and_update().clone() else {
                set(PresenceStatus::Off);
                if login.changed().await.is_err() {
                    return;
                }
                continue;
            };
            set(PresenceStatus::Connecting);
            let why = match session(&nat, port, &state, &acc, &mut login, &upnp, public.clone(), &status).await {
                Ok(()) => {
                    backoff = Duration::from_secs(1);
                    continue; // sign-in changed: start over with the new one
                }
                Err(e) => format!("{e:#}"),
            };
            tracing::info!("identity server: {why}");
            set(PresenceStatus::Failed(why));
            tokio::select! {
                _ = tokio::time::sleep(backoff) => {}
                r = login.changed() => if r.is_err() { return },
            }
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
    })
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Runs until the connection drops (`Err`) or the sign-in changes (`Ok`).
#[allow(clippy::too_many_arguments)]
async fn session(
    nat: &Nat,
    port: u16,
    state: &Arc<HostState>,
    acc: &SavedAccount,
    login: &mut watch::Receiver<Option<SavedAccount>>,
    upnp: &Arc<Mutex<UpnpStatus>>,
    mut public: watch::Receiver<Option<SocketAddr>>,
    status: &Arc<Mutex<PresenceStatus>>,
) -> anyhow::Result<()> {
    let mut link = IdLink::open(&acc.server).await?;
    if let Err(reason) = link.sign_in(IdRequest::Resume { token: acc.token.clone() }).await? {
        anyhow::bail!("{reason}");
    }
    // Give the first STUN answer a moment, so friends get a usable address at once.
    let _ = tokio::time::timeout(Duration::from_secs(3), public.wait_for(Option::is_some)).await;
    let mut ad = advert(state, port, upnp, *public.borrow());
    link.send(&IdRequest::Hosting(Some(ad.clone()))).await?;
    match ad.public {
        Some(p) => tracing::info!("friends of {} can see this PC (public address {p})", acc.username),
        None => tracing::info!("friends of {} can see this PC (public address unknown: friends may only reach it via UPnP or the LAN)", acc.username),
    }
    *status.lock().unwrap() = PresenceStatus::Online { username: acc.username.clone() };

    let mut tick = tokio::time::interval(Duration::from_secs(5));
    loop {
        tokio::select! {
            ev = link.recv() => match ev {
                Some(IdEvent::Incoming { ticket, from, addr }) => {
                    tracing::info!("identity server: {from} is connecting{}", addr.map(|a| format!(" from {a}")).unwrap_or_default());
                    {
                        let mut t = state.tickets.lock().unwrap();
                        t.retain(|_, (_, at)| at.elapsed() < TICKET_TTL);
                        t.insert(ticket, (from, Instant::now()));
                    }
                    if let Some(a) = addr {
                        nat.punch(a);
                    }
                }
                Some(_) => {}
                None => anyhow::bail!("lost the connection"),
            },
            _ = tick.tick() => {
                let now = advert(state, port, upnp, *public.borrow());
                if now != ad {
                    link.send(&IdRequest::Hosting(Some(now.clone()))).await?;
                    ad = now;
                }
            }
            r = login.changed() => {
                if r.is_err() || login.borrow().as_ref() != Some(acc) {
                    let _ = link.send(&IdRequest::Hosting(None)).await;
                    link.close().await;
                    return Ok(());
                }
            }
        }
    }
}

fn advert(state: &HostState, port: u16, upnp: &Mutex<UpnpStatus>, public: Option<SocketAddr>) -> HostAd {
    let forwarded = match &*upnp.lock().unwrap() {
        UpnpStatus::Forwarded { public, carrier_nat: false } => Some(*public),
        _ => None,
    };
    HostAd {
        name: state.host_name.clone(),
        fingerprint: state.fingerprint.clone(),
        lan: super::local_ip().map(|ip| SocketAddr::new(ip, port)).into_iter().collect(),
        public,
        forwarded,
        // Every connection is approved by hand at this PC; friends can always ask.
        accepts_friends: true,
    }
}
