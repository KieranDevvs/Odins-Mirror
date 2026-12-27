//! The system helper (Windows): lets viewers use admin windows, UAC prompts,
//! the lock screen and Ctrl+Alt+Del.
//!
//! Windows keeps those out of reach of ordinary programs: input from a normal
//! process can't reach windows running as administrator (UIPI), and UAC
//! prompts and the lock screen live on a separate "secure" desktop that only
//! SYSTEM can capture or type into. So, as other remote-desktop apps do:
//!
//! - **Service** (`odins-mirror service run`, installed once with an admin
//!   prompt) runs as LocalSystem in session 0. It keeps an **agent** running
//!   in the active console session, and presses Ctrl+Alt+Del on request
//!   (`SendSAS` only works from a service).
//! - **Agent** (`odins-mirror agent`, SYSTEM, in your session) follows the
//!   active desktop (normal or secure) and, for the app, injects input there
//!   and captures the screen while the secure desktop is up.
//! - **App** talks to both over named pipes. Only this program may connect:
//!   each side checks the other's executable is either a signed release
//!   (`signing`) when it is one itself, or byte-for-byte the same file
//!   (SHA-256, for development builds). Install copies the program to
//!   `Program Files\Odins Mirror` (admin-only), so updating, rebuilding or
//!   moving the app never fights a running service. Updating the app keeps
//!   the helper working; only a new [`PROTOCOL`] (what the pipes carry), or
//!   a development build, shows as needing a reinstall in Settings › Access.
//!
//! Whether any of it is used is up to the host's Access settings; the app
//! falls back to its own input and capture when the helper isn't installed.

#[cfg(windows)]
pub use imp::*;

#[cfg(not(windows))]
pub use stub::*;

/// What the app, service and agent say to each other. Bump it when that
/// changes: installed helpers then ask to be reinstalled.
pub const PROTOCOL: u32 = 1;

/// Is the helper installed / running (for the settings page)?
#[derive(Clone, Debug, PartialEq)]
pub enum HelperStatus {
    NotInstalled,
    Stopped,
    Running,
    /// Installed from an older helper protocol or a different development
    /// build; reinstall to update it.
    OtherBuild,
    Unknown(String),
}

#[cfg(not(windows))]
mod stub {
    use super::HelperStatus;
    use anyhow::{bail, Result};
    use om_input::ScreenMap;
    use om_proto::InputEvent;
    use om_video::Frame;

    pub fn supported() -> bool {
        false
    }
    pub fn status() -> HelperStatus {
        HelperStatus::NotInstalled
    }
    pub fn command(_args: &[String]) -> Result<()> {
        bail!("the system helper is Windows-only")
    }
    pub fn run_agent() -> Result<()> {
        bail!("the system helper is Windows-only")
    }
    pub fn install_elevated(_install: bool) -> Result<()> {
        bail!("the system helper is Windows-only")
    }
    pub fn install_elevated_from(_exe: &std::path::Path, _install: bool) -> Result<()> {
        bail!("the system helper is Windows-only")
    }
    pub fn inject(_events: &[InputEvent], _map: &ScreenMap, _allow_secure: bool) -> bool {
        false
    }
    pub fn secure_frame(_x: i32, _y: i32) -> Option<Frame> {
        None
    }
    pub fn ctrl_alt_del() -> Result<()> {
        bail!("Ctrl+Alt+Del needs the system helper (Windows only)")
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::OsString;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use anyhow::{bail, Context, Result};
    use om_input::{Rect, ScreenMap};
    use om_proto::InputEvent;
    use om_video::{Frame, PixelFormat};
    use serde::{Deserialize, Serialize};
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree, ERROR_PIPE_CONNECTED};
    use windows::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, GetNamedPipeServerProcessId, PIPE_READMODE_BYTE,
        PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };
    use windows::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};

    use super::{HelperStatus, PROTOCOL};

    const SERVICE_NAME: &str = "OdinsMirrorHelper";
    const SERVICE_DISPLAY: &str = "Odin's Mirror system helper";
    const SERVICE_PIPE: &str = r"\\.\pipe\odins-mirror-helper";

    pub fn supported() -> bool {
        true
    }

    fn agent_pipe(session: u32) -> String {
        format!(r"\\.\pipe\odins-mirror-agent-{session}")
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn current_session() -> u32 {
        let mut s = 0u32;
        unsafe {
            let _ = windows::Win32::System::RemoteDesktop::ProcessIdToSessionId(std::process::id(), &mut s);
        }
        s
    }

    // ------------------------------------------------------------ messages

    #[derive(Serialize, Deserialize, Debug)]
    enum ToAgent {
        /// Inject these events. `map`: monitor x, y, w, h, desktop x, y, w, h.
        /// `allow_secure`: also on the secure (UAC / lock screen) desktop.
        Inject { events: Vec<InputEvent>, map: [f64; 8], allow_secure: bool },
        /// Capture the monitor whose desktop origin is (x, y) on the active desktop.
        Frame { x: i32, y: i32 },
    }

    #[derive(Serialize, Deserialize)]
    enum FromAgent {
        Frame { width: u32, height: u32, data: Vec<u8> },
        NoFrame,
    }

    fn write_msg<T: Serialize>(f: &mut File, msg: &T) -> Result<()> {
        let body = postcard::to_allocvec(msg)?;
        let mut buf = Vec::with_capacity(4 + body.len());
        buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
        buf.extend_from_slice(&body);
        f.write_all(&buf)?;
        Ok(())
    }

    fn read_msg<T: for<'a> Deserialize<'a>>(f: &mut File) -> Result<T> {
        let mut len = [0u8; 4];
        f.read_exact(&mut len)?;
        let len = u32::from_le_bytes(len) as usize;
        if len > 64 << 20 {
            bail!("message too large ({len} bytes)");
        }
        let mut body = vec![0u8; len];
        f.read_exact(&mut body)?;
        Ok(postcard::from_bytes(&body)?)
    }

    // ------------------------------------------------------------ pipes

    fn process_path(pid: u32) -> Option<PathBuf> {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut buf = vec![0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
            let _ = CloseHandle(h);
            ok.then(|| PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
        }
    }

    /// SHA-256 of a file, cached by path, size and modification time.
    fn file_hash(path: &std::path::Path) -> Option<[u8; 32]> {
        use sha2::{Digest, Sha256};
        static CACHE: OnceLock<Mutex<std::collections::HashMap<(PathBuf, u64, std::time::SystemTime), [u8; 32]>>> = OnceLock::new();
        let meta = std::fs::metadata(path).ok()?;
        let key = (path.to_path_buf(), meta.len(), meta.modified().ok()?);
        let cache = CACHE.get_or_init(Default::default);
        if let Some(h) = cache.lock().unwrap().get(&key) {
            return Some(*h);
        }
        let mut f = File::open(path).ok()?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = f.read(&mut buf).ok()?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        let h: [u8; 32] = hasher.finalize().into();
        cache.lock().unwrap().insert(key, h);
        Some(h)
    }

    fn same_build(a: &std::path::Path, b: &std::path::Path) -> bool {
        matches!((file_hash(a), file_hash(b)), (Some(x), Some(y)) if x == y)
    }

    /// Whether `theirs` may talk to `ours`: both signed releases (any
    /// versions), or the very same file.
    fn trusted(theirs: &std::path::Path, ours: &std::path::Path) -> bool {
        (om_sign::is_signed(theirs) && om_sign::is_signed(ours)) || same_build(theirs, ours)
    }

    /// Only this program may be on the other end of a pipe.
    fn is_us(pid: u32) -> bool {
        let (Some(theirs), Ok(ours)) = (process_path(pid), std::env::current_exe()) else { return false };
        trusted(&theirs, &ours)
    }

    /// The helper protocol the installed helper speaks (written at install).
    fn installed_protocol() -> Option<u32> {
        std::fs::read_to_string(install_dir().join("protocol.txt")).ok()?.trim().parse().ok()
    }

    /// Where the service runs the program from.
    fn install_dir() -> PathBuf {
        let base = std::env::var_os("ProgramFiles").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
        base.join("Odins Mirror")
    }

    /// Serve a pipe forever: one thread per connection, from this program only.
    fn serve_pipe(name: &str, handler: impl Fn(File) + Send + Sync + Clone + 'static) -> Result<()> {
        // SYSTEM full access; interactive users read/write (then checked by path).
        let sddl = wide("D:P(A;;GA;;;SY)(A;;GRGW;;;IU)");
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(sddl.as_ptr()), SDDL_REVISION_1, &mut sd, None)? };
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        let wname = wide(name);
        let mut first = true;
        loop {
            let flags = PIPE_ACCESS_DUPLEX | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { Default::default() };
            let h = unsafe {
                CreateNamedPipeW(
                    PCWSTR(wname.as_ptr()),
                    flags,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    PIPE_UNLIMITED_INSTANCES,
                    1 << 20,
                    1 << 20,
                    0,
                    Some(&sa),
                )
            };
            if h.is_invalid() {
                let e = std::io::Error::last_os_error();
                unsafe {
                    let _ = LocalFree(Some(HLOCAL(sd.0)));
                }
                bail!("create pipe {name}: {e}");
            }
            first = false;
            let connected = unsafe { ConnectNamedPipe(h, None) };
            if let Err(e) = connected {
                if e.code() != ERROR_PIPE_CONNECTED.to_hresult() {
                    unsafe {
                        let _ = CloseHandle(h);
                    }
                    continue;
                }
            }
            let mut pid = 0u32;
            let ok = unsafe { GetNamedPipeClientProcessId(h, &mut pid) }.is_ok() && is_us(pid);
            // The File owns (and closes) the handle from here.
            let file = unsafe { File::from_raw_handle(h.0) };
            if !ok {
                tracing::warn!("{name}: refused a connection from process {pid} ({:?})", process_path(pid));
                continue;
            }
            let handler = handler.clone();
            let _ = std::thread::Builder::new().name("om-helper-conn".into()).spawn(move || handler(file));
        }
    }

    /// Whether the pipe was created by the helper: owned by LocalSystem, or
    /// by Administrators (SYSTEM's default owner). An ordinary program
    /// squatting on the name would be owned by its user instead.
    fn owned_by_system(h: HANDLE) -> bool {
        use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
        use windows::Win32::Security::{IsWellKnownSid, WinBuiltinAdministratorsSid, WinLocalSystemSid, OWNER_SECURITY_INFORMATION, PSID};
        unsafe {
            let mut owner = PSID::default();
            let mut sd = PSECURITY_DESCRIPTOR::default();
            let err = GetSecurityInfo(h, SE_KERNEL_OBJECT, OWNER_SECURITY_INFORMATION, Some(&mut owner), None, None, None, Some(&mut sd));
            if err.is_err() {
                return false;
            }
            let system = IsWellKnownSid(owner, WinLocalSystemSid).as_bool() || IsWellKnownSid(owner, WinBuiltinAdministratorsSid).as_bool();
            let _ = LocalFree(Some(HLOCAL(sd.0)));
            system
        }
    }

    /// Connect to a pipe served by the helper. Its processes run as SYSTEM,
    /// which ordinary users can't look inside, so it's recognised by the
    /// pipe's owner (or, where the path can be read, by the program itself).
    fn connect_pipe(name: &str) -> Result<File> {
        let f = std::fs::OpenOptions::new().read(true).write(true).open(name).with_context(|| format!("open {name}"))?;
        let h = HANDLE(f.as_raw_handle());
        if owned_by_system(h) {
            return Ok(f);
        }
        let mut pid = 0u32;
        unsafe { GetNamedPipeServerProcessId(h, &mut pid)? };
        if !is_us(pid) {
            bail!("{name} is served by another program ({:?}); not using it", process_path(pid));
        }
        Ok(f)
    }

    // ------------------------------------------------------------ app side

    /// Connections to the agent, opened on first use and re-tried every few
    /// seconds while it isn't there.
    struct Link {
        file: Option<File>,
        retry_at: Instant,
    }

    impl Link {
        fn get(&mut self) -> Option<&mut File> {
            if self.file.is_none() {
                let now = Instant::now();
                if now < self.retry_at {
                    return None;
                }
                match connect_pipe(&agent_pipe(current_session())) {
                    Ok(f) => {
                        tracing::info!("system helper connected");
                        self.file = Some(f);
                    }
                    Err(e) => {
                        tracing::debug!("system helper: {e:#}");
                        self.retry_at = now + Duration::from_secs(3);
                        return None;
                    }
                }
            }
            self.file.as_mut()
        }

        fn failed(&mut self) {
            self.file = None;
            self.retry_at = Instant::now() + Duration::from_secs(1);
        }
    }

    fn input_link() -> &'static Mutex<Link> {
        static L: OnceLock<Mutex<Link>> = OnceLock::new();
        L.get_or_init(|| Mutex::new(Link { file: None, retry_at: Instant::now() }))
    }

    fn frame_link() -> &'static Mutex<Link> {
        static L: OnceLock<Mutex<Link>> = OnceLock::new();
        L.get_or_init(|| Mutex::new(Link { file: None, retry_at: Instant::now() }))
    }

    fn map_to_wire(m: &ScreenMap) -> [f64; 8] {
        [m.monitor.x, m.monitor.y, m.monitor.w, m.monitor.h, m.desktop.x, m.desktop.y, m.desktop.w, m.desktop.h]
    }

    fn map_from_wire(a: [f64; 8]) -> ScreenMap {
        ScreenMap { monitor: Rect { x: a[0], y: a[1], w: a[2], h: a[3] }, desktop: Rect { x: a[4], y: a[5], w: a[6], h: a[7] } }
    }

    /// Inject through the agent. False if it isn't available (inject locally).
    pub fn inject(events: &[InputEvent], map: &ScreenMap, allow_secure: bool) -> bool {
        let mut link = input_link().lock().unwrap();
        let Some(f) = link.get() else { return false };
        let msg = ToAgent::Inject { events: events.to_vec(), map: map_to_wire(map), allow_secure };
        if write_msg(f, &msg).is_err() {
            link.failed();
            return false;
        }
        true
    }

    /// The monitor at (x, y) as it is on the active desktop, captured by the
    /// agent (for the UAC prompt / lock screen, which the app can't capture).
    pub fn secure_frame(x: i32, y: i32) -> Option<Frame> {
        let mut link = frame_link().lock().unwrap();
        let f = link.get()?;
        let reply = write_msg(f, &ToAgent::Frame { x, y }).and_then(|_| read_msg::<FromAgent>(f));
        match reply {
            Ok(FromAgent::Frame { width, height, data }) => {
                Some(Frame { width, height, stride: width as usize * 4, format: PixelFormat::Bgra, data })
            }
            Ok(FromAgent::NoFrame) => None,
            Err(e) => {
                tracing::debug!("system helper frame: {e:#}");
                link.failed();
                None
            }
        }
    }

    /// Ask the service to press Ctrl+Alt+Del.
    pub fn ctrl_alt_del() -> Result<()> {
        let mut f = connect_pipe(SERVICE_PIPE).context("the system helper isn't running (install it in Settings > Access)")?;
        f.write_all(b"S")?;
        let mut ok = [0u8; 1];
        f.read_exact(&mut ok)?;
        if ok[0] != 1 {
            bail!("Windows refused Ctrl+Alt+Del (the SoftwareSASGeneration policy may block it)");
        }
        Ok(())
    }

    // ------------------------------------------------------------ install

    pub fn status() -> HelperStatus {
        use windows_service::service::{ServiceAccess, ServiceState};
        use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
        let Ok(m) = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT) else {
            return HelperStatus::Unknown("can't reach the service manager".into());
        };
        match m.open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS | ServiceAccess::QUERY_CONFIG) {
            Err(_) => HelperStatus::NotInstalled,
            Ok(s) => {
                // The service's configured command line includes its
                // arguments, so look at the copy install put there.
                let other_build = match std::env::current_exe() {
                    Ok(ours) => !trusted(&install_dir().join("odins-mirror.exe"), &ours) || installed_protocol() != Some(PROTOCOL),
                    Err(_) => false,
                };
                match s.query_status() {
                    Ok(_) if other_build => HelperStatus::OtherBuild,
                    Ok(st) if st.current_state == ServiceState::Running => HelperStatus::Running,
                    Ok(_) => HelperStatus::Stopped,
                    Err(e) => HelperStatus::Unknown(e.to_string()),
                }
            }
        }
    }

    /// Run `odins-mirror service install|uninstall` as administrator (Windows
    /// shows its UAC prompt) and wait for it.
    pub fn install_elevated(install: bool) -> Result<()> {
        install_elevated_from(&std::env::current_exe()?, install)
    }

    /// `install_elevated` running `exe` (e.g. the copy just installed, not the setup file).
    pub fn install_elevated_from(exe: &std::path::Path, install: bool) -> Result<()> {
        use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
        use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
        let (verb, file, params) = (wide("runas"), wide(&exe.to_string_lossy()), wide(if install { "service install" } else { "service uninstall" }));
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS,
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(params.as_ptr()),
            nShow: 0,
            ..Default::default()
        };
        unsafe { ShellExecuteExW(&mut info) }.context("administrator permission was refused")?;
        let mut code = 1u32;
        unsafe {
            WaitForSingleObject(info.hProcess, INFINITE);
            let _ = GetExitCodeProcess(info.hProcess, &mut code);
            let _ = CloseHandle(info.hProcess);
        }
        if code != 0 {
            bail!("the {} failed (exit code {code}); see the app log", if install { "install" } else { "removal" });
        }
        Ok(())
    }

    /// `odins-mirror service install|uninstall|run|status`.
    pub fn command(args: &[String]) -> Result<()> {
        match args.first().map(String::as_str) {
            Some("install") => install(),
            Some("uninstall") => uninstall(),
            Some("run") => run_service(),
            Some("status") | None => {
                println!("{:?}", status());
                Ok(())
            }
            Some("check") => check(),
            Some(other) => bail!("unknown service command '{other}' (install, uninstall, status, check)"),
        }
    }

    /// `odins-mirror service check`: is the helper reachable, and can it
    /// capture the primary monitor? (Diagnostics; changes nothing.)
    fn check() -> Result<()> {
        println!("service: {:?}", status());
        let pipe = agent_pipe(current_session());
        let primary = om_video::list_monitors()?.into_iter().find(|m| m.primary).context("no primary monitor")?;
        match connect_pipe(&pipe) {
            Ok(mut f) => {
                println!("agent: reachable at {pipe}");
                // Ask it something, so a refused connection shows as such.
                let reply = write_msg(&mut f, &ToAgent::Frame { x: primary.x, y: primary.y }).and_then(|_| read_msg::<FromAgent>(&mut f));
                match reply {
                    Ok(FromAgent::Frame { width, height, .. }) => println!("capture: {width}x{height} from the agent"),
                    Ok(FromAgent::NoFrame) => println!("capture: the agent answered (nothing to capture on this desktop)"),
                    Err(e) => println!("capture: no answer from the agent ({e:#})"),
                }
            }
            Err(e) => println!("agent: not reachable ({e:#})"),
        }
        match connect_pipe(SERVICE_PIPE) {
            Ok(_) => println!("Ctrl+Alt+Del: service reachable"),
            Err(e) => println!("Ctrl+Alt+Del: service not reachable ({e:#})"),
        }
        Ok(())
    }

    fn install() -> Result<()> {
        use windows_service::service::{
            ServiceAccess, ServiceErrorControl, ServiceInfo, ServiceStartType, ServiceType,
        };
        use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
        let m = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)
            .context("open the service manager (run as administrator)")?;
        // Re-install cleanly (e.g. a newer build): stop it so its copy can be replaced.
        if let Ok(old) = m.open_service(SERVICE_NAME, ServiceAccess::STOP | ServiceAccess::DELETE | ServiceAccess::QUERY_STATUS) {
            let _ = old.stop();
            for _ in 0..50 {
                if old.query_status().is_ok_and(|s| s.current_state == windows_service::service::ServiceState::Stopped) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let _ = old.delete();
            drop(old);
            std::thread::sleep(Duration::from_millis(500));
        }
        // Run a copy in Program Files (only administrators can change it), so
        // the app itself can be rebuilt or moved while the service runs.
        let dir = install_dir();
        std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        let exe = dir.join("odins-mirror.exe");
        let me = std::env::current_exe()?;
        if !same_build(&me, &exe) {
            // The old agent may still be exiting; retry briefly.
            let mut copied = Err(anyhow::anyhow!("not tried"));
            for _ in 0..20 {
                copied = std::fs::copy(&me, &exe).map(|_| ()).map_err(Into::into);
                if copied.is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            copied.with_context(|| format!("copy the program to {}", exe.display()))?;
        }
        std::fs::write(dir.join("protocol.txt"), PROTOCOL.to_string()).context("record the helper version")?;
        let info = ServiceInfo {
            name: OsString::from(SERVICE_NAME),
            display_name: OsString::from(SERVICE_DISPLAY),
            service_type: ServiceType::OWN_PROCESS,
            start_type: ServiceStartType::AutoStart,
            error_control: ServiceErrorControl::Normal,
            executable_path: exe,
            launch_arguments: vec![OsString::from("service"), OsString::from("run")],
            dependencies: vec![],
            account_name: None, // LocalSystem
            account_password: None,
        };
        let s = m.create_service(&info, ServiceAccess::START | ServiceAccess::CHANGE_CONFIG).context("create the service")?;
        let _ = s.set_description("Lets people you allow into Odin's Mirror use admin windows, UAC prompts, the lock screen and Ctrl+Alt+Del.");
        allow_software_sas();
        crate::crash::register();
        s.start::<&str>(&[]).context("start the service")?;
        tracing::info!("system helper installed and started");
        Ok(())
    }

    fn uninstall() -> Result<()> {
        use windows_service::service::ServiceAccess;
        use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
        let m = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).context("open the service manager")?;
        let s = m
            .open_service(SERVICE_NAME, ServiceAccess::STOP | ServiceAccess::DELETE | ServiceAccess::QUERY_STATUS)
            .context("the helper isn't installed")?;
        let _ = s.stop();
        // Wait for it to stop so its copy can be deleted too.
        for _ in 0..50 {
            if s.query_status().is_ok_and(|st| st.current_state == windows_service::service::ServiceState::Stopped) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        s.delete().context("remove the service")?;
        std::thread::sleep(Duration::from_millis(500));
        let _ = std::fs::remove_file(install_dir().join("odins-mirror.exe"));
        let _ = std::fs::remove_file(install_dir().join("protocol.txt"));
        let _ = std::fs::remove_dir(install_dir());
        crate::crash::unregister();
        tracing::info!("system helper removed");
        Ok(())
    }

    /// Let services generate Ctrl+Alt+Del (SoftwareSASGeneration: 1 = services,
    /// 3 = services and ease-of-access apps), keeping whatever else was allowed.
    fn allow_software_sas() {
        use windows::Win32::System::Registry::{
            RegCloseKey, RegCreateKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE,
            REG_DWORD, REG_OPTION_NON_VOLATILE,
        };
        let path = wide(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System");
        let name = wide("SoftwareSASGeneration");
        unsafe {
            let mut key = HKEY::default();
            if RegCreateKeyExW(HKEY_LOCAL_MACHINE, PCWSTR(path.as_ptr()), None, None, REG_OPTION_NON_VOLATILE, KEY_READ | KEY_WRITE, None, &mut key, None).is_err() {
                tracing::warn!("couldn't open the SoftwareSASGeneration policy; Ctrl+Alt+Del may not work");
                return;
            }
            let mut cur = 0u32;
            let mut len = 4u32;
            let _ = RegQueryValueExW(key, PCWSTR(name.as_ptr()), None, None, Some(&mut cur as *mut u32 as *mut u8), Some(&mut len));
            let want = cur | 1;
            if want != cur {
                let bytes = want.to_le_bytes();
                let _ = RegSetValueExW(key, PCWSTR(name.as_ptr()), None, REG_DWORD, Some(&bytes));
            }
            let _ = RegCloseKey(key);
        }
    }

    // ------------------------------------------------------------ service

    windows_service::define_windows_service!(ffi_service_main, service_main);

    fn run_service() -> Result<()> {
        windows_service::service_dispatcher::start(SERVICE_NAME, ffi_service_main).context("start the service dispatcher (only Windows can run this)")?;
        Ok(())
    }

    fn service_main(_args: Vec<OsString>) {
        if let Err(e) = service_body() {
            tracing::error!("system helper service: {e:#}");
        }
    }

    fn service_body() -> Result<()> {
        use windows_service::service::{ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType};
        use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
        let (stop_tx, stop_rx) = std::sync::mpsc::channel();
        let handle = service_control_handler::register(SERVICE_NAME, move |ev| match ev {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                let _ = stop_tx.send(());
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        })?;
        let status = |state, accept| ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: accept,
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: Duration::default(),
            process_id: None,
        };
        handle.set_service_status(status(ServiceState::Running, ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN))?;
        tracing::info!("system helper service running");

        std::thread::Builder::new().name("om-helper-sas".into()).spawn(|| {
            if let Err(e) = serve_pipe(SERVICE_PIPE, handle_sas) {
                tracing::error!("Ctrl+Alt+Del pipe: {e:#}");
            }
        })?;

        // Keep one agent running in the active console session.
        let mut agent: Option<(HANDLE, u32)> = None;
        loop {
            let session = unsafe { windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId() };
            let alive = agent.as_ref().is_some_and(|(h, s)| *s == session && still_running(*h));
            if !alive {
                if let Some((h, _)) = agent.take() {
                    unsafe {
                        let _ = windows::Win32::System::Threading::TerminateProcess(h, 0);
                        let _ = CloseHandle(h);
                    }
                }
                if session != u32::MAX {
                    match spawn_agent(session) {
                        Ok(h) => {
                            tracing::info!("agent started in session {session}");
                            agent = Some((h, session));
                        }
                        Err(e) => tracing::warn!("start agent in session {session}: {e:#}"),
                    }
                }
            }
            if stop_rx.recv_timeout(Duration::from_secs(1)).is_ok() {
                break;
            }
        }
        if let Some((h, _)) = agent {
            unsafe {
                let _ = windows::Win32::System::Threading::TerminateProcess(h, 0);
                let _ = CloseHandle(h);
            }
        }
        handle.set_service_status(status(ServiceState::Stopped, ServiceControlAccept::empty()))?;
        Ok(())
    }

    fn still_running(h: HANDLE) -> bool {
        let r = unsafe { windows::Win32::System::Threading::WaitForSingleObject(h, 0) };
        r == windows::Win32::Foundation::WAIT_TIMEOUT
    }

    /// Start `odins-mirror agent` as SYSTEM in `session`, on its normal desktop.
    fn spawn_agent(session: u32) -> Result<HANDLE> {
        use windows::Win32::Security::{
            DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TokenPrimary, TokenSessionId, TOKEN_ALL_ACCESS,
        };
        use windows::Win32::System::Threading::{
            CreateProcessAsUserW, GetCurrentProcess, OpenProcessToken, CREATE_NO_WINDOW, PROCESS_INFORMATION, STARTUPINFOW,
        };
        let exe = std::env::current_exe()?;
        unsafe {
            let mut own = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut own).context("OpenProcessToken")?;
            let mut tok = HANDLE::default();
            let dup = DuplicateTokenEx(own, TOKEN_ALL_ACCESS, None, SecurityImpersonation, TokenPrimary, &mut tok);
            let _ = CloseHandle(own);
            dup.context("DuplicateTokenEx")?;
            let set = SetTokenInformation(tok, TokenSessionId, &session as *const u32 as *const _, 4);
            if let Err(e) = set {
                let _ = CloseHandle(tok);
                return Err(e).context("SetTokenInformation(TokenSessionId)");
            }
            let mut desktop = wide(r"winsta0\default");
            let si = STARTUPINFOW {
                cb: std::mem::size_of::<STARTUPINFOW>() as u32,
                lpDesktop: PWSTR(desktop.as_mut_ptr()),
                ..Default::default()
            };
            let mut cmd = wide(&format!("\"{}\" agent", exe.display()));
            let mut pi = PROCESS_INFORMATION::default();
            let r = CreateProcessAsUserW(Some(tok), None, Some(PWSTR(cmd.as_mut_ptr())), None, None, false, CREATE_NO_WINDOW, None, None, &si, &mut pi);
            let _ = CloseHandle(tok);
            r.context("CreateProcessAsUserW")?;
            let _ = CloseHandle(pi.hThread);
            Ok(pi.hProcess)
        }
    }

    fn handle_sas(mut f: File) {
        let mut cmd = [0u8; 1];
        if f.read_exact(&mut cmd).is_err() || cmd[0] != b'S' {
            return;
        }
        let ok = send_sas();
        tracing::info!("Ctrl+Alt+Del requested: {}", if ok { "sent" } else { "refused by Windows" });
        let _ = f.write_all(&[ok as u8]);
    }

    fn send_sas() -> bool {
        use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
        unsafe {
            let name = wide("sas.dll");
            let Ok(lib) = LoadLibraryW(PCWSTR(name.as_ptr())) else { return false };
            let Some(f) = GetProcAddress(lib, windows::core::s!("SendSAS")) else { return false };
            let send: extern "system" fn(i32) = std::mem::transmute(f);
            send(0); // as the system, not as a user
            true
        }
    }

    // ------------------------------------------------------------ agent

    /// `odins-mirror agent`: started by the service, as SYSTEM in your session.
    pub fn run_agent() -> Result<()> {
        om_input::init_process();
        let name = agent_pipe(current_session());
        tracing::info!("agent serving {name}");
        serve_pipe(&name, agent_conn)
    }

    /// Keeps the calling thread on whichever desktop is receiving input
    /// (normal, or the secure one for UAC prompts and the lock screen).
    struct Follower {
        current: Option<(windows::Win32::System::StationsAndDesktops::HDESK, String)>,
        /// When the input desktop was last looked up.
        checked: Option<Instant>,
    }

    /// How long a desktop lookup is trusted for input. Mouse updates come up
    /// to a thousand times a second; looking the desktop up for each one cost
    /// three system calls apiece. A failed injection looks again at once.
    const DESKTOP_RECHECK: Duration = Duration::from_millis(100);

    impl Follower {
        /// [`follow`](Self::follow), but trusting a recent lookup.
        fn follow_recent(&mut self) -> Result<String> {
            match (&self.current, self.checked) {
                (Some((_, name)), Some(at)) if at.elapsed() < DESKTOP_RECHECK => Ok(name.clone()),
                _ => self.follow(),
            }
        }

        /// Returns the input desktop's name ("Default", "Winlogon", ...).
        fn follow(&mut self) -> Result<String> {
            use windows::Win32::System::StationsAndDesktops::{
                CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop, DESKTOP_ACCESS_FLAGS,
                DESKTOP_CONTROL_FLAGS, UOI_NAME,
            };
            self.checked = Some(Instant::now());
            unsafe {
                let h = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(0x1000_0000)).context("OpenInputDesktop")?;
                let mut buf = [0u16; 128];
                let mut needed = 0u32;
                let _ = GetUserObjectInformationW(HANDLE(h.0), UOI_NAME, Some(buf.as_mut_ptr().cast()), (buf.len() * 2) as u32, Some(&mut needed));
                let name = String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(buf.len())]);
                if self.current.as_ref().is_some_and(|(_, n)| *n == name) {
                    let _ = CloseDesktop(h);
                    return Ok(name);
                }
                SetThreadDesktop(h).context("SetThreadDesktop")?;
                if let Some((old, _)) = self.current.take() {
                    let _ = CloseDesktop(old);
                }
                tracing::info!("agent: now on the {name} desktop");
                self.current = Some((h, name.clone()));
                Ok(name)
            }
        }
    }

    /// A frame as the app expects it: BGRA, rows packed.
    fn frame_reply(fr: &Frame) -> FromAgent {
        let mut data = Vec::with_capacity(fr.width as usize * fr.height as usize * 4);
        for y in 0..fr.height as usize {
            data.extend_from_slice(fr.row(y));
        }
        if fr.format == PixelFormat::Rgba {
            for px in data.chunks_exact_mut(4) {
                px.swap(0, 2);
            }
        }
        FromAgent::Frame { width: fr.width, height: fr.height, data }
    }

    /// Grab the monitor at (x, y) once with GDI, on this thread's desktop.
    fn gdi_grab(x: i32, y: i32) -> Option<Frame> {
        let m = om_video::list_monitors().ok()?.into_iter().find(|m| m.x == x && m.y == y)?;
        let (mut c, _) = om_video::open_capturer(om_video::CaptureKind::Xcap, Some(m.index), 1).ok()?;
        if let Err(e) = c.capture() {
            tracing::debug!("agent: GDI grab: {e:#}");
            return None;
        }
        let f = c.last()?;
        Some(Frame { width: f.width, height: f.height, stride: f.stride, format: f.format, data: f.data.clone() })
    }

    fn agent_conn(mut f: File) {
        let mut desk = Follower { current: None, checked: None };
        let mut injector = None;
        let mut capture: Option<(String, i32, i32, Box<dyn om_video::Capturer>)> = None;
        loop {
            let msg = match read_msg::<ToAgent>(&mut f) {
                Ok(m) => m,
                Err(_) => return,
            };
            match msg {
                ToAgent::Inject { events, map, allow_secure } => {
                    let Ok(name) = desk.follow_recent() else { continue };
                    if !name.eq_ignore_ascii_case("Default") && !allow_secure {
                        continue;
                    }
                    if injector.is_none() {
                        injector = om_input::create_injector().ok();
                    }
                    let map = map_from_wire(map);
                    if let Some(inj) = injector.as_mut() {
                        for ev in &events {
                            if inj.inject(ev, &map).is_ok() {
                                continue;
                            }
                            // The input desktop may have just changed (a UAC
                            // prompt, the lock screen): look again and retry.
                            let again = match desk.follow() {
                                Ok(n) if n.eq_ignore_ascii_case("Default") || allow_secure => inj.inject(ev, &map),
                                Ok(_) => continue,
                                Err(e) => Err(e),
                            };
                            if let Err(e) = again {
                                tracing::debug!("agent inject {ev:?}: {e:#}");
                            }
                        }
                    }
                }
                ToAgent::Frame { x, y } => {
                    let reply = (|| {
                        let name = match desk.follow() {
                            Ok(n) => n,
                            Err(e) => {
                                tracing::debug!("agent: follow desktop: {e:#}");
                                return None;
                            }
                        };
                        if !capture.as_ref().is_some_and(|(n, cx, cy, _)| *n == name && *cx == x && *cy == y) {
                            capture = None;
                            match om_video::open_dxgi_at(x, y, 50) {
                                Ok(c) => capture = Some((name, x, y, c)),
                                Err(e) => {
                                    tracing::debug!("agent capture on {name}: {e:#}");
                                    return None;
                                }
                            }
                        }
                        let (_, _, _, c) = capture.as_mut()?;
                        // A new duplication may have nothing until the screen
                        // changes; give it a few tries.
                        for _ in 0..10 {
                            if let Err(e) = c.capture() {
                                tracing::debug!("agent capture: {e:#}");
                                capture = None;
                                return None;
                            }
                            if c.last().is_some() {
                                break;
                            }
                        }
                        let (_, _, _, c) = capture.as_mut()?;
                        match c.last() {
                            Some(fr) => Some(frame_reply(fr)),
                            // DXGI has nothing until something is drawn; a
                            // still screen gets a one-off GDI grab instead.
                            None => gdi_grab(x, y).map(|fr| frame_reply(&fr)),
                        }
                    })();
                    if write_msg(&mut f, &reply.unwrap_or(FromAgent::NoFrame)).is_err() {
                        return;
                    }
                }
            }
        }
    }

}
