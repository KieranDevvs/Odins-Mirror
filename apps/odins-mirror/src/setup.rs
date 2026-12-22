//! Installing and uninstalling, with a window in the app's theme.
//!
//! There's one program: the release asset is this same executable named
//! `Odins-Mirror-Setup-…`. Started under a name containing "setup" (or with
//! `odins-mirror install`), it shows the installer, which copies itself into
//! a per-user folder (no administrator rights needed) and adds shortcuts.
//! The copy is the app. `odins-mirror uninstall` (what Windows' "Apps"
//! settings run) removes it again.
//!
//! | OS | Installed to | Also |
//! |---|---|---|
//! | Windows | `%LOCALAPPDATA%\Programs\Odin's Mirror` | Start menu / desktop shortcuts, "Apps" entry, sign-in start, optional system helper |
//! | Linux | `~/.local/share/odins-mirror` | `~/.local/bin` link, desktop entry, icons, autostart entry |
//! | macOS | `~/Applications/Odin's Mirror.app` | login item (LaunchAgent) |

use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use anyhow::{anyhow, Context as _, Result};
use egui::RichText;

use crate::ui_theme::{self as t, card, BAD, GOOD, MUTED, WARN};

pub const APP_NAME: &str = "Odin's Mirror";
const EXE_NAME: &str = if cfg!(windows) { "odins-mirror.exe" } else { "odins-mirror" };

/// Was this program started as the setup file (its name contains "setup")?
pub fn is_setup_exe() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().to_lowercase()))
        .is_some_and(|s| s.contains("setup"))
}

/// The folder the app is installed in.
pub fn install_dir() -> PathBuf {
    let home = || std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from).unwrap_or_default();
    if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| home().join("AppData/Local")).join("Programs").join(APP_NAME)
    } else if cfg!(target_os = "macos") {
        home().join("Applications").join(format!("{APP_NAME}.app"))
    } else {
        std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".local/share")).join("odins-mirror")
    }
}

/// Where the installed program lives.
pub fn installed_exe() -> PathBuf {
    if cfg!(target_os = "macos") {
        install_dir().join("Contents/MacOS").join(EXE_NAME)
    } else {
        install_dir().join(EXE_NAME)
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf()).to_string_lossy().to_lowercase();
    norm(a) == norm(b)
}

/// Is this the installed copy (and so the one that updates itself)?
pub fn is_installed_copy() -> bool {
    std::env::current_exe().is_ok_and(|me| same_file(&me, &installed_exe()))
}

/// What to set up besides the program itself.
#[derive(Clone, Copy)]
pub struct Options {
    pub start_menu: bool,
    pub desktop: bool,
    pub autostart: bool,
    /// Windows: the system helper (admin windows, UAC prompts, lock screen, Ctrl+Alt+Del).
    pub helper: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self { start_menu: true, desktop: true, autostart: false, helper: cfg!(windows) }
    }
}

/// Copy this program into place and set up shortcuts. `step` reports progress.
pub fn install(opts: Options, step: &dyn Fn(&str)) -> Result<Install> {
    let me = std::env::current_exe().context("find this program")?;
    let exe = installed_exe();
    step("Copying the program…");
    if !same_file(&me, &exe) {
        let dir = exe.parent().context("install folder")?;
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        if exe.exists() {
            // A running copy can't be overwritten, but it can be moved aside
            // (it's deleted on its next start; see `update::cleanup_old`).
            let old = exe.with_extension("old");
            let _ = std::fs::remove_file(&old);
            let _ = std::fs::rename(&exe, &old);
        }
        std::fs::copy(&me, &exe).with_context(|| format!("copy the program to {}", exe.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755));
        }
    }
    step("Adding shortcuts…");
    platform::integrate(&exe, &opts)?;
    let mut done = Install { helper_note: None };
    if opts.helper && cfg!(windows) {
        step("Installing the system helper (approve the administrator prompt)…");
        if let Err(e) = crate::helper::install_elevated_from(&exe, true) {
            done.helper_note = Some(format!("The system helper wasn't installed: {e:#}. You can install it later in Settings > Access."));
        }
    }
    Ok(done)
}

pub struct Install {
    /// Set if the optional system helper couldn't be installed.
    pub helper_note: Option<String>,
}

/// Remove the app: shortcuts, registration, the system helper, and (after
/// this program exits) its folder. Settings stay unless `remove_settings`.
pub fn uninstall(remove_settings: bool, step: &dyn Fn(&str)) -> Result<()> {
    if cfg!(windows) && crate::helper::status() != crate::helper::HelperStatus::NotInstalled {
        step("Removing the system helper (approve the administrator prompt)…");
        crate::helper::install_elevated(false).context("remove the system helper")?;
    }
    step("Removing shortcuts…");
    platform::unintegrate()?;
    if remove_settings {
        step("Deleting settings…");
        let _ = std::fs::remove_dir_all(crate::config_dir());
    }
    step("Removing the program…");
    platform::remove_after_exit(&install_dir())?;
    Ok(())
}

/// Windows "Apps" entry: keep its version in step after an update.
pub fn record_version() {
    #[cfg(windows)]
    platform::record_version();
}

// ---------------------------------------------------------------- Windows

#[cfg(windows)]
mod platform {
    use super::*;
    use windows::core::{Interface, PCWSTR};
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, IPersistFile, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteKeyValueW, RegDeleteTreeW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_DWORD,
        REG_OPTION_NON_VOLATILE, REG_SZ,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, SHGetKnownFolderPath, ShellLink, FOLDERID_Desktop, FOLDERID_Programs, KF_FLAG_DEFAULT};

    const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\OdinsMirror";
    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const RUN_VALUE: &str = "Odin's Mirror";

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn known_folder(id: &windows::core::GUID) -> Result<PathBuf> {
        unsafe {
            let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None)?;
            let s = p.to_string().map_err(|e| anyhow!("{e}"));
            CoTaskMemFree(Some(p.0 as *const _));
            Ok(PathBuf::from(s?))
        }
    }

    fn shortcut_paths() -> Result<(PathBuf, PathBuf)> {
        let lnk = format!("{APP_NAME}.lnk");
        Ok((known_folder(&FOLDERID_Programs)?.join(&lnk), known_folder(&FOLDERID_Desktop)?.join(&lnk)))
    }

    fn make_shortcut(lnk: &Path, exe: &Path) -> Result<()> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            let (exe_w, dir_w) = (wide(&exe.to_string_lossy()), wide(&exe.parent().unwrap_or(exe).to_string_lossy()));
            link.SetPath(PCWSTR(exe_w.as_ptr()))?;
            link.SetWorkingDirectory(PCWSTR(dir_w.as_ptr()))?;
            link.SetIconLocation(PCWSTR(exe_w.as_ptr()), 0)?;
            let desc = wide("Remote desktop and game streaming");
            link.SetDescription(PCWSTR(desc.as_ptr()))?;
            let file: IPersistFile = link.cast()?;
            let lnk_w = wide(&lnk.to_string_lossy());
            file.Save(PCWSTR(lnk_w.as_ptr()), true)?;
        }
        Ok(())
    }

    fn set_values(path: &str, values: &[(&str, Value)]) -> Result<()> {
        unsafe {
            let mut key = HKEY::default();
            let p = wide(path);
            RegCreateKeyExW(HKEY_CURRENT_USER, PCWSTR(p.as_ptr()), None, None, REG_OPTION_NON_VOLATILE, KEY_WRITE, None, &mut key, None)
                .ok()
                .with_context(|| format!("open HKCU\\{path}"))?;
            for (name, v) in values {
                let n = wide(name);
                let r = match v {
                    Value::Str(s) => {
                        let w = wide(s);
                        let bytes = std::slice::from_raw_parts(w.as_ptr() as *const u8, w.len() * 2);
                        RegSetValueExW(key, PCWSTR(n.as_ptr()), None, REG_SZ, Some(bytes))
                    }
                    Value::Dword(d) => RegSetValueExW(key, PCWSTR(n.as_ptr()), None, REG_DWORD, Some(&d.to_le_bytes())),
                };
                r.ok().with_context(|| format!("write {name}"))?;
            }
            let _ = RegCloseKey(key);
        }
        Ok(())
    }

    enum Value {
        Str(String),
        Dword(u32),
    }

    pub fn integrate(exe: &Path, opts: &Options) -> Result<()> {
        let (start_menu, desktop) = shortcut_paths()?;
        for (want, lnk) in [(opts.start_menu, &start_menu), (opts.desktop, &desktop)] {
            if want {
                make_shortcut(lnk, exe).with_context(|| format!("create {}", lnk.display()))?;
            } else {
                let _ = std::fs::remove_file(lnk);
            }
        }
        let quoted = format!("\"{}\"", exe.display());
        if opts.autostart {
            set_values(RUN_KEY, &[(RUN_VALUE, Value::Str(quoted.clone()))])?;
        } else {
            remove_run_value();
        }
        let size_kb = std::fs::metadata(exe).map(|m| (m.len() / 1024) as u32).unwrap_or(0);
        set_values(
            UNINSTALL_KEY,
            &[
                ("DisplayName", Value::Str(APP_NAME.into())),
                ("DisplayVersion", Value::Str(om_proto::APP_VERSION.into())),
                ("Publisher", Value::Str("Odin's Mirror".into())),
                ("DisplayIcon", Value::Str(format!("{},0", exe.display()))),
                ("InstallLocation", Value::Str(install_dir().display().to_string())),
                ("UninstallString", Value::Str(format!("{quoted} uninstall"))),
                ("QuietUninstallString", Value::Str(format!("{quoted} uninstall"))),
                ("URLInfoAbout", Value::Str(format!("https://github.com/{}", crate::update::REPO))),
                ("EstimatedSize", Value::Dword(size_kb)),
                ("NoModify", Value::Dword(1)),
                ("NoRepair", Value::Dword(1)),
            ],
        )
    }

    pub fn record_version() {
        let _ = set_values(UNINSTALL_KEY, &[("DisplayVersion", Value::Str(om_proto::APP_VERSION.into()))]);
    }

    fn remove_run_value() {
        let (k, v) = (wide(RUN_KEY), wide(RUN_VALUE));
        unsafe {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, PCWSTR(k.as_ptr()), PCWSTR(v.as_ptr()));
        }
    }

    pub fn unintegrate() -> Result<()> {
        if let Ok((a, b)) = shortcut_paths() {
            let _ = std::fs::remove_file(a);
            let _ = std::fs::remove_file(b);
        }
        remove_run_value();
        let k = wide(UNINSTALL_KEY);
        unsafe {
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(k.as_ptr()));
        }
        Ok(())
    }

    /// The folder holds the running program, so delete it once we've exited.
    pub fn remove_after_exit(dir: &Path) -> Result<()> {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        // cmd.exe has its own quoting rules: pass its command line as is
        // (Rust's argument escaping would turn the quotes into \").
        let script = format!("/c ping -n 4 127.0.0.1 >nul & rmdir /s /q \"{}\"", dir.display());
        std::process::Command::new("cmd.exe")
            .raw_arg(&script)
            .current_dir(std::env::temp_dir())
            .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
            .spawn()
            .context("schedule removing the program folder")?;
        Ok(())
    }
}

// ---------------------------------------------------------------- Linux

#[cfg(all(unix, not(target_os = "macos")))]
mod platform {
    use super::*;

    fn home() -> PathBuf {
        std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
    }

    fn desktop_entry(exe: &Path) -> String {
        format!(
            "[Desktop Entry]\nType=Application\nName={APP_NAME}\nComment=Remote desktop and game streaming\nExec=\"{}\"\nIcon=odins-mirror\nTerminal=false\nCategories=Network;RemoteAccess;\n",
            exe.display()
        )
    }

    pub fn integrate(exe: &Path, opts: &Options) -> Result<()> {
        let bin = home().join(".local/bin");
        std::fs::create_dir_all(&bin)?;
        let link = bin.join("odins-mirror");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(exe, &link).with_context(|| format!("link {}", link.display()))?;
        let apps = home().join(".local/share/applications/odins-mirror.desktop");
        if opts.start_menu || opts.desktop {
            std::fs::create_dir_all(apps.parent().unwrap())?;
            std::fs::write(&apps, desktop_entry(exe))?;
        }
        let icon = home().join(".local/share/icons/hicolor/256x256/apps/odins-mirror.png");
        std::fs::create_dir_all(icon.parent().unwrap())?;
        std::fs::write(&icon, crate::branding::ICON_256)?;
        let autostart = home().join(".config/autostart/odins-mirror.desktop");
        if opts.autostart {
            std::fs::create_dir_all(autostart.parent().unwrap())?;
            std::fs::write(&autostart, desktop_entry(exe))?;
        } else {
            let _ = std::fs::remove_file(&autostart);
        }
        Ok(())
    }

    pub fn unintegrate() -> Result<()> {
        for p in [
            ".local/bin/odins-mirror",
            ".local/share/applications/odins-mirror.desktop",
            ".local/share/icons/hicolor/256x256/apps/odins-mirror.png",
            ".config/autostart/odins-mirror.desktop",
        ] {
            let _ = std::fs::remove_file(home().join(p));
        }
        Ok(())
    }

    /// A running program's file can be deleted on Linux.
    pub fn remove_after_exit(dir: &Path) -> Result<()> {
        std::fs::remove_dir_all(dir).with_context(|| format!("remove {}", dir.display()))
    }
}

// ---------------------------------------------------------------- macOS

#[cfg(target_os = "macos")]
mod platform {
    use super::*;

    fn agent_plist() -> PathBuf {
        std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join("Library/LaunchAgents/com.odinsmirror.app.plist")
    }

    pub fn integrate(exe: &Path, opts: &Options) -> Result<()> {
        let contents = install_dir().join("Contents");
        std::fs::write(
            contents.join("Info.plist"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleName</key><string>{APP_NAME}</string>
<key>CFBundleIdentifier</key><string>com.odinsmirror.app</string>
<key>CFBundleExecutable</key><string>odins-mirror</string>
<key>CFBundleVersion</key><string>{v}</string>
<key>CFBundleShortVersionString</key><string>{v}</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>LSMinimumSystemVersion</key><string>13.0</string>
<key>NSHighResolutionCapable</key><true/>
</dict></plist>
"#,
                v = om_proto::APP_VERSION
            ),
        )?;
        let plist = agent_plist();
        if opts.autostart {
            std::fs::create_dir_all(plist.parent().unwrap())?;
            std::fs::write(
                &plist,
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>com.odinsmirror.app</string>
<key>ProgramArguments</key><array><string>{}</string></array>
<key>RunAtLoad</key><true/>
</dict></plist>
"#,
                    exe.display()
                ),
            )?;
        } else {
            let _ = std::fs::remove_file(&plist);
        }
        Ok(())
    }

    pub fn unintegrate() -> Result<()> {
        let _ = std::fs::remove_file(agent_plist());
        Ok(())
    }

    pub fn remove_after_exit(dir: &Path) -> Result<()> {
        std::fs::remove_dir_all(dir).with_context(|| format!("remove {}", dir.display()))
    }
}

// ---------------------------------------------------------------- window

enum Page {
    Choose,
    Working(String),
    Done(Option<String>),
    Failed(String),
}

enum Msg {
    Step(String),
    Done(Result<Option<String>, String>),
}

struct SetupApp {
    uninstall: bool,
    opts: Options,
    remove_settings: bool,
    open_after: bool,
    page: Page,
    rx: Option<mpsc::Receiver<Msg>>,
    logo: Option<egui::TextureHandle>,
    #[cfg(windows)]
    shape: crate::window_shape::WindowShape,
    /// Script control (testing), as in the app window.
    automation: Option<crate::automation::Automation>,
}

/// Show the installer (`uninstall` false) or the uninstaller.
pub fn run_window(uninstall: bool) -> Result<()> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(if uninstall { format!("Uninstall {APP_NAME}") } else { format!("{APP_NAME} Setup") })
        .with_inner_size([WIDTH, 300.0])
        .with_resizable(false)
        .with_decorations(false)
        .with_transparent(!cfg!(windows));
    if let Some(icon) = crate::branding::egui_icon() {
        viewport = viewport.with_icon(Arc::new(icon));
    }
    let viewport = crate::automation::place_for_test(viewport);
    let options = eframe::NativeOptions { viewport, renderer: eframe::Renderer::Wgpu, ..Default::default() };
    eframe::run_native(
        "Odin's Mirror Setup",
        options,
        Box::new(move |cc| {
            t::apply(&cc.egui_ctx);
            Ok(Box::new(SetupApp {
                uninstall,
                opts: Options::default(),
                remove_settings: false,
                open_after: true,
                page: Page::Choose,
                rx: None,
                logo: crate::branding::logo_texture(&cc.egui_ctx),
                #[cfg(windows)]
                shape: Default::default(),
                automation: crate::automation::Automation::start_if_enabled(&cc.egui_ctx, &crate::config_dir()),
            }))
        }),
    )
    .map_err(|e| anyhow!("setup window: {e}"))
}

impl SetupApp {
    fn start(&mut self, ctx: &egui::Context) {
        let (tx, rx) = mpsc::channel();
        let (uninstall, opts, remove_settings, ctx) = (self.uninstall, self.opts, self.remove_settings, ctx.clone());
        std::thread::spawn(move || {
            let step = |s: &str| {
                let _ = tx.send(Msg::Step(s.to_string()));
                ctx.request_repaint();
            };
            let r = if uninstall {
                uninstall_now(remove_settings, &step).map(|_| None)
            } else {
                install(opts, &step).map(|i| i.helper_note)
            };
            let _ = tx.send(Msg::Done(r.map_err(|e| format!("{e:#}"))));
            ctx.request_repaint();
        });
        self.rx = Some(rx);
        self.page = Page::Working("Starting…".into());
    }

    fn poll(&mut self) {
        let Some(rx) = &self.rx else { return };
        while let Ok(m) = rx.try_recv() {
            match m {
                Msg::Step(s) => self.page = Page::Working(s),
                Msg::Done(Ok(note)) => self.page = Page::Done(note),
                Msg::Done(Err(e)) => self.page = Page::Failed(e),
            }
        }
    }
}

fn uninstall_now(remove_settings: bool, step: &dyn Fn(&str)) -> Result<()> {
    uninstall(remove_settings, step)
}

/// The setup window's width, and the most height it grows to before its
/// content scrolls.
const WIDTH: f32 = 520.0;
const MAX_HEIGHT: f32 = 640.0;

/// What a dialog button asked for.
enum Btn {
    Go,
    Cancel,
    Finish,
    TryAgain,
}

impl SetupApp {
    /// The page's content (everything but the buttons).
    fn content(&mut self, ui: &mut egui::Ui) {
        match &self.page {
            Page::Choose if self.uninstall => {
                card(ui, &format!("Remove {APP_NAME}"), |ui| {
                    ui.label(format!("This removes {APP_NAME} {} from this computer.", om_proto::APP_VERSION));
                    ui.label(RichText::new(install_dir().display().to_string()).small().color(MUTED));
                    ui.add_space(4.0);
                    if cfg!(windows) && crate::helper::status() != crate::helper::HelperStatus::NotInstalled {
                        ui.label(RichText::new("The system helper is removed too (Windows asks for administrator permission).").small().color(MUTED));
                    }
                    t::checkbox(ui, &mut self.remove_settings, "Also delete my settings, recent computers and sign-in");
                });
            }
            Page::Choose => {
                card(ui, &format!("Install {APP_NAME} {}", om_proto::APP_VERSION), |ui| {
                    ui.label("Installs for you only: no administrator rights needed.");
                    ui.label(RichText::new(install_dir().display().to_string()).small().color(MUTED));
                    ui.add_space(6.0);
                    t::checkbox(ui, &mut self.opts.start_menu, if cfg!(windows) { "Start menu shortcut" } else { "Add to the app menu" });
                    if cfg!(windows) {
                        t::checkbox(ui, &mut self.opts.desktop, "Desktop shortcut");
                    }
                    t::checkbox(ui, &mut self.opts.autostart, "Start when I sign in");
                    if cfg!(windows) {
                        t::checkbox(ui, &mut self.opts.helper, "System helper: admin windows, UAC prompts, lock screen, Ctrl+Alt+Del");
                        ui.label(RichText::new("The system helper asks for administrator permission once.").small().color(MUTED));
                    }
                });
            }
            Page::Working(step) => {
                let step = step.clone();
                card(ui, if self.uninstall { "Uninstalling" } else { "Installing" }, |ui| {
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new().size(16.0).color(MUTED));
                        ui.label(step);
                    });
                });
            }
            Page::Done(note) => {
                let note = note.clone();
                card(ui, if self.uninstall { "Uninstalled" } else { "Installed" }, |ui| {
                    if self.uninstall {
                        ui.label(RichText::new(format!("{APP_NAME} has been removed.")).color(GOOD));
                    } else {
                        ui.label(RichText::new(format!("{APP_NAME} is installed.")).color(GOOD));
                        if let Some(n) = &note {
                            ui.label(RichText::new(n).color(WARN));
                        }
                        ui.add_space(4.0);
                        t::checkbox(ui, &mut self.open_after, &format!("Open {APP_NAME} now"));
                    }
                });
            }
            Page::Failed(e) => {
                let e = e.clone();
                card(ui, "Something went wrong", |ui| {
                    ui.label(RichText::new(e).color(BAD));
                });
            }
        }
    }

    /// The page's buttons, primary first (it ends up furthest right).
    fn buttons(&self, ui: &mut egui::Ui) -> Option<Btn> {
        let mut pressed = None;
        let mut button = |ui: &mut egui::Ui, text: &str, b: Btn| {
            if t::button(ui, text).clicked() {
                pressed = Some(b);
            }
        };
        match &self.page {
            Page::Choose => {
                button(ui, if self.uninstall { "Uninstall" } else { "Install" }, Btn::Go);
                button(ui, "Cancel", Btn::Cancel);
            }
            Page::Working(_) => {}
            Page::Done(_) => button(ui, if self.uninstall { "Close" } else { "Finish" }, Btn::Finish),
            Page::Failed(_) => {
                button(ui, "Try again", Btn::TryAgain);
                button(ui, "Close", Btn::Cancel);
            }
        }
        pressed
    }
}

impl eframe::App for SetupApp {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if let Some(a) = &mut self.automation {
            a.on_input(ctx, raw_input);
        }
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        if cfg!(windows) {
            egui::Rgba::from(t::BACK).to_array()
        } else {
            [0.0; 4]
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        #[cfg(windows)]
        self.shape.update(frame, ui.ctx());
        #[cfg(not(windows))]
        let _ = frame;
        self.poll();
        if matches!(self.page, Page::Working(_)) {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }
        let ctx = ui.ctx().clone();
        let title = if self.uninstall { format!("Uninstall {APP_NAME}") } else { format!("{APP_NAME} Setup") };
        let logo = self.logo.as_ref().map(|t| t.id());
        #[cfg(windows)]
        let inset = self.shape.bottom_clip;
        #[cfg(not(windows))]
        let inset = 0.0;
        let (mut room, mut content_h, mut pressed) = (0.0, 0.0, None);
        egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
            t::dialog_frame(ui, &title, logo, inset, |ui| {
                let w = ui.available_width();
                // Room for the button row: the space above it, the button, and
                // egui's gap before each of those two.
                let footer = 12.0 + 24.0 + 2.0 * ui.spacing().item_spacing.y;
                room = (ui.available_height() - footer).max(40.0);
                content_h = ui
                    .allocate_ui(egui::vec2(w, room), |ui| t::scroll_area_sized(ui, "setup", |ui| self.content(ui)).1)
                    .inner;
                ui.add_space(12.0);
                pressed = ui.allocate_ui(egui::vec2(w, 24.0), |ui| t::dialog_buttons(ui, |ui| self.buttons(ui))).inner;
            });
        });
        match pressed {
            Some(Btn::Go) => self.start(&ctx),
            Some(Btn::Cancel) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            Some(Btn::TryAgain) => self.page = Page::Choose,
            Some(Btn::Finish) => {
                if !self.uninstall && self.open_after {
                    let _ = std::process::Command::new(installed_exe()).current_dir(install_dir()).spawn();
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            None => {}
        }
        // Fit the window to its content, up to MAX_HEIGHT (then it scrolls).
        let height = ctx.content_rect().height();
        let want = (height - room + content_h).clamp(160.0, MAX_HEIGHT).round();
        if (want - height).abs() > 0.5 {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(WIDTH, want)));
        }
    }
}
