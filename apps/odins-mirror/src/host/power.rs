//! What trusted devices can tell this PC to do: sleep, turn off, restart,
//! lock, blank the screens, or switch between its displays.
//!
//! Set `ODINS_MIRROR_POWER_DRY_RUN` to only log commands (for testing).

use anyhow::Result;
use om_proto::{DisplayMode, HostCommand};

fn dry_run() -> bool {
    std::env::var_os("ODINS_MIRROR_POWER_DRY_RUN").is_some()
}

/// Whether `cmd` can work here. Asked before answering the device, because
/// this PC may be gone by the time a sleep or shutdown is known to have worked.
pub fn check(cmd: HostCommand) -> Result<()> {
    if cmd == HostCommand::Sleep && !can_sleep() {
        anyhow::bail!("this computer can't sleep");
    }
    Ok(())
}

/// Carry it out. May block for a few seconds.
pub fn run(cmd: HostCommand) -> Result<()> {
    if dry_run() {
        tracing::warn!("dry run: {cmd:?}");
        return Ok(());
    }
    sys::run(cmd)
}

pub fn can_sleep() -> bool {
    sys::can_sleep()
}

/// How the displays are set up now, where they can be switched.
pub fn display_mode() -> Option<DisplayMode> {
    sys::display_mode()
}

/// Hardware addresses of the network adapters in use, to wake this PC with.
pub fn wake_addresses() -> Vec<[u8; 6]> {
    sys::wake_addresses()
}

#[cfg(windows)]
mod sys {
    use anyhow::{bail, Context, Result};
    use om_proto::{DisplayMode, HostCommand};
    use windows::core::{w, PCWSTR};
    use windows::Win32::Devices::Display::{
        GetDisplayConfigBufferSizes, QueryDisplayConfig, SetDisplayConfig, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
        DISPLAYCONFIG_TOPOLOGY_CLONE, DISPLAYCONFIG_TOPOLOGY_EXTEND, DISPLAYCONFIG_TOPOLOGY_EXTERNAL,
        DISPLAYCONFIG_TOPOLOGY_ID, DISPLAYCONFIG_TOPOLOGY_INTERNAL, QDC_DATABASE_CURRENT, SDC_APPLY, SDC_TOPOLOGY_CLONE,
        SDC_TOPOLOGY_EXTEND, SDC_TOPOLOGY_EXTERNAL, SDC_TOPOLOGY_INTERNAL,
    };
    use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_SUCCESS, HANDLE, LPARAM, LUID, WPARAM};
    use windows::Win32::NetworkManagement::IpHelper::*;
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::AF_UNSPEC;
    use windows::Win32::Security::*;
    use windows::Win32::System::Power::{GetPwrCapabilities, SetSuspendState, SYSTEM_POWER_CAPABILITIES};
    use windows::Win32::System::Shutdown::*;
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, HWND_BROADCAST, SC_MONITORPOWER, WM_SYSCOMMAND};

    pub fn run(cmd: HostCommand) -> Result<()> {
        match cmd {
            HostCommand::Sleep => {
                shutdown_privilege()?;
                // Sleep, not hibernate; not forced; devices may still wake it.
                if !unsafe { SetSuspendState(false, false, false) } {
                    bail!("sleep: {}", windows::core::Error::from_thread());
                }
                Ok(())
            }
            HostCommand::Shutdown { force } => end(SHUTDOWN_POWEROFF, force),
            HostCommand::Restart { force } => end(SHUTDOWN_RESTART, force),
            HostCommand::Lock => unsafe { LockWorkStation() }.context("lock"),
            HostCommand::ScreensOff => {
                unsafe { PostMessageW(Some(HWND_BROADCAST), WM_SYSCOMMAND, WPARAM(SC_MONITORPOWER as usize), LPARAM(2)) }
                    .context("turn the screens off")
            }
            HostCommand::Display(mode) => {
                let topology = match mode {
                    DisplayMode::PcOnly => SDC_TOPOLOGY_INTERNAL,
                    DisplayMode::Duplicate => SDC_TOPOLOGY_CLONE,
                    DisplayMode::Extend => SDC_TOPOLOGY_EXTEND,
                    DisplayMode::SecondOnly => SDC_TOPOLOGY_EXTERNAL,
                };
                match unsafe { SetDisplayConfig(None, None, SDC_APPLY | topology) } {
                    0 => Ok(()),
                    // ERROR_GEN_FAILURE and friends: nothing to switch to.
                    e => bail!("Windows couldn't switch the displays (error {e}); is a second one connected?"),
                }
            }
        }
    }

    fn end(how: SHUTDOWN_FLAGS, force: bool) -> Result<()> {
        shutdown_privilege()?;
        let flags = if force { how | SHUTDOWN_FORCE_OTHERS | SHUTDOWN_FORCE_SELF } else { how };
        let e = unsafe { InitiateShutdownW(PCWSTR::null(), PCWSTR::null(), 0, flags, SHTDN_REASON_FLAG_PLANNED) };
        if e != ERROR_SUCCESS.0 {
            bail!("Windows refused (error {e})");
        }
        Ok(())
    }

    /// Programs hold this privilege but must switch it on to use it.
    fn shutdown_privilege() -> Result<()> {
        unsafe {
            let mut token = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token)?;
            let mut luid = LUID::default();
            let r = LookupPrivilegeValueW(None, w!("SeShutdownPrivilege"), &mut luid).and_then(|_| {
                let tp = TOKEN_PRIVILEGES {
                    PrivilegeCount: 1,
                    Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
                };
                AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None)
            });
            // "Succeeds" without granting anything if the account doesn't hold it.
            let missing = GetLastError() != ERROR_SUCCESS;
            let _ = CloseHandle(token);
            r.context("shutdown privilege")?;
            if missing {
                bail!("this account isn't allowed to turn the computer off");
            }
        }
        Ok(())
    }

    pub fn can_sleep() -> bool {
        let mut c = SYSTEM_POWER_CAPABILITIES::default();
        let known = unsafe { GetPwrCapabilities(&mut c) };
        known && (c.SystemS1 || c.SystemS2 || c.SystemS3 || c.AoAc)
    }

    pub fn display_mode() -> Option<DisplayMode> {
        unsafe {
            let (mut np, mut nm) = (0, 0);
            GetDisplayConfigBufferSizes(QDC_DATABASE_CURRENT, &mut np, &mut nm).ok().ok()?;
            let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
            let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
            let mut topology = DISPLAYCONFIG_TOPOLOGY_ID::default();
            QueryDisplayConfig(
                QDC_DATABASE_CURRENT,
                &mut np,
                paths.as_mut_ptr(),
                &mut nm,
                modes.as_mut_ptr(),
                Some(&mut topology),
            )
            .ok()
            .ok()?;
            Some(match topology {
                DISPLAYCONFIG_TOPOLOGY_INTERNAL => DisplayMode::PcOnly,
                DISPLAYCONFIG_TOPOLOGY_CLONE => DisplayMode::Duplicate,
                DISPLAYCONFIG_TOPOLOGY_EXTEND => DisplayMode::Extend,
                DISPLAYCONFIG_TOPOLOGY_EXTERNAL => DisplayMode::SecondOnly,
                _ => return None,
            })
        }
    }

    pub fn wake_addresses() -> Vec<[u8; 6]> {
        const ETHERNET: u32 = 6;
        const WIFI: u32 = 71;
        let mut size = 32 * 1024u32;
        let mut found = Vec::new();
        for _ in 0..3 {
            // u64s: the structures need 8-byte alignment.
            let mut buf = vec![0u64; size as usize / 8 + 1];
            let first = buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
            let e = unsafe { GetAdaptersAddresses(AF_UNSPEC.0 as u32, GAA_FLAG_INCLUDE_GATEWAYS, None, Some(first), &mut size) };
            if e == 111 {
                continue; // ERROR_BUFFER_OVERFLOW: `size` now says how much.
            }
            if e != 0 {
                break;
            }
            let mut p: *const IP_ADAPTER_ADDRESSES_LH = first;
            while let Some(a) = unsafe { p.as_ref() } {
                if a.OperStatus == IfOperStatusUp
                    && matches!(a.IfType, ETHERNET | WIFI)
                    && a.PhysicalAddressLength == 6
                    && !a.FirstGatewayAddress.is_null()
                {
                    found.push(a.PhysicalAddress[..6].try_into().unwrap());
                }
                p = a.Next;
            }
            break;
        }
        found
    }
}

#[cfg(not(windows))]
mod sys {
    use super::*;
    use anyhow::{bail, Context};

    fn call(program: &str, args: &[&str]) -> Result<()> {
        let s = std::process::Command::new(program).args(args).status().with_context(|| format!("run {program}"))?;
        if !s.success() {
            bail!("{program} failed ({s})");
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    pub fn run(cmd: HostCommand) -> Result<()> {
        let events = |what: &str| call("osascript", &["-e", &format!("tell application \"System Events\" to {what}")]);
        match cmd {
            HostCommand::Sleep => call("pmset", &["sleepnow"]),
            HostCommand::ScreensOff | HostCommand::Lock => call("pmset", &["displaysleepnow"]),
            HostCommand::Shutdown { .. } => events("shut down"),
            HostCommand::Restart { .. } => events("restart"),
            HostCommand::Display(_) => bail!("switching displays only works on Windows for now"),
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub fn run(cmd: HostCommand) -> Result<()> {
        match cmd {
            HostCommand::Sleep => call("systemctl", &["suspend"]),
            HostCommand::Shutdown { force: false } => call("systemctl", &["poweroff"]),
            HostCommand::Shutdown { force: true } => call("systemctl", &["poweroff", "-i"]),
            HostCommand::Restart { force: false } => call("systemctl", &["reboot"]),
            HostCommand::Restart { force: true } => call("systemctl", &["reboot", "-i"]),
            HostCommand::Lock => call("loginctl", &["lock-session"]),
            HostCommand::ScreensOff => call("xset", &["dpms", "force", "off"]),
            HostCommand::Display(_) => bail!("switching displays only works on Windows for now"),
        }
    }

    pub fn can_sleep() -> bool {
        true
    }

    pub fn display_mode() -> Option<DisplayMode> {
        None
    }

    pub fn wake_addresses() -> Vec<[u8; 6]> {
        let Ok(dir) = std::fs::read_dir("/sys/class/net") else { return Vec::new() };
        dir.flatten()
            // Real hardware only.
            .filter(|e| e.path().join("device").exists())
            .filter_map(|e| std::fs::read_to_string(e.path().join("address")).ok())
            .filter_map(|s| {
                let b: Vec<u8> = s.trim().split(':').filter_map(|x| u8::from_str_radix(x, 16).ok()).collect();
                b.try_into().ok()
            })
            .collect()
    }
}
