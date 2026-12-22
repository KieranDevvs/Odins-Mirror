//! UPnP (IGD) port forwarding: while sharing, ask the router to forward the
//! sharing port (UDP, since QUIC runs over UDP) to this device, so viewers outside
//! the LAN can reach it without manual router setup.
//!
//! Two ways to talk to the router:
//! - **Windows:** the built-in UPnP NAT client (`HNetCfg.NATUPnP`). Discovery
//!   goes through Windows' SSDP Discovery service, which has its own firewall
//!   exception and picks the right adapter. Our own discovery can fail on PCs
//!   with several adapters (Hyper-V, VPNs, WSL), or when Windows Firewall drops
//!   the router's reply as unsolicited.
//! - **Everywhere else, and as the Windows fallback:** igd-next, with the
//!   discovery socket bound to the LAN address so the multicast leaves on the
//!   adapter that actually reaches the router.
//!
//! The mapping is removed when sharing stops. Everything runs off the UI thread.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use igd_next::aio::tokio::{search_gateway, Tokio};
use igd_next::aio::Gateway;
use igd_next::{AddPortError, PortMappingProtocol, SearchOptions};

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
                    set(UpnpStatus::Unavailable(
                        "No UPnP router found (it may be turned off in the router's settings).".into(),
                    ));
                    return;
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
                        set(UpnpStatus::Unavailable(format!("The router refused to forward the port: {e}")));
                        return;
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
                None => {}
            }
        })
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

/// False for private, shared (carrier-grade NAT, 100.64/10) and other
/// non-routable addresses: the router itself is behind another NAT and the
/// forward won't be reachable from the internet.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            let cgnat = o[0] == 100 && (64..128).contains(&o[1]);
            !(v4.is_private() || v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() || cgnat)
        }
        IpAddr::V6(v6) => !(v6.is_loopback() || v6.is_unspecified() || (v6.segments()[0] & 0xfe00) == 0xfc00),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_address_detection() {
        assert!(is_public("81.2.69.160".parse().unwrap()));
        assert!(!is_public("192.168.1.1".parse().unwrap()));
        assert!(!is_public("10.0.0.1".parse().unwrap()));
        assert!(!is_public("100.72.1.1".parse().unwrap())); // carrier-grade NAT
        assert!(is_public("100.128.0.1".parse().unwrap()));
        assert!(!is_public("fd00::1".parse().unwrap()));
    }
}
