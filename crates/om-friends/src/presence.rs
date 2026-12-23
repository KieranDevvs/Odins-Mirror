//! While sharing and signed in: have the account's connection tell the identity
//! server that this device is available to friends, and open the router for each
//! friend it introduces.
//!
//! The server sits behind an HTTPS proxy and never sees our UDP traffic, so
//! this device finds its own public address: every 20 s it asks a STUN server
//! **from the sharing socket** what address the router gave that socket.
//! That's where a friend's packets need to go, and the regular traffic also
//! stops the router forgetting the mapping.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use om_net::Nat;
use om_proto::identity::HostAd;
use tokio::sync::watch;

use crate::account::{Line, Phase};
use crate::upnp::UpnpStatus;

#[derive(Debug, Clone, PartialEq, Default)]
pub enum PresenceStatus {
    /// Not signed in (or not sharing).
    #[default]
    Off,
    Connecting,
    /// Friends see this device.
    Online { username: String },
    Failed(String),
}

/// How long a ticket is good for.
const TICKET_TTL: Duration = Duration::from_secs(60);
const STUN_EVERY: Duration = Duration::from_secs(20);

/// One-time tickets for friends the identity server introduced: they prove who
/// is connecting.
#[derive(Default)]
pub struct Tickets {
    waiting: Mutex<HashMap<String, (String, Instant)>>,
    /// Who this device is signed in as.
    me: Mutex<String>,
}

impl Tickets {
    pub(crate) fn add(&self, ticket: String, from: String, me: &str) {
        *self.me.lock().unwrap() = me.into();
        let mut t = self.waiting.lock().unwrap();
        t.retain(|_, (_, at)| at.elapsed() < TICKET_TTL);
        t.insert(ticket, (from, Instant::now()));
    }

    fn remove(&self, ticket: &str) -> Option<(String, Instant)> {
        self.waiting.lock().unwrap().remove(ticket)
    }

    /// Whether that's us: another device on the same account.
    pub fn is_me(&self, user: &str) -> bool {
        !user.is_empty() && *self.me.lock().unwrap() == user
    }

    /// Use up a friend's ticket; whose it was. The viewer can arrive a moment
    /// before the server's notice about it, so wait briefly for unknown ones.
    pub async fn take(&self, ticket: &str) -> Option<String> {
        for _ in 0..15 {
            if let Some((user, at)) = self.remove(ticket) {
                return (at.elapsed() < TICKET_TTL).then_some(user);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        None
    }
}

/// The device being shared, as friends are told about it.
pub struct Device {
    pub name: Box<dyn Fn() -> String + Send + Sync>,
    pub fingerprint: String,
    pub lan: Box<dyn Fn() -> Option<IpAddr> + Send + Sync>,
    pub tickets: Arc<Tickets>,
}

/// What the account's connection tells the server, and does for who it introduces.
pub(crate) struct Shared {
    pub ad: HostAd,
    pub nat: Nat,
    pub tickets: Arc<Tickets>,
    /// Which `spawn` it's from: sharing may have been restarted since.
    from: u64,
}

pub fn spawn(
    rt: &tokio::runtime::Handle,
    nat: Nat,
    port: u16,
    device: Device,
    line: Line,
    upnp: Arc<Mutex<UpnpStatus>>,
    status: Arc<Mutex<PresenceStatus>>,
) -> tokio::task::JoinHandle<()> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let shown = Shown { shared: line.shared.clone(), from: NEXT.fetch_add(1, Ordering::Relaxed) };
    let (mut login, mut phase) = (line.login, line.phase);
    rt.spawn(async move {
        // Public address of the sharing socket, kept fresh in the background.
        let (public_tx, mut public) = watch::channel(None::<SocketAddr>);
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
        let mut waited = false;
        loop {
            let Some(acc) = login.borrow_and_update().clone() else {
                shown.set(None);
                set(PresenceStatus::Off);
                if login.changed().await.is_err() {
                    return;
                }
                continue;
            };
            if !waited {
                set(PresenceStatus::Connecting);
                // Give the first STUN answer a moment, so friends get a usable address at once.
                let _ = tokio::time::timeout(Duration::from_secs(3), public.wait_for(Option::is_some)).await;
                waited = true;
            }
            let ad = advert(&device, &nat, port, &upnp, *public.borrow_and_update());
            shown.set(Some((ad, &nat, &device.tickets)));
            let now = match &*phase.borrow_and_update() {
                Phase::Online => PresenceStatus::Online { username: acc.username.clone() },
                Phase::Reconnecting(why) => PresenceStatus::Failed(why.clone()),
                Phase::SignedOut | Phase::SigningIn => PresenceStatus::Connecting,
            };
            let news = std::mem::replace(&mut *status.lock().unwrap(), now.clone()) != now;
            if news && matches!(now, PresenceStatus::Online { .. }) {
                match *public.borrow() {
                    Some(p) => tracing::info!("friends of {} can see this device (public address {p})", acc.username),
                    None => tracing::info!("friends of {} can see this device (public address unknown: friends may only reach it via a forwarded port, IPv6 or the LAN)", acc.username),
                }
            }
            // The name, the network and the router's part have nobody to say so.
            let gone = tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(5)) => false,
                r = public.changed() => r.is_err(),
                r = login.changed() => r.is_err(),
                r = phase.changed() => r.is_err(),
            };
            if gone {
                return;
            }
        }
    })
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// What friends are told, for as long as this is around.
struct Shown {
    shared: Arc<watch::Sender<Option<Shared>>>,
    from: u64,
}

impl Shown {
    fn set(&self, now: Option<(HostAd, &Nat, &Arc<Tickets>)>) {
        self.shared.send_if_modified(|s| {
            let mine = s.as_ref().is_some_and(|s| s.from == self.from);
            match now {
                None if mine => *s = None,
                Some((ad, nat, tickets)) if !mine || s.as_ref().is_some_and(|s| s.ad != ad) => {
                    *s = Some(Shared { ad, nat: nat.clone(), tickets: tickets.clone(), from: self.from });
                }
                _ => return false,
            }
            true
        });
    }
}

impl Drop for Shown {
    fn drop(&mut self) {
        self.set(None);
    }
}

fn advert(device: &Device, nat: &Nat, port: u16, upnp: &Mutex<UpnpStatus>, public: Option<SocketAddr>) -> HostAd {
    let forwarded = match &*upnp.lock().unwrap() {
        UpnpStatus::Forwarded { public, carrier_nat: false } => Some(*public),
        _ => None,
    };
    HostAd {
        name: (device.name)(),
        fingerprint: device.fingerprint.clone(),
        // IPv6 has no translation: its address here is its address everywhere.
        lan: (device.lan)().into_iter().chain(nat.ipv6()).map(|ip| SocketAddr::new(ip, port)).collect(),
        public,
        forwarded,
        // Every connection is approved by hand there; friends can always ask.
        accepts_friends: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_ticket_works_once_and_can_come_late() {
        let t = Arc::new(Tickets::default());
        t.add("a".into(), "thor".into(), "odin");
        assert!(t.is_me("odin") && !t.is_me("thor"));
        assert_eq!(t.take("a").await.as_deref(), Some("thor"));
        assert_eq!(t.remove("a"), None);
        let late = t.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            late.add("b".into(), "loki".into(), "odin");
        });
        assert_eq!(t.take("b").await.as_deref(), Some("loki"));
    }
}
