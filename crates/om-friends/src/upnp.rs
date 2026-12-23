//! Port forwarding: while sharing, ask the router to forward the
//! sharing port (UDP, since QUIC runs over UDP) to this device, so viewers outside
//! the LAN can reach it without manual router setup.
//!
//! Ways to talk to the router:
//! - **Windows:** the built-in UPnP NAT client (`HNetCfg.NATUPnP`). Discovery
//!   goes through Windows' SSDP Discovery service, which has its own firewall
//!   exception and picks the right adapter. Our own discovery can fail on PCs
//!   with several adapters (Hyper-V, VPNs, WSL), or when Windows Firewall drops
//!   the router's reply as unsolicited.
//! - **Everywhere else, and as the Windows fallback:** igd-next, with the
//!   discovery socket bound to the LAN address so the multicast leaves on the
//!   adapter that actually reaches the router.
//! - **Routers without UPnP:** PCP and NAT-PMP (see `natpmp`).
//!
//! The mapping is removed when sharing stops. Everything runs off the UI thread.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use igd_next::aio::tokio::{search_gateway, Tokio};
use igd_next::aio::Gateway;
use om_proto::identity::is_public;
use igd_next::{AddPortError, PortMappingProtocol, SearchOptions};

use crate::natpmp;

const LEASE_SECS: u32 = 3600;
const RENEW_EVERY: Duration = Duration::from_secs(30 * 60);
const DESCRIPTION: &str = "Odin's Mirror";

#[derive(Clone, Debug, PartialEq)]
pub enum UpnpStatus {
    Off,
    Searching,
    /// The router forwards `public` to this device.
    Forwarded { public: SocketAddr, carrier_nat: bool },
    Unavailable(String),
}

enum Mapped {
    #[cfg(windows)]
    Windows { port: u16 },
    Igd { gateway: Gateway<Tokio>, port: u16 },
    Pmp(natpmp::Forward),
}

type Mapping = Arc<tokio::sync::Mutex<Option<Mapped>>>;

pub struct PortForward {
    task: tokio::task::JoinHandle<()>,
    mapping: Mapping,
}

impl PortForward {
    /// Start forwarding `local` (this device's LAN address and the sharing port).
    pub fn start(rt: &tokio::runtime::Handle, local: SocketAddr, status: Arc<Mutex<UpnpStatus>>) -> Self {
        let mapping: Mapping = Arc::default();
        let m = mapping.clone();
        let task = rt.spawn(async move {
            *status.lock().unwrap() = UpnpStatus::Searching;
            let set = |s: UpnpStatus| *status.lock().unwrap() = s;

            #[cfg(windows)]
            {
                match tokio::task::spawn_blocking(move || windows_nat::map(local)).await {
                    Ok(Ok((port, ip))) => {
                        tracing::info!("UPnP (Windows): forwarding {ip}:{port} -> {local}");
                        *m.lock().await = Some(Mapped::Windows { port });
                        set(forwarded(ip, port));
                        // Windows' NAT client makes permanent mappings: nothing to renew.
                        return;
                    }
                    Ok(Err(e)) => tracing::info!("UPnP (Windows): {e}; trying direct discovery"),
                    Err(e) => tracing::warn!("UPnP (Windows) task failed: {e}"),
                }
            }

            let mut options = SearchOptions::default();
            options.timeout = Some(Duration::from_secs(6));
            // Send discovery out of the adapter that reaches the router, not
            // whichever one (Hyper-V, VPN...) the OS picks for multicast.
            options.bind_addr = SocketAddr::new(local.ip(), 0);
            let gateway = match search_gateway(options).await {
                Ok(g) => g,
                Err(e) => {
                    tracing::info!("UPnP: no router found: {e}");
                    let why = "Your router offers neither UPnP nor NAT-PMP (they may be turned off in its settings).";
                    return without_upnp(local, &m, &status, why.into()).await;
                }
            };
            loop {
                match map_igd(&gateway, local).await {
                    Ok(port) => {
                        let ip = gateway.get_external_ip().await.ok();
                        *m.lock().await = Some(Mapped::Igd { gateway: gateway.clone(), port });
                        match ip {
                            Some(ip) => {
                                tracing::info!("UPnP: forwarding {ip}:{port} -> {local}");
                                set(forwarded(ip, port));
                            }
                            None => set(UpnpStatus::Unavailable(format!(
                                "Port {port} forwarded, but the router didn't report its public address."
                            ))),
                        }
                    }
                    Err(e) => {
                        tracing::warn!("UPnP: mapping failed: {e}");
                        return without_upnp(local, &m, &status, format!("The router refused to forward the port: {e}")).await;
                    }
                }
                tokio::time::sleep(RENEW_EVERY).await;
            }
        });
        Self { task, mapping }
    }

    /// Stop renewing and remove the mapping from the router. Runs in the
    /// background; await the handle when exiting so it isn't cut short.
    pub fn stop(self, rt: &tokio::runtime::Handle) -> tokio::task::JoinHandle<()> {
        self.task.abort();
        let mapping = self.mapping;
        rt.spawn(async move {
            match mapping.lock().await.take() {
                #[cfg(windows)]
                Some(Mapped::Windows { port }) => {
                    match tokio::task::spawn_blocking(move || windows_nat::unmap(port)).await {
                        Ok(Ok(())) => tracing::info!("UPnP (Windows): removed forward for port {port}"),
                        Ok(Err(e)) => tracing::debug!("UPnP (Windows): remove port {port}: {e}"),
                        Err(_) => {}
                    }
                }
                Some(Mapped::Igd { gateway, port }) => match gateway.remove_port(PortMappingProtocol::UDP, port).await {
                    Ok(()) => tracing::info!("UPnP: removed forward for port {port}"),
                    Err(e) => tracing::debug!("UPnP: remove port {port}: {e}"),
                },
                Some(Mapped::Pmp(f)) => match f.remove().await {
                    Ok(()) => tracing::info!("NAT-PMP: removed forward for port {}", f.public.port()),
                    Err(e) => tracing::debug!("NAT-PMP: remove port {}: {e}", f.public.port()),
                },
                None => {}
            }
        })
    }
}

/// UPnP won't do (`why`): try the others, and keep what they give for as long
/// as this runs.
async fn without_upnp(local: SocketAddr, mapping: &Mapping, status: &Mutex<UpnpStatus>, why: String) {
    let set = |s: UpnpStatus| *status.lock().unwrap() = s;
    let mut have = None::<natpmp::Forward>;
    loop {
        let r = match &have {
            Some(f) => f.renew(LEASE_SECS).await,
            None => natpmp::map(local, LEASE_SECS).await,
        };
        let wait = match r {
            Ok(f) => {
                if have.map(|h| h.public) != Some(f.public) {
                    tracing::info!("NAT-PMP: forwarding {} -> {local}", f.public);
                }
                *mapping.lock().await = Some(Mapped::Pmp(f));
                set(forwarded(f.public.ip(), f.public.port()));
                have = Some(f);
                (f.lease / 2).clamp(Duration::from_secs(30), RENEW_EVERY)
            }
            // It may be restarting: it forgets then, so ask as if new.
            Err(e) if have.is_some() => {
                tracing::info!("NAT-PMP: renewing failed: {e}");
                have = None;
                Duration::from_secs(30)
            }
            Err(e) => {
                tracing::info!("NAT-PMP: {e}");
                set(UpnpStatus::Unavailable(why.clone()));
                return;
            }
        };
        tokio::time::sleep(wait).await;
    }
}

fn forwarded(ip: IpAddr, port: u16) -> UpnpStatus {
    UpnpStatus::Forwarded { public: SocketAddr::new(ip, port), carrier_nat: !is_public(ip) }
}

/// Map the same external port as the local one if possible, else any free port.
async fn map_igd(gateway: &Gateway<Tokio>, local: SocketAddr) -> Result<u16, String> {
    match gateway.add_port(PortMappingProtocol::UDP, local.port(), local, LEASE_SECS, DESCRIPTION).await {
        Ok(()) => Ok(local.port()),
        Err(AddPortError::PortInUse) | Err(AddPortError::OnlyPermanentLeasesSupported) => gateway
            .add_any_port(PortMappingProtocol::UDP, local, LEASE_SECS, DESCRIPTION)
            .await
            .map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(windows)]
mod windows_nat {
    //! Windows' built-in UPnP NAT client (the same one other apps use through
    //! `HNetCfg.NATUPnP`). Calls block for a few seconds while Windows finds the
    //! router, so they run on a blocking thread.

    use std::net::{IpAddr, SocketAddr};

    use windows::core::BSTR;
    use windows::Win32::Foundation::VARIANT_TRUE;
    use windows::Win32::NetworkManagement::WindowsFirewall::{IStaticPortMappingCollection, IUPnPNAT, UPnPNAT};
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};

    fn collection() -> Result<IStaticPortMappingCollection, String> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let nat: IUPnPNAT = CoCreateInstance(&UPnPNAT, None, CLSCTX_INPROC_SERVER).map_err(|e| e.to_string())?;
            // Null (an error here) when Windows finds no UPnP router.
            nat.StaticPortMappingCollection().map_err(|_| "Windows found no UPnP router".to_string())
        }
    }

    /// Forward UDP to `local`; prefers the same external port, else the next free
    /// one. Returns (external port, router's public IP).
    pub fn map(local: SocketAddr) -> Result<(u16, IpAddr), String> {
        let coll = collection()?;
        let udp = BSTR::from("UDP");
        let me = BSTR::from(local.ip().to_string());
        for port in local.port()..local.port().saturating_add(10) {
            unsafe {
                // Taken by someone else? A leftover mapping of ours (e.g. after a
                // crash) pointing at this PC is fine to reuse.
                if let Ok(existing) = coll.get_Item(port as i32, &udp) {
                    let client = existing.InternalClient().map(|b| b.to_string()).unwrap_or_default();
                    let internal = existing.InternalPort().unwrap_or(0);
                    if client != local.ip().to_string() || internal != local.port() as i32 {
                        continue;
                    }
                    let _ = coll.Remove(port as i32, &udp);
                }
                match coll.Add(port as i32, &udp, local.port() as i32, &me, VARIANT_TRUE, &BSTR::from(super::DESCRIPTION)) {
                    Ok(m) => {
                        let ip = m
                            .ExternalIPAddress()
                            .ok()
                            .and_then(|b| b.to_string().parse::<IpAddr>().ok())
                            .ok_or_else(|| "router didn't report its public address".to_string())?;
                        return Ok((port, ip));
                    }
                    Err(e) => return Err(format!("router refused the mapping: {e}")),
                }
            }
        }
        Err("no free external port".into())
    }

    pub fn unmap(port: u16) -> Result<(), String> {
        let coll = collection()?;
        unsafe { coll.Remove(port as i32, &BSTR::from("UDP")).map_err(|e| e.to_string()) }
    }
}
