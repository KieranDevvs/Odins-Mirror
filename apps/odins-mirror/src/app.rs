//! The app window: what opens when you double-click the exe.
//!
//! - **Share this PC**: start/stop hosting, connection details, viewers,
//!   video, audio and input settings.
//! - **Connect**: open viewers to other computers (each runs as a child
//!   process, see `launcher`), with recent hosts and remembered identities.
//!
//! - **Friends** (optional): sign in to an identity server to see friends
//!   and connect to their computers without knowing their address.
//!
//! All of them work at the same time.

use std::collections::HashSet;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Result};
use egui::RichText;
use om_audio::FilterMode;
use tokio::sync::watch;

use crate::account::{Account, Cmd as AccountCmd, Phase};
use crate::host::config::NetworkConfig;
use crate::host::upnp::UpnpStatus;
use crate::host::{HostConfig, HostService, Overrides, Sharing};
use crate::launcher::{self, ClientConfig, SessionStatus, Target, ViewerSession};
use crate::ui_theme::{self as t, card, pill, ACCENT, BAD, GOOD, MUTED, WARN};

#[derive(Default)]
pub struct Options {
    pub overrides: Overrides,
    /// Settings already loaded (with CLI overrides applied).
    pub initial_config: Option<HostConfig>,
}

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Computers,
    ThisPc,
    Friends,
    Settings,
}

#[derive(PartialEq, Clone, Copy)]
enum SettingsPage {
    Stream,
    Audio,
    Input,
    Access,
    Viewer,
    Network,
    About,
}

pub fn run(opts: Options) -> Result<()> {
    // Already running (perhaps only in the tray): open that window instead.
    if crate::tray::open_running_copy() {
        tracing::info!("already running; opened its window");
        return Ok(());
    }
    let rt = tokio::runtime::Runtime::new()?;
    let config_path = crate::config_dir().join("host.toml");
    let cfg = opts.initial_config.clone().unwrap_or_else(|| HostConfig::load(&config_path));
    let (config, _) = watch::channel(cfg);
    let client_path = crate::config_dir().join("client.toml");
    let client = ClientConfig::load(&client_path);

    let mut viewport = egui::ViewportBuilder::default();
    if let Some(icon) = crate::branding::egui_icon() {
        viewport = viewport.with_icon(Arc::new(icon));
    }
    let options = eframe::NativeOptions {
        viewport: viewport
            .with_title("Odin's Mirror")
            .with_inner_size([580.0, 800.0])
            .with_min_inner_size([460.0, 500.0])
            // Drawn by ui_theme::window_frame (Deumos title bar and border).
            .with_decorations(false)
            // Windows cuts the shape with a window region instead (window_shape.rs).
            .with_transparent(!cfg!(windows)),
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };
    let handle = rt.handle().clone();
    let save_path = config_path.clone();
    let client_save_path = client_path.clone();
    let result = eframe::run_native(
        "Odin's Mirror",
        options,
        Box::new(move |cc| {
            t::apply(&cc.egui_ctx);
            let repaint = cc.egui_ctx.clone();
            let account = Account::start(&handle, client.account.clone(), move || repaint.request_repaint());
            let auto_update = !client.no_update_check;
            let mut app = App {
                controls: crate::controls::Controls::new(handle.clone(), cc.egui_ctx.clone()),
                rt: handle,
                config,
                config_path,
                overrides: opts.overrides,
                service: None,
                service_error: None,
                busy: None,
                host_saver: saver(move |c: &HostConfig| c.save(&save_path)),
                client_saver: saver(move |c: &ClientConfig| c.save(&client_save_path)),
                lan_ip: lan_ip_watcher(),
                tab: Tab::Computers,
                settings_page: SettingsPage::Stream,
                show_details: false,
                helper: (std::time::Instant::now() - Duration::from_secs(60), crate::helper::HelperStatus::NotInstalled),
                helper_job: None,
                helper_error: None,
                applied: None,
                apply_pending: None,
                seen_approvals: HashSet::new(),
                hwnd: Arc::new(AtomicIsize::new(0)),
                new_app: String::new(),
                id_server: client.account.as_ref().map(|a| a.server.clone()).unwrap_or_default(),
                id_username: String::new(),
                id_password: String::new(),
                add_friend: String::new(),
                confirm_remove: None,
                account,
                client,
                address: String::new(),
                sessions: Vec::new(),
                next_session: 1,
                connect_error: None,
                logo: crate::branding::logo_texture(&cc.egui_ctx),
                #[cfg(windows)]
                shape: Default::default(),
                popup: Default::default(),
                automation: crate::automation::Automation::start_if_enabled(&cc.egui_ctx, &crate::config_dir()),
                updater: crate::update::Updater::start(&cc.egui_ctx, auto_update),
                tray: crate::tray::Tray::start(&cc.egui_ctx),
                in_tray: false,
                quitting: false,
            };
            if let Some(r) = app.client.recent.first() {
                app.address = r.address.clone();
            }
            // Always shared: nobody gets in without being approved in this window.
            app.start_sharing(&cc.egui_ctx);
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow!("app window: {e}"));
    rt.shutdown_timeout(Duration::from_secs(1));
    result
}

struct App {
    rt: tokio::runtime::Handle,
    config: watch::Sender<HostConfig>,
    config_path: PathBuf,
    overrides: Overrides,
    /// Created the first time sharing starts (sets up capture, input hooks, audio).
    service: Option<Arc<HostService>>,
    service_error: Option<String>,
    /// Start/stop running in the background; the UI keeps drawing meanwhile.
    busy: Option<Pending>,
    /// Settings are written on a background thread (latest wins), never in a frame.
    host_saver: mpsc::Sender<HostConfig>,
    client_saver: mpsc::Sender<ClientConfig>,
    /// This PC's LAN address, refreshed in the background.
    lan_ip: Arc<Mutex<Option<IpAddr>>>,
    tab: Tab,
    settings_page: SettingsPage,
    /// This PC: show the fingerprint too.
    show_details: bool,
    /// System helper status (checked every few seconds) and an install or
    /// removal in progress.
    helper: (std::time::Instant, crate::helper::HelperStatus),
    helper_job: Option<mpsc::Receiver<Result<(), String>>>,
    helper_error: Option<String>,
    /// Network and video settings the running share was started with.
    applied: Option<SharingKey>,
    /// When the settings were last seen to differ (applied once they settle).
    apply_pending: Option<std::time::Instant>,
    /// Connection requests already announced (taskbar flash).
    seen_approvals: HashSet<u64>,
    /// Native window handle, so requests can flash the taskbar from any thread.
    hwnd: Arc<AtomicIsize>,
    new_app: String,

    /// Identity server sign-in (optional).
    account: Account,
    id_server: String,
    id_username: String,
    id_password: String,
    add_friend: String,
    /// Friend whose Remove button was clicked once (click again to confirm).
    confirm_remove: Option<String>,

    client: ClientConfig,
    address: String,
    sessions: Vec<ViewerSession>,
    next_session: u64,
    connect_error: Option<String>,
    /// Sleep, turn off and such for computers that trust this one.
    controls: crate::controls::Controls,

    logo: Option<egui::TextureHandle>,
    #[cfg(windows)]
    shape: crate::window_shape::WindowShape,
    /// Connection requests in the corner of the screen, outside the app.
    popup: crate::approval_popup::ApprovalPopup,
    /// Script control, when started with ODINS_MIRROR_AUTOMATION=1.
    automation: Option<crate::automation::Automation>,
    /// New versions from GitHub Releases (installed copies only).
    updater: crate::update::Updater,
    /// The notification-area icon (Windows), shown while the window is closed.
    tray: Option<crate::tray::Tray>,
    /// The window is closed and the app carries on in the tray.
    in_tray: bool,
    /// Closing for good (Quit, or restarting after an update).
    quitting: bool,
}

impl eframe::App for App {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if let Some(a) = &mut self.automation {
            a.on_input(ctx, raw_input);
        }
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        if cfg!(windows) {
            // The window region does the cutting on Windows (see window_shape.rs).
            egui::Rgba::from(t::BACK).to_array()
        } else {
            [0.0; 4]
        }
    }

    /// Runs every frame, also while the window is closed to the tray (when
    /// `ui` doesn't): sharing, viewers and the tray keep working.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(500));
        self.poll_busy();
        self.poll_sessions();
        if self.controls.poll(&mut self.client) {
            self.save_client();
        }
        self.poll_account();
        self.poll_approvals(ctx);
        self.apply_settings_when_idle(ctx);
        self.poll_tray(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        #[cfg(windows)]
        self.shape.update(frame, ui.ctx());
        #[cfg(windows)]
        if let Some(h) = crate::window_shape::hwnd(frame) {
            self.hwnd.store(h, Ordering::Relaxed);
        }
        #[cfg(not(windows))]
        let _ = frame;
        self.popup.show(ui.ctx(), self.service.as_ref(), self.logo.as_ref().map(|t| t.id()), &self.hwnd);

        let mut cfg = self.config.borrow().clone();
        let before = cfg.clone();
        let logo = self.logo.as_ref().map(|t| t.id());
        egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
            #[cfg(windows)]
            let inset = self.shape.bottom_clip;
            #[cfg(not(windows))]
            let inset = 0.0;
            t::window_frame(ui, "Odin's Mirror", logo, inset, |ui| {
                self.header(ui);
                ui.add_space(6.0);
                self.approvals_card(ui);
                self.transfers_cards(ui);
                self.update_card(ui);
                t::scroll_area(ui, "main", |ui| match self.tab {
                    Tab::Computers => self.computers_tab(ui),
                    Tab::ThisPc => self.this_pc_tab(ui, &cfg),
                    Tab::Friends => self.friends_tab(ui),
                    Tab::Settings => self.settings_tab(ui, &mut cfg),
                });
            });
        });
        if cfg != before {
            if self.service.is_none() {
                // With a running service, `apply_config_changes` saves instead.
                let _ = self.host_saver.send(cfg.clone());
            }
            self.config.send_replace(cfg);
        }
    }

    fn on_exit(&mut self) {
        for s in &self.sessions {
            s.close();
        }
        if let Some(s) = &self.service {
            // Give the router forward time to be removed before the runtime shuts down.
            s.stop_and_wait(Duration::from_secs(8));
        }
    }
}

impl App {
    /// Closing the window: carry on in the tray when that's turned on (and
    /// there is a tray), else quit. The tray's Open and Quit.
    fn poll_tray(&mut self, ctx: &egui::Context) {
        let Some(tray) = &self.tray else { return };
        let mut open = false;
        while let Ok(e) = tray.events.try_recv() {
            match e {
                crate::tray::Event::Open => open = true,
                crate::tray::Event::Quit => {
                    self.quitting = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting && !self.client.no_tray {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            tray.set_visible(true);
            self.in_tray = true;
            tracing::info!("window closed; still running in the tray");
        }
        if open && !self.quitting {
            if self.in_tray {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                tray.set_visible(false);
                self.in_tray = false;
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
    }

    fn sharing(&self) -> Sharing {
        self.service.as_ref().map(|s| s.sharing.lock().unwrap().clone()).unwrap_or(Sharing::Stopped)
    }

    /// Start sharing, or restart it with new network/video settings. Setting
    /// up capture, input hooks, audio and the hardware encoder takes a second
    /// or two, so it runs off the UI thread.
    fn start_sharing(&mut self, ctx: &egui::Context) {
        if self.busy.is_some() {
            return;
        }
        self.service_error = None;
        let (tx, rx) = mpsc::channel();
        let existing = self.service.clone();
        let restarting = existing.as_ref().is_some_and(|s| s.is_sharing());
        let login = self.account.saved.clone();
        let key = SharingKey::of(&self.config.borrow());
        let hwnd = self.hwnd.clone();
        let (rt, config, path, overrides, ctx) =
            (self.rt.clone(), self.config.clone(), self.config_path.clone(), self.overrides.clone(), ctx.clone());
        std::thread::Builder::new()
            .name("om-start-sharing".into())
            .spawn(move || {
                let done = match existing.map(Ok).unwrap_or_else(|| HostService::new(rt, config, path, overrides, login)) {
                    Ok(s) => {
                        if s.is_sharing() {
                            s.stop();
                        }
                        // Wake the window for connection requests, and flash the
                        // taskbar for new ones (even while minimised).
                        let wake = ctx.clone();
                        *s.state.on_approvals_changed.lock().unwrap() = Some(Box::new(move |new: bool| {
                            wake.request_repaint();
                            #[cfg(windows)]
                            if new {
                                let h = hwnd.load(Ordering::Relaxed);
                                if h != 0 {
                                    crate::window_shape::flash(h);
                                }
                            }
                            #[cfg(not(windows))]
                            let _ = (new, &hwnd);
                        }));
                        let err = s.start().err().map(|e| format!("{e:#}"));
                        Done::Started(Some(s), err, key)
                    }
                    Err(e) => Done::Started(None, Some(format!("{e:#}")), key),
                };
                let _ = tx.send(done);
                ctx.request_repaint();
            })
            .expect("spawn thread");
        self.busy = Some(Pending { label: if restarting { "Applying new settings..." } else { "Starting..." }, rx });
    }

    fn poll_busy(&mut self) {
        let Some(p) = &self.busy else { return };
        match p.rx.try_recv() {
            Ok(Done::Started(service, err, key)) => {
                if service.is_some() {
                    self.service = service;
                }
                self.service_error = err;
                self.applied = Some(key);
                self.busy = None;
            }
            Err(mpsc::TryRecvError::Disconnected) => self.busy = None,
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    /// Network changes need sharing restarted, which would cut off
    /// anyone watching: apply them once nobody is (and the settings have
    /// stopped changing, so dragging a slider restarts once).
    fn apply_settings_when_idle(&mut self, ctx: &egui::Context) {
        let Some(s) = self.service.clone() else { return };
        if self.busy.is_some() {
            return;
        }
        let key = SharingKey::of(&self.config.borrow());
        let Some(applied) = &self.applied else { return };
        if *applied == key {
            self.apply_pending = None;
            return;
        }
        let idle = s.state.clients.lock().unwrap().is_empty() && s.state.pending_approvals().is_empty();
        let since = *self.apply_pending.get_or_insert_with(std::time::Instant::now);
        if !idle || since.elapsed() < Duration::from_millis(1500) {
            ctx.request_repaint_after(Duration::from_millis(300));
            return;
        }
        self.apply_pending = None;
        self.start_sharing(ctx);
    }

    fn poll_approvals(&mut self, ctx: &egui::Context) {
        let pending = self.service.as_ref().map(|s| s.state.pending_approvals()).unwrap_or_default();
        for r in &pending {
            if self.seen_approvals.insert(r.id) {
                ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Critical));
            }
        }
        self.seen_approvals.retain(|id| pending.iter().any(|r| r.id == *id));
        if !pending.is_empty() {
            // Keep the countdown moving.
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    /// Files viewers copied, with Save to Downloads (above every tab).
    fn transfers_cards(&mut self, ui: &mut egui::Ui) {
        let Some(s) = self.service.clone() else { return };
        let transfers = s.state.transfers.clone();
        for item in transfers.list() {
            card(ui, &format!("Files from {}", item.from), |ui| crate::transfers::show(ui, &transfers, &item));
            ui.add_space(8.0);
        }
        if transfers.busy() {
            ui.ctx().request_repaint_after(Duration::from_millis(150));
        }
    }

    /// Connection requests, shown above every tab until answered.
    fn approvals_card(&mut self, ui: &mut egui::Ui) {
        let Some(s) = self.service.clone() else { return };
        let pending = s.state.pending_approvals();
        for r in pending {
            let title = if r.pairing { "A device wants to be trusted" } else { "Someone wants to connect" };
            card(ui, title, |ui| {
                crate::approval_popup::request_body(ui, &s.state, &r, true);
            });
            ui.add_space(8.0);
        }
    }

    fn header(&mut self, ui: &mut egui::Ui) {
        let mut tab = self.tab;
        let requests = self.account.state().friends.incoming.len();
        let friends = if requests > 0 { format!("Friends ({requests})") } else { "Friends".to_string() };
        let items = [(Tab::Computers, "Computers"), (Tab::ThisPc, "This PC"), (Tab::Friends, friends.as_str()), (Tab::Settings, "Settings")];
        let watching = self.service.as_ref().map_or(0, |s| s.state.clients.lock().unwrap().len());
        let sharing = self.sharing();
        let open_pc = t::tab_bar(ui, &mut tab, &items, |ui| match sharing {
            Sharing::Listening(_) => {
                // Right to left: the count sits on the right, "Shared" before it.
                let count = t::pill_link(ui, &format!("{watching} Watching"), if watching > 0 { GOOD } else { MUTED }).clicked();
                let shared = t::pill_link(ui, "Shared", GOOD).clicked();
                count || shared
            }
            Sharing::Failed(_) => t::pill_link(ui, "Sharing failed", BAD).clicked(),
            Sharing::Stopped => t::pill_link(ui, "Starting...", MUTED).clicked(),
        });
        self.tab = if open_pc { Tab::ThisPc } else { tab };
    }

    // ------------------------------------------------------------ computers tab

    /// Everything you can connect to: a friend's shared computer, an address
    /// you've used before, or a new address. Each row shows its viewer
    /// window's state, if one is open.
    fn computers_tab(&mut self, ui: &mut egui::Ui) {
        let (mut go, mut pair) = (false, false);
        card(ui, "Connect by address", |ui| {
            ui.horizontal(|ui| {
                let w = (ui.available_width() - 160.0).max(150.0);
                let a = t::text_field(ui, &mut self.address, "e.g. 192.168.1.20 or my-pc.local", w);
                go |= a.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let ready = !self.address.trim().is_empty();
                go |= ui.add_enabled_ui(ready, |ui| t::button(ui, "Connect")).inner.clicked();
                pair |= ui
                    .add_enabled_ui(ready, |ui| t::button(ui, "Pair").on_hover_text("Ask that computer to trust this one, without opening its screen."))
                    .inner
                    .clicked();
            });
            let remembered = self.client.find(&launcher::with_default_port(&self.address)).is_some_and(|r| r.fingerprint.is_some());
            let hint = if remembered {
                "Known computer: if a different one answers at this address, it's refused."
            } else {
                "The person at that computer is asked to let you in."
            };
            ui.label(RichText::new(hint).small().color(if remembered { GOOD } else { MUTED }));
            if let Some(e) = &self.connect_error {
                ui.colored_label(BAD, e);
            }
            // Pairing with a computer that isn't in the list below yet.
            if !self.client.recent.iter().any(|r| self.controls.is_open(&r.address)) {
                self.controls.show(ui, &self.client);
            }
        });
        if pair {
            self.controls.pair(&launcher::with_default_port(&self.address), &self.client);
        }
        if go && !self.address.trim().is_empty() {
            let addr = launcher::with_default_port(&self.address);
            self.launch(&addr);
        }
        ui.add_space(8.0);

        let st = self.account.state();
        let mut act: Option<(RowAct, RowTarget)> = None;
        card(ui, "Computers", |ui| {
            // Viewer windows that don't belong to a row below (a new address,
            // or a friend's computer that has since gone).
            let friend_rows: Vec<(String, u64)> = st
                .friends
                .friends
                .iter()
                .filter(|f| f.online)
                .flat_map(|f| f.machines.iter().map(|m| (f.username.clone(), m.id)))
                .collect();
            let others: Vec<&ViewerSession> = self
                .sessions
                .iter()
                .filter(|s| match &s.target {
                    Target::Direct { address, .. } => !self.client.recent.iter().any(|r| r.address == *address),
                    Target::Friend { friend, machine, .. } => {
                        self.client.account.is_none() || !friend_rows.iter().any(|(f, m)| f == friend && m == machine)
                    }
                })
                .collect();
            if !others.is_empty() {
                t::subheading(ui, "Viewer windows");
                for s in others {
                    if let Some(a) = computer_row(ui, &s.address, "", Some(s), false, true, None) {
                        act = Some((a, RowTarget::Session(s.id)));
                    }
                }
                ui.add_space(6.0);
            }

            t::subheading(ui, "Friends' computers");
            if self.client.account.is_none() {
                ui.label(RichText::new("Sign in on the Friends tab to see your friends' computers here.").color(MUTED));
            } else {
                let mut any = false;
                for f in st.friends.friends.iter().filter(|f| f.online) {
                    for m in &f.machines {
                        any = true;
                        let sess = self.sessions.iter().rev().find(
                            |s| matches!(&s.target, Target::Friend { friend, machine, .. } if *friend == f.username && *machine == m.id),
                        );
                        if let Some(a) = computer_row(ui, &f.username, &m.name, sess, false, false, None) {
                            act = Some((a, RowTarget::Friend(f.username.clone(), m.id, m.name.clone())));
                        }
                    }
                }
                if !any {
                    let offline = st.friends.friends.iter().filter(|f| !f.online).count();
                    let text = match (st.friends.friends.len(), offline) {
                        (0, _) => "Add friends on the Friends tab to connect to their computers.".to_string(),
                        _ => "None of your friends are sharing right now.".to_string(),
                    };
                    ui.label(RichText::new(text).color(MUTED));
                }
            }

            ui.add_space(6.0);
            t::subheading(ui, "Recent");
            if self.client.recent.is_empty() {
                ui.label(RichText::new("Computers you connect to by address appear here.").color(MUTED));
            }
            for r in &self.client.recent {
                let controls = r.fingerprint.is_some().then(|| self.controls.is_open(&r.address));
                let sess = self.sessions.iter().rev().find(|s| !s.is_friend() && s.address == r.address);
                let (title, detail) = if r.host_name.is_empty() { (r.address.as_str(), "") } else { (r.host_name.as_str(), r.address.as_str()) };
                if let Some(a) = computer_row(ui, title, detail, sess, true, false, controls) {
                    act = Some((a, RowTarget::Direct(r.address.clone())));
                }
                if self.controls.is_open(&r.address) {
                    self.controls.show(ui, &self.client);
                }
            }
        });

        if let Some((a, target)) = act {
            self.row_action(a, target);
        }
    }

    fn row_action(&mut self, a: RowAct, target: RowTarget) {
        let session_of = |sessions: &[ViewerSession], target: &RowTarget| -> Option<u64> {
            match target {
                RowTarget::Session(id) => Some(*id),
                RowTarget::Direct(addr) => sessions.iter().rev().find(|s| !s.is_friend() && s.address == *addr).map(|s| s.id),
                RowTarget::Friend(f, m, _) => sessions
                    .iter()
                    .rev()
                    .find(|s| matches!(&s.target, Target::Friend { friend, machine, .. } if friend == f && machine == m))
                    .map(|s| s.id),
            }
        };
        let relaunch = |app: &mut Self, target: &RowTarget| match target {
            RowTarget::Direct(addr) => {
                app.address = addr.clone();
                app.launch(addr);
            }
            RowTarget::Friend(f, m, name) => app.launch_friend(f, *m, name),
            RowTarget::Session(id) => {
                if let Some(t) = app.sessions.iter().find(|s| s.id == *id).map(|s| s.target.clone()) {
                    match t {
                        Target::Direct { address, .. } => app.launch(&address),
                        // Fresh sign-in token, in case it changed since.
                        Target::Friend { friend, machine, machine_name, .. } => app.launch_friend(&friend, machine, &machine_name),
                    }
                }
            }
        };
        match a {
            RowAct::Connect => relaunch(self, &target),
            RowAct::Close => {
                if let Some(id) = session_of(&self.sessions, &target) {
                    if let Some(s) = self.sessions.iter().find(|s| s.id == id) {
                        s.close();
                    }
                }
            }
            RowAct::Remove => {
                if let Some(id) = session_of(&self.sessions, &target) {
                    self.sessions.retain(|s| s.id != id);
                }
            }
            RowAct::TrustNew => {
                if let Some(addr) =
                    session_of(&self.sessions, &target).and_then(|id| self.sessions.iter().find(|s| s.id == id)).map(|s| s.address.clone())
                {
                    self.client.forget_fingerprint(&addr);
                    self.save_client();
                }
                relaunch(self, &target);
            }
            RowAct::Controls => {
                if let RowTarget::Direct(addr) = &target {
                    self.controls.toggle(addr);
                }
            }
            RowAct::Forget => {
                if let RowTarget::Direct(addr) = &target {
                    if self.controls.is_open(addr) {
                        self.controls.close();
                    }
                    self.client.forget(addr);
                    self.save_client();
                }
            }
        }
    }

    fn launch(&mut self, address: &str) {
        self.connect_error = None;
        let pin = self.client.find(address).and_then(|r| r.fingerprint.clone());
        let target = Target::Direct { address: address.to_string(), pin };
        let s = ViewerSession::launch(self.next_session, target, &self.client.name, self.client.prefs());
        self.next_session += 1;
        self.sessions.retain(|o| o.address != address || o.status().is_open());
        self.sessions.push(s);
    }

    /// Remember hosts (and their fingerprints) once a viewer has connected.
    fn poll_sessions(&mut self) {
        let mut changed = false;
        for s in self.sessions.iter().filter(|s| !s.is_friend()) {
            if let SessionStatus::Connected { host_name, fingerprint } = s.status() {
                let known = self.client.find(&s.address);
                if known.is_none_or(|r| r.host_name != host_name || r.fingerprint.is_none()) {
                    self.client.remember(&s.address, &host_name, &fingerprint);
                    changed = true;
                }
            }
        }
        if changed {
            self.save_client();
        }
    }

    /// Save the sign-in when it changes (signed in, out, or expired).
    fn poll_account(&mut self) {
        if self.account.saved.has_changed().unwrap_or(false) {
            let saved = self.account.saved.borrow_and_update().clone();
            if saved.is_some() {
                self.id_password.clear();
            }
            self.client.account = saved;
            self.save_client();
        }
    }

    fn launch_friend(&mut self, friend: &str, machine: u64, machine_name: &str) {
        let Some(account) = self.client.account.clone() else { return };
        let target = Target::Friend { account, friend: friend.to_string(), machine, machine_name: machine_name.to_string() };
        let s = ViewerSession::launch(self.next_session, target, &self.client.name, self.client.prefs());
        self.next_session += 1;
        self.sessions.retain(|o| o.address != s.address || o.status().is_open());
        self.sessions.push(s);
    }

    // ------------------------------------------------------------ this pc tab

    /// Hosting at a glance: is it shared, how people reach it, who's watching.
    fn this_pc_tab(&mut self, ui: &mut egui::Ui, cfg: &HostConfig) {
        let sharing = self.sharing();
        let listening = matches!(sharing, Sharing::Listening(_));
        let settings_waiting = self.applied.as_ref().is_some_and(|a| *a != SharingKey::of(cfg));
        let port = match &sharing {
            Sharing::Listening(a) => a.port(),
            _ => cfg.network.port,
        };
        let fingerprint = self.service.as_ref().map(|s| s.state.fingerprint.clone());
        let upnp = self.service.as_ref().map(|s| s.upnp_status.lock().unwrap().clone()).unwrap_or(UpnpStatus::Off);
        let public = match &upnp {
            UpnpStatus::Forwarded { public, .. } if listening => Some(*public),
            _ => None,
        };
        let ip = self.lan_ip.lock().unwrap().map(|ip| ip.to_string());

        card(ui, "Sharing", |ui| {
            let ctx = ui.ctx().clone();
            let error = self.service_error.clone().or(match &sharing {
                Sharing::Failed(e) => Some(e.clone()),
                _ => None,
            });
            ui.horizontal(|ui| match (&self.busy, &sharing, &error) {
                (Some(p), _, _) => {
                    ui.add(egui::Spinner::new().size(16.0).color(MUTED));
                    ui.label(RichText::new(p.label).color(MUTED));
                }
                (None, _, Some(_)) => {
                    ui.label(RichText::new("This PC can't be shared right now.").color(BAD));
                    if t::small_button(ui, "Try again").clicked() {
                        self.start_sharing(&ctx);
                    }
                }
                (None, Sharing::Listening(_), None) => {
                    ui.label(RichText::new("Shared. You'll be asked before anyone can connect.").color(GOOD));
                }
                (None, _, None) => {
                    ui.add(egui::Spinner::new().size(16.0).color(MUTED));
                    ui.label(RichText::new("Starting...").color(MUTED));
                }
            });
            if let Some(e) = error {
                ui.colored_label(BAD, e);
            }
            if settings_waiting {
                ui.label(RichText::new("The new port applies as soon as nobody is watching.").small().color(WARN));
            }
            if listening && self.service.as_ref().is_some_and(|s| !s.state.host_monitor_ok) {
                ui.colored_label(BAD, "Your mouse can't take priority (the input monitor failed to start).");
            }
            ui.add_space(4.0);

            t::settings_grid(ui, "addresses", |ui| {
                t::setting_label(ui, "Same network").on_hover_text("Reachable from computers on the same network as this one.");
                ui.horizontal(|ui| {
                    let a = format!("{}:{port}", ip.as_deref().unwrap_or("unknown"));
                    ui.monospace(&a);
                    if ip.is_some() && t::small_button(ui, "Copy").clicked() {
                        ui.ctx().copy_text(a);
                    }
                });
                ui.end_row();
                if listening {
                    t::setting_label(ui, "Internet");
                    ui.horizontal(|ui| match &upnp {
                        UpnpStatus::Forwarded { public, carrier_nat } => {
                            ui.monospace(public.to_string());
                            if t::small_button(ui, "Copy").clicked() {
                                ui.ctx().copy_text(public.to_string());
                            }
                            if *carrier_nat {
                                ui.label(RichText::new("behind another NAT").small().color(WARN)).on_hover_text(
                                    "Your router's own address is private (often carrier-grade NAT from your ISP), so viewers on the internet probably still can't reach this PC. Friends can still connect.",
                                );
                            }
                        }
                        UpnpStatus::Searching => {
                            ui.add(egui::Spinner::new().size(12.0).color(MUTED));
                            ui.label(RichText::new("asking the router...").color(MUTED));
                        }
                        UpnpStatus::Unavailable(why) => {
                            ui.label(RichText::new("not forwarded by your router").color(MUTED)).on_hover_text(why);
                        }
                        UpnpStatus::Off => {
                            ui.label(RichText::new("router forwarding is off (Settings > Network)").color(MUTED));
                        }
                    });
                    ui.end_row();
                }
                if self.show_details {
                    if let Some(fp) = &fingerprint {
                        t::setting_label(ui, "Fingerprint").on_hover_text("Proves to viewers that they reached this PC.");
                        ui.horizontal(|ui| {
                            ui.monospace(format!("{}...{}", &fp[..11], &fp[fp.len() - 11..])).on_hover_text(fp);
                            if t::small_button(ui, "Copy").clicked() {
                                ui.ctx().copy_text(fp.clone());
                            }
                        });
                        ui.end_row();
                    }
                }
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let invite = ui
                    .add_enabled_ui(listening, |ui| t::button(ui, "Copy invite"))
                    .inner
                    .on_hover_text("This PC's addresses and fingerprint, to send to someone who wants to connect.");
                if invite.clicked() {
                    let lan = ip.clone().unwrap_or_else(|| "<this-pc-address>".into());
                    // The LAN address only works on the same network; say so, and give the internet address when known.
                    let internet = match public {
                        Some(p) => format!("internet:      {p}"),
                        None => format!("internet:      <your public IP>:{port}  (forward UDP {port} on your router to {lan}; your public IP is on the router's status page)"),
                    };
                    ui.ctx().copy_text(format!(
                        "Odin's Mirror\nsame network:  {lan}:{port}\n{internet}\nfingerprint:   {}",
                        fingerprint.clone().unwrap_or_default()
                    ));
                }
                if t::small_button(ui, if self.show_details { "Hide details" } else { "Details" }).clicked() {
                    self.show_details = !self.show_details;
                }
            });
        });
        ui.add_space(8.0);

        let Some(s) = self.service.clone() else { return };
        card(ui, "Watching now", |ui| {
            let clients: Vec<(u64, String, std::net::SocketAddr, usize, std::time::Instant, crate::host::Allowed)> = s
                .state
                .clients
                .lock()
                .unwrap()
                .iter()
                .map(|c| (c.id, c.name.clone(), c.addr, c.monitor, c.since, c.allowed()))
                .collect();
            if clients.is_empty() {
                ui.label(RichText::new("Nobody is watching.").color(MUTED));
            } else if *s.state.lock.borrow() {
                // Always one line here: it changes as soon as you touch your
                // mouse, and must not move the buttons below while you click.
                ui.label(RichText::new("You're using your mouse, so viewers' mouse input is paused.").color(WARN));
            } else {
                ui.label(RichText::new("Viewers can use the mouse and keyboard. Touch yours to take over.").color(MUTED));
            }
            let streams = s.state.streams.lock().unwrap().clone();
            for (id, name, addr, monitor, since, allowed) in clients {
                let detail = format!("monitor {} - {} - {}", monitor + 1, how_long(since.elapsed()), addr.ip());
                // Lit while the viewer may use it; click to take it away or give it back.
                let switch = |ui: &mut egui::Ui, on: bool, what: &str| {
                    t::small_toggle(ui, on, what)
                        .on_hover_text(if on {
                            format!("{name} can use the {}. Click to turn it off.", what.to_lowercase())
                        } else {
                            format!("{name} can't use the {}. Click to give it back.", what.to_lowercase())
                        })
                        .clicked()
                };
                let (row, (kick, mouse, keyboard)) = t::list_row(ui, Some(GOOD), &name, &detail, MUTED, |ui| {
                    // Right to left.
                    let kick = t::small_button(ui, "Disconnect").clicked();
                    let mouse = switch(ui, allowed.mouse, "Mouse");
                    let keyboard = switch(ui, allowed.keyboard, "Keyboard");
                    (kick, mouse, keyboard)
                });
                if mouse || keyboard {
                    s.state.allow(
                        id,
                        crate::host::Allowed {
                            keyboard: allowed.keyboard != keyboard,
                            mouse: allowed.mouse != mouse,
                        },
                    );
                }
                if let Some(st) = streams.iter().find(|st| st.monitor == monitor) {
                    row.on_hover_text(format!(
                        "{} {}x{} - {} - {} - {} watching this screen",
                        st.name, st.width, st.height, st.encoder, st.capture, st.viewers
                    ));
                }
                if kick {
                    s.state.disconnect(id);
                }
            }
        });
    }

    // ------------------------------------------------------------ friends tab

    fn friends_tab(&mut self, ui: &mut egui::Ui) {
        let st = self.account.state();
        let Some(acc) = self.client.account.clone().filter(|_| st.phase != Phase::SigningIn) else {
            self.sign_in_card(ui, &st);
            return;
        };

        card(ui, "Account", |ui| {
            t::list_row(ui, None, &acc.username, &format!("on {}", acc.server), MUTED, |ui| {
                if t::small_button(ui, "Sign out").clicked() {
                    self.account.send(AccountCmd::SignOut);
                }
                match &st.phase {
                    Phase::Online => pill(ui, "Online", GOOD),
                    Phase::Reconnecting(why) => {
                        ui.label(RichText::new("can't reach the server").small().color(WARN)).on_hover_text(why);
                        pill(ui, "Reconnecting", WARN);
                    }
                    _ => pill(ui, "Signing in", MUTED),
                }
            });
        });
        ui.add_space(8.0);

        let list = st.friends.clone();
        let mut remove = None;
        if !list.incoming.is_empty() || !list.outgoing.is_empty() {
            card(ui, "Friend requests", |ui| {
                for u in &list.incoming {
                    t::list_row(ui, Some(WARN), u, "wants to be friends", MUTED, |ui| {
                        if t::small_button(ui, "Accept").clicked() {
                            self.account.send(AccountCmd::AddFriend(u.clone()));
                        }
                        if t::small_button(ui, "Decline").clicked() {
                            remove = Some(u.clone());
                        }
                    });
                }
                for u in &list.outgoing {
                    t::list_row(ui, None, u, "hasn't accepted yet", MUTED, |ui| {
                        if t::small_button(ui, "Cancel").clicked() {
                            remove = Some(u.clone());
                        }
                    });
                }
            });
            ui.add_space(8.0);
        }

        card(ui, "Friends", |ui| {
            if list.friends.is_empty() {
                ui.label(RichText::new("No friends yet. Add someone by their username below.").color(MUTED));
            }
            // Online first, then by name.
            let mut friends: Vec<_> = list.friends.iter().collect();
            friends.sort_by_key(|f| (!f.online, f.username.clone()));
            for f in friends {
                let status = match (f.online, f.machines.as_slice()) {
                    (false, _) => "offline".to_string(),
                    (true, []) => "online, not sharing".to_string(),
                    (true, ms) => format!("sharing {}", ms.iter().map(|m| m.name.as_str()).collect::<Vec<_>>().join(", ")),
                };
                let dot = if f.online { GOOD } else { egui::Color32::from_gray(90) };
                t::list_row(ui, Some(dot), &f.username, &status, MUTED, |ui| {
                    let confirming = self.confirm_remove.as_deref() == Some(f.username.as_str());
                    if t::small_button(ui, if confirming { "Really remove?" } else { "Remove" }).clicked() {
                        if confirming {
                            remove = Some(f.username.clone());
                        } else {
                            self.confirm_remove = Some(f.username.clone());
                        }
                    }
                });
            }
            ui.add_space(4.0);
            t::subheading(ui, "Add a friend");
            ui.horizontal(|ui| {
                let edit = t::text_field(ui, &mut self.add_friend, "their username", 220.0);
                let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if (t::button(ui, "Send request").clicked() || enter) && !self.add_friend.trim().is_empty() {
                    self.account.send(AccountCmd::AddFriend(self.add_friend.trim().to_string()));
                    self.add_friend.clear();
                }
            });
            if let Some(n) = &st.notice {
                ui.colored_label(WARN, n);
            }
        });
        if let Some(u) = remove {
            self.confirm_remove = None;
            self.account.send(AccountCmd::RemoveFriend(u));
        }
    }

    // ------------------------------------------------------------ settings tab

    fn settings_tab(&mut self, ui: &mut egui::Ui, cfg: &mut HostConfig) {
        let mut page = self.settings_page;
        t::sub_tabs(
            ui,
            &mut page,
            &[
                (SettingsPage::Stream, "Stream"),
                (SettingsPage::Audio, "Audio"),
                (SettingsPage::Input, "Input"),
                (SettingsPage::Access, "Access"),
                (SettingsPage::Viewer, "Viewer"),
                (SettingsPage::Network, "Network"),
                (SettingsPage::About, "About"),
            ],
        );
        self.settings_page = page;
        ui.add_space(8.0);
        match page {
            SettingsPage::Stream => self.stream_settings(ui, cfg),
            SettingsPage::Audio => self.audio_settings(ui, cfg),
            SettingsPage::Input => card(ui, "Mouse & keyboard", |ui| {
                ui.label(RichText::new("When you use your own mouse, viewers' mouse input is paused until you stop.").small().color(MUTED));
                ui.add_space(2.0);
                t::settings_grid(ui, "input", |ui| {
                    t::setting_label(ui, "Hand back after");
                    t::slider(ui, &mut cfg.input.cooldown_ms, 100..=3000, 50.0, 200.0, |v| format!("{v} ms"));
                    ui.end_row();
                });
                t::checkbox(ui, &mut cfg.input.block_keyboard, "Also pause viewers' keyboard while I'm using my computer");
                t::checkbox(ui, &mut cfg.input.smooth_mouse, "Smooth viewers' mouse movement (adds a few ms)").on_hover_text(
                    "Replays viewers' mouse movement as evenly as they made it, instead of in the bunches an uneven internet connection delivers. Steadier aim in games, for 1 to 12 ms of extra delay (it adapts to the connection).",
                );
            }),
            SettingsPage::Viewer => card(ui, "Viewer windows", |ui| {
                ui.label(RichText::new("How viewer windows you open behave.").small().color(MUTED));
                ui.add_space(2.0);
                t::settings_grid(ui, "viewer", |ui| {
                    t::setting_label(ui, "Your name");
                    let mut name = self.client.name.clone();
                    if t::text_field(ui, &mut name, "shown to the host", 220.0).changed() {
                        self.client.name = name;
                        self.save_client();
                    }
                    ui.end_row();
                });
                let mut send_keys = !self.client.keep_system_keys;
                if t::checkbox(ui, &mut send_keys, "Send system shortcuts (Windows key, Alt+Tab...) to the computer I'm viewing")
                    .on_hover_text("When the host allows it. Ctrl+Alt+Del can't be caught: use Ctrl+Alt+End or the button in the Ctrl+Alt+O overlay.")
                    .changed()
                {
                    self.client.keep_system_keys = !send_keys;
                    self.save_client();
                }
                let mut tearing = self.client.allow_tearing;
                if t::checkbox(ui, &mut tearing, "Allow tearing (lowest latency)")
                    .on_hover_text("Show each frame the moment it arrives instead of at your screen's next refresh. Fast motion can show a seam. Also in the viewer's Ctrl+Alt+O overlay.")
                    .changed()
                {
                    self.client.allow_tearing = tearing;
                    self.save_client();
                }
                let mut smooth = self.client.smooth_video;
                if t::checkbox(ui, &mut smooth, "Smooth video (evenly spaced frames)")
                    .on_hover_text("Show frames evenly spaced instead of the moment each arrives, so an uneven internet connection doesn't make motion judder. Adds about one frame of delay. Also in the viewer's Ctrl+Alt+O overlay.")
                    .changed()
                {
                    self.client.smooth_video = smooth;
                    self.save_client();
                }
            }),
            SettingsPage::Access => self.access_settings(ui, cfg),
            SettingsPage::Network => self.network_settings(ui, cfg),
            SettingsPage::About => self.about_settings(ui),
        }
    }

    /// Devices let in without asking, each with Revoke.
    fn trusted_card(&mut self, ui: &mut egui::Ui) {
        let Some(s) = self.service.clone() else { return };
        let trust = &s.state.trust;
        card(ui, "Trusted devices", |ui| {
            ui.label(
                RichText::new("These connect, control this PC and turn it off without asking. Revoking works at once, even while they're connected.")
                    .small()
                    .color(MUTED),
            );
            if let Some(p) = trust.problem() {
                ui.label(RichText::new(p).color(BAD));
            }
            ui.add_space(2.0);
            let list = trust.list();
            if list.is_empty() {
                ui.label(RichText::new("None. When a device asks to connect or pair, choose Always trust.").color(MUTED));
            }
            let ago = |t: u64| {
                let secs = crate::host::trust::now().saturating_sub(t);
                match secs / 86_400 {
                    0 if secs < 60 => "just now".to_string(),
                    0 => format!("{} ago", how_long(Duration::from_secs(secs))),
                    1 => "yesterday".to_string(),
                    d => format!("{d} days ago"),
                }
            };
            for d in list {
                let detail = match d.last_seen {
                    Some(seen) => format!("last here {}", ago(seen)),
                    None => format!("trusted {}, not used yet", ago(d.added)),
                };
                let (row, revoke) = t::list_row(ui, None, &d.name, &detail, MUTED, |ui| t::small_button(ui, "Revoke").clicked());
                row.on_hover_text(format!("Trusted {}\nKey {}", ago(d.added), d.fingerprint));
                if revoke {
                    trust.revoke(&d.fingerprint);
                }
            }
        });
    }

    /// What viewers may reach beyond ordinary windows, and the system helper
    /// that the deeper levels need.
    fn access_settings(&mut self, ui: &mut egui::Ui, cfg: &mut HostConfig) {
        card(ui, "Access", |ui| {
            ui.label(RichText::new("What people you let in can do beyond ordinary windows.").small().color(MUTED));
            ui.add_space(2.0);
            let a = &mut cfg.access;
            t::checkbox(ui, &mut a.everything, "Everything (no restrictions)");
            ui.add_space(2.0);
            ui.add_enabled_ui(!a.everything, |ui| {
                ui.indent("access-items", |ui| {
                    // With "Everything" on, show what's in effect (all of it).
                    let mut shown = a.effective();
                    let items = if a.everything { &mut shown } else { &mut *a };
                    t::checkbox(ui, &mut items.system_keys, "System shortcuts: Windows key, Alt+Tab, Ctrl+Esc, Alt+F4");
                    t::checkbox(ui, &mut items.admin_windows, "Programs running as administrator (Task Manager, installers...)");
                    t::checkbox(ui, &mut items.secure_desktop, "UAC prompts and the lock screen");
                    t::checkbox(ui, &mut items.ctrl_alt_del, "Ctrl+Alt+Del");
                });
            });
        });
        ui.add_space(8.0);
        self.trusted_card(ui);
        ui.add_space(8.0);
        self.helper_card(ui, &cfg.access.effective());
        ui.add_space(8.0);
        self.clipboard_card(ui, cfg);
        ui.add_space(8.0);
        self.border_card(ui, cfg);
    }

    /// Copy and paste between this PC and viewers (files included).
    fn clipboard_card(&mut self, ui: &mut egui::Ui, cfg: &mut HostConfig) {
        use crate::host::config::ClipboardMode as M;
        card(ui, "Clipboard", |ui| {
            let c = &mut cfg.clipboard;
            t::settings_grid(ui, "clipboard", |ui| {
                t::setting_label(ui, "Share");
                let modes = [(M::Both, "Both ways"), (M::ToViewers, "This PC to viewers"), (M::FromViewers, "Viewers to this PC"), (M::Off, "Off")];
                t::dropdown(ui, "clipboard-mode", &mut c.mode, &modes, 230.0);
                ui.end_row();
            });
            ui.add_space(2.0);
            ui.add_enabled_ui(c.mode != M::Off, |ui| t::checkbox(ui, &mut c.files, "Include copied files"));
            ui.label(
                RichText::new("Copy on one computer, paste on the other. Files are sent when they're pasted, with Windows' own progress window.")
                    .small()
                    .color(MUTED),
            );
        });
    }

    /// The sharing border: a frame around screens people are watching.
    fn border_card(&mut self, ui: &mut egui::Ui, cfg: &mut HostConfig) {
        const SWATCHES: [(&str, &str); 8] = [
            ("#e5484d", "Red"),
            ("#f76b15", "Orange"),
            ("#ffc53d", "Yellow"),
            ("#30a46c", "Green"),
            ("#0090ff", "Blue"),
            ("#8e4ec6", "Purple"),
            ("#e93d82", "Pink"),
            ("#ffffff", "White"),
        ];
        card(ui, "Sharing border", |ui| {
            let b = &mut cfg.border;
            t::checkbox(ui, &mut b.enabled, "Show a border around screens people are watching");
            ui.label(
                RichText::new("Only while someone is watching that screen. Viewers don't see it. May not show over exclusive-fullscreen games.")
                    .small()
                    .color(MUTED),
            );
            ui.add_space(4.0);
            ui.add_enabled_ui(b.enabled, |ui| {
                t::settings_grid(ui, "border", |ui| {
                    t::setting_label(ui, "Colour");
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let current = b.rgb();
                        for (hex, name) in SWATCHES {
                            let rgb = crate::host::config::parse_hex(hex).unwrap_or([0, 0, 0]);
                            if t::swatch(ui, rgb, rgb == current, name).clicked() {
                                b.color = hex.to_string();
                            }
                        }
                    });
                    ui.end_row();
                    t::setting_label(ui, "Custom");
                    ui.horizontal(|ui| {
                        let mut hex = b.color.clone();
                        if t::text_field(ui, &mut hex, "#rrggbb", 80.0).changed() {
                            b.color = hex.trim().to_string();
                        }
                        if crate::host::config::parse_hex(&b.color).is_none() {
                            ui.label(RichText::new("use #rrggbb").small().color(WARN));
                        }
                    });
                    ui.end_row();
                    t::setting_label(ui, "Thickness");
                    t::slider(ui, &mut b.thickness, 1..=crate::host::config::BorderConfig::MAX_THICKNESS, 1.0, 200.0, |v| format!("{v} px"));
                    ui.end_row();
                    t::setting_label(ui, "Opacity");
                    t::slider(ui, &mut b.opacity, 10..=100, 5.0, 200.0, |v| format!("{v}%"));
                    ui.end_row();
                    t::setting_label(ui, "Preview");
                    t::border_preview(ui, b.rgb(), b.thickness, b.opacity);
                    ui.end_row();
                });
            });
        });
    }

    fn helper_card(&mut self, ui: &mut egui::Ui, access: &crate::host::config::AccessConfig) {
        use crate::helper::HelperStatus;
        // Finished installing / removing?
        if let Some(rx) = &self.helper_job {
            if let Ok(r) = rx.try_recv() {
                self.helper_error = r.err();
                self.helper_job = None;
                self.helper.0 = std::time::Instant::now() - Duration::from_secs(60);
            }
        }
        if self.helper.0.elapsed() > Duration::from_secs(3) {
            self.helper = (std::time::Instant::now(), crate::helper::status());
        }
        let needed = access.admin_windows || access.secure_desktop || access.ctrl_alt_del;
        let mut job = None;
        card(ui, "System helper", |ui| {
            ui.label(
                RichText::new("Admin windows, UAC prompts, the lock screen and Ctrl+Alt+Del need a small helper that runs as SYSTEM. Installing it asks for administrator permission once.")
                    .small()
                    .color(MUTED),
            );
            ui.add_space(2.0);
            if !crate::helper::supported() {
                ui.label(RichText::new("Only available on Windows.").color(MUTED));
                return;
            }
            let busy = self.helper_job.is_some();
            let (dot, detail, color) = match &self.helper.1 {
                _ if busy => (Some(WARN), "waiting for administrator permission...".to_string(), WARN),
                HelperStatus::Running => (Some(GOOD), "installed and running".to_string(), GOOD),
                HelperStatus::Stopped => (Some(WARN), "installed but not running".to_string(), WARN),
                HelperStatus::OtherBuild => (Some(WARN), "out of date: reinstall to update it".to_string(), WARN),
                HelperStatus::NotInstalled if needed => (Some(WARN), "not installed: the options above that need it won't work".to_string(), WARN),
                HelperStatus::NotInstalled => (None, "not installed".to_string(), MUTED),
                HelperStatus::Unknown(e) => (Some(BAD), e.clone(), BAD),
            };
            t::list_row(ui, dot, "Helper", &detail, color, |ui| {
                if busy {
                    ui.add(egui::Spinner::new().size(14.0).color(MUTED));
                    return;
                }
                match self.helper.1 {
                    HelperStatus::NotInstalled => {
                        if t::small_button(ui, "Install").clicked() {
                            job = Some(true);
                        }
                    }
                    _ => {
                        if t::small_button(ui, "Remove").clicked() {
                            job = Some(false);
                        }
                        if self.helper.1 != HelperStatus::Running && t::small_button(ui, "Reinstall").clicked() {
                            job = Some(true);
                        }
                    }
                }
            });
            if let Some(e) = &self.helper_error {
                ui.colored_label(BAD, e);
            }
        });
        if let Some(install) = job {
            self.start_helper_job(ui.ctx(), install);
        }
    }

    /// Install (or remove) the system helper in the background; Windows asks
    /// for administrator permission.
    fn start_helper_job(&mut self, ctx: &egui::Context, install: bool) {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(crate::helper::install_elevated(install).map_err(|e| format!("{e:#}")));
            ctx.request_repaint();
        });
        self.helper_job = Some(rx);
        self.helper_error = None;
    }

    fn stream_settings(&mut self, ui: &mut egui::Ui, cfg: &mut HostConfig) {
        card(ui, "Stream", |ui| {
            let v = &mut cfg.video;
            t::settings_grid(ui, "video", |ui| {
                t::setting_label(ui, "Frame rate");
                t::slider(ui, &mut v.fps, 30..=240, 10.0, 200.0, |f| format!("{f} fps"));
                ui.end_row();
                t::setting_label(ui, "Bitrate");
                let mut mbps = v.bitrate_kbps / 1000;
                if t::slider(ui, &mut mbps, 5..=150, 5.0, 200.0, |m| format!("{m} Mbit/s")).changed() {
                    v.bitrate_kbps = mbps * 1000;
                }
                ui.end_row();
                t::setting_label(ui, "Codec");
                ui.horizontal(|ui| {
                    for (id, label) in [("h264", "H.264"), ("h265", "HEVC"), ("av1", "AV1")] {
                        let mut c = v.codec.clone();
                        if t::radio_value(ui, &mut c, id.to_string(), label).changed() {
                            v.codec = c;
                        }
                        ui.add_space(6.0);
                    }
                });
                ui.end_row();
                t::setting_label(ui, "Encoder");
                let encoders: Vec<(String, &str)> = ["auto", "nvenc", "amf", "qsv", "vaapi", "videotoolbox", "software"]
                    .into_iter()
                    .map(|id| (id.to_string(), encoder_label(id)))
                    .collect();
                t::dropdown(ui, "encoder", &mut v.encoder, &encoders, 230.0);
                ui.end_row();
            });
            ui.label(
                RichText::new("Changes apply straight away, even while people watch. Anything but bitrate pauses the picture briefly.")
                    .small()
                    .color(MUTED),
            );
        });
    }

    /// One list of apps, each streamed or private, plus what new apps get.
    fn audio_settings(&mut self, ui: &mut egui::Ui, cfg: &mut HostConfig) {
        let service = self.service.clone();
        card(ui, "Audio", |ui| {
            if let Some(why) = service.as_ref().and_then(|s| s.state.audio_unavailable.clone()) {
                ui.colored_label(WARN, format!("Audio capture unavailable: {why}"));
                return;
            }
            t::checkbox(ui, &mut cfg.audio.enabled, "Stream this computer's audio to viewers");
            ui.add_enabled_ui(cfg.audio.enabled, |ui| {
                ui.add_space(2.0);
                let f = &mut cfg.audio.filter;
                t::settings_grid(ui, "audio", |ui| {
                    t::setting_label(ui, "Quality");
                    t::slider(ui, &mut cfg.audio.bitrate_kbps, 64..=320, 32.0, 200.0, |v| format!("{v} kbit/s"))
                        .on_hover_text("Opus bitrate. 128 is transparent for most content; raise it for music.");
                    ui.end_row();
                    t::setting_label(ui, "New apps are");
                    ui.horizontal(|ui| {
                        t::radio_value(ui, &mut f.mode, FilterMode::Exclude, "Streamed");
                        ui.add_space(12.0);
                        t::radio_value(ui, &mut f.mode, FilterMode::Include, "Private");
                    });
                    ui.end_row();
                });
                ui.label(
                    RichText::new(match f.mode {
                        FilterMode::Exclude => "Apps are streamed unless you make them private below (e.g. voice chat, so callers don't hear themselves).",
                        FilterMode::Include => "Apps stay private unless you choose to stream them below.",
                    })
                    .small()
                    .color(MUTED),
                );
                ui.add_space(6.0);
                t::subheading(ui, "Apps");

                // Apps making sound now, then listed apps that aren't running.
                let running: Vec<om_audio::AudioApp> = service.as_ref().map(|s| s.state.audio.apps.lock().unwrap().clone()).unwrap_or_default();
                let mut seen = HashSet::new();
                let mut rows: Vec<(String, &str)> = Vec::new();
                for a in &running {
                    if seen.insert(om_audio::filter::normalise(&a.name)) {
                        rows.push((a.name.clone(), if a.playing { "playing" } else { "" }));
                    }
                }
                for a in &f.apps {
                    if seen.insert(om_audio::filter::normalise(a)) {
                        rows.push((a.clone(), "not running"));
                    }
                }
                if rows.is_empty() {
                    ui.label(RichText::new("No apps are using audio right now.").color(MUTED));
                }
                let default_streamed = f.mode == FilterMode::Exclude;
                for (name, detail) in rows {
                    let listed = f.contains(&name);
                    let streamed = default_streamed != listed;
                    let color = if detail == "playing" { ACCENT } else { MUTED };
                    let (_, want) = t::list_row(ui, None, &name, detail, color, |ui| {
                        let private = t::small_toggle(ui, !streamed, "Private").clicked();
                        let stream = t::small_toggle(ui, streamed, "Streamed").clicked();
                        if private {
                            Some(false)
                        } else if stream {
                            Some(true)
                        } else {
                            None
                        }
                    });
                    if let Some(want) = want.filter(|w| *w != streamed) {
                        if default_streamed != want {
                            f.add(&name);
                        } else {
                            f.remove(&name);
                        }
                    }
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let edit = t::text_field(ui, &mut self.new_app, "an app that isn't running, e.g. Discord.exe", 260.0);
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let label = if default_streamed { "Keep private" } else { "Stream it" };
                    if (t::button(ui, label).clicked() || enter) && !self.new_app.trim().is_empty() {
                        f.add(&self.new_app);
                        self.new_app.clear();
                    }
                });
                if let Some(s) = &service {
                    ui.label(RichText::new(s.state.audio.status.lock().unwrap().clone()).small().color(MUTED));
                }
            });
        });
    }

    /// "Update available" above every tab while there's one, the download's
    /// progress, and a nudge to update the system helper after an update.
    fn update_card(&mut self, ui: &mut egui::Ui) {
        use crate::update::State;
        let state = self.updater.state();
        let current = crate::update::current_version();
        match state {
            State::Available(r) if self.updater.dismissed.as_ref() != Some(&r.version) => {
                let mut go = false;
                card(ui, "Update available", |ui| {
                    ui.label(format!("Odin's Mirror {} is ready to install. You have {current}.", r.version));
                    ui.label(RichText::new("It restarts when it's done; anyone watching will need to reconnect.").small().color(MUTED));
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        go = t::button(ui, "Update and restart").clicked();
                        if t::button(ui, "What's new").clicked() {
                            ui.ctx().open_url(egui::OpenUrl::new_tab(&r.page));
                        }
                        if t::button(ui, "Later").clicked() {
                            self.updater.dismissed = Some(r.version.clone());
                        }
                    });
                });
                if go {
                    self.updater.install(r);
                }
                ui.add_space(8.0);
            }
            State::Downloading(r) => {
                let done = self.updater.progress.load(Ordering::Relaxed) as f32 / 1000.0;
                card(ui, "Updating", |ui| {
                    ui.label(format!("Downloading Odin's Mirror {}...", r.version));
                    t::progress(ui, done, ui.available_width());
                });
                ui.add_space(8.0);
            }
            State::Restart => {
                card(ui, "Updating", |ui| {
                    ui.label("Restarting...");
                });
                self.quitting = true;
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                ui.add_space(8.0);
            }
            _ => {}
        }
        // After an update the system helper is still the old build.
        if crate::setup::is_installed_copy() && self.helper.1 == crate::helper::HelperStatus::OtherBuild && self.helper_job.is_none() {
            let mut job = false;
            card(ui, "Update the system helper", |ui| {
                ui.label("The system helper is from an older version. Update it to keep admin windows, UAC prompts and Ctrl+Alt+Del working.");
                ui.add_space(4.0);
                job = t::button(ui, "Update helper").on_hover_text("Asks for administrator permission").clicked();
            });
            if job {
                self.start_helper_job(ui.ctx(), true);
            }
            ui.add_space(8.0);
        }
        if self.helper.0.elapsed() > Duration::from_secs(10) {
            self.helper = (std::time::Instant::now(), crate::helper::status());
        }
    }

    /// Version, updates, and installing or removing the app.
    fn about_settings(&mut self, ui: &mut egui::Ui) {
        use crate::update::State;
        card(ui, "Odin's Mirror", |ui| {
            t::settings_grid(ui, "about", |ui| {
                t::setting_label(ui, "Version");
                ui.label(om_proto::APP_VERSION);
                ui.end_row();
                t::setting_label(ui, "Source");
                if ui.link(format!("github.com/{}", crate::update::REPO)).clicked() {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(format!("https://github.com/{}", crate::update::REPO)));
                }
                ui.end_row();
            });
        });
        ui.add_space(8.0);
        if self.tray.is_some() {
            card(ui, "Closing the window", |ui| {
                let mut tray = !self.client.no_tray;
                if t::checkbox(ui, &mut tray, "Keep running in the notification area").changed() {
                    self.client.no_tray = !tray;
                    self.save_client();
                }
                ui.label(
                    RichText::new(if tray {
                        "Closing the window keeps this PC shared. Click the tray icon to open it again, or right-click it and choose Quit."
                    } else {
                        "Closing the window quits Odin's Mirror and stops sharing."
                    })
                    .small()
                    .color(MUTED),
                );
            });
            ui.add_space(8.0);
        }
        let installed = crate::setup::is_installed_copy();
        card(ui, "Updates", |ui| {
            let mut auto = !self.client.no_update_check;
            if t::checkbox(ui, &mut auto, "Check for updates automatically").changed() {
                self.client.no_update_check = !auto;
                self.save_client();
            }
            ui.add_space(2.0);
            let (text, color) = match self.updater.state() {
                State::Idle => (String::new(), MUTED),
                State::Checking => ("Checking...".into(), MUTED),
                State::UpToDate => ("You have the latest version.".into(), GOOD),
                State::Available(r) => (format!("Version {} is available.", r.version), WARN),
                State::Downloading(r) => (format!("Downloading {}...", r.version), MUTED),
                State::Restart => ("Restarting...".into(), MUTED),
                State::Failed(e) => (e, BAD),
            };
            ui.horizontal(|ui| {
                let busy = matches!(self.updater.state(), State::Checking | State::Downloading(_) | State::Restart);
                if ui.add_enabled_ui(!busy, |ui| t::button(ui, "Check now")).inner.clicked() {
                    self.updater.dismissed = None;
                    self.updater.check_now();
                }
                if !text.is_empty() {
                    ui.label(RichText::new(text).color(color));
                }
            });
            if !installed {
                ui.label(RichText::new("This copy isn't installed, so it doesn't update itself.").small().color(MUTED));
            }
        });
        ui.add_space(8.0);
        card(ui, "Installation", |ui| {
            let me = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
            if installed {
                ui.label(RichText::new(format!("Installed in {}", crate::setup::install_dir().display())).small().color(MUTED));
                ui.add_space(4.0);
                if t::button(ui, "Uninstall...").clicked() {
                    let _ = std::process::Command::new(&me).arg("uninstall").spawn();
                }
            } else {
                ui.label(RichText::new(format!("Running from {me}")).small().color(MUTED));
                ui.add_space(4.0);
                if t::button(ui, "Install...").on_hover_text("Installs this copy for your user, with shortcuts and automatic updates").clicked() {
                    let _ = std::process::Command::new(&me).arg("install").spawn();
                }
            }
        });
    }

    fn network_settings(&mut self, ui: &mut egui::Ui, cfg: &mut HostConfig) {
        let settings_waiting = self.applied.as_ref().is_some_and(|a| *a != SharingKey::of(cfg));
        let fingerprint = self.service.as_ref().map(|s| s.state.fingerprint.clone());
        card(ui, "Network", |ui| {
            t::settings_grid(ui, "network", |ui| {
                t::setting_label(ui, "Port").on_hover_text("UDP port viewers connect to.");
                let port = ui.add(egui::DragValue::new(&mut cfg.network.port).range(1024..=65535));
                crate::automation::record(ui, "number", "", &cfg.network.port.to_string(), port.rect);
                ui.end_row();
                if let Some(fp) = &fingerprint {
                    t::setting_label(ui, "Fingerprint").on_hover_text("Proves to viewers that they reached this PC.");
                    ui.horizontal(|ui| {
                        ui.monospace(format!("{}...{}", &fp[..11], &fp[fp.len() - 11..])).on_hover_text(fp);
                        if t::small_button(ui, "Copy").clicked() {
                            ui.ctx().copy_text(fp.clone());
                        }
                    });
                    ui.end_row();
                }
            });
            t::checkbox(ui, &mut cfg.network.upnp, "Forward the port on my router automatically (UPnP)")
                .on_hover_text("Lets viewers outside your home network connect by address. Friends can connect without it.");
            if settings_waiting {
                ui.label(RichText::new("The new port applies as soon as nobody is watching.").small().color(WARN));
            }
        });
    }

    fn sign_in_card(&mut self, ui: &mut egui::Ui, st: &crate::account::AccountState) {
        let busy = st.phase == Phase::SigningIn;
        let mut action = None;
        card(ui, "Sign in", |ui| {
            ui.label(
                RichText::new("Optional. Sign in to see your friends and connect to their computers without addresses.")
                    .small()
                    .color(MUTED),
            );
            ui.add_space(4.0);
            t::settings_grid(ui, "signin", |ui| {
                t::setting_label(ui, "Server");
                t::text_field(ui, &mut self.id_server, "e.g. id.example.com", 260.0);
                ui.end_row();
                t::setting_label(ui, "Username");
                t::text_field(ui, &mut self.id_username, "letters, digits, . - _", 260.0);
                ui.end_row();
                t::setting_label(ui, "Password");
                let p = t::password_field(ui, &mut self.id_password, "at least 8 characters", 260.0);
                if p.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    action = Some(false);
                }
                ui.end_row();
            });
            ui.add_space(4.0);
            let ready = !busy && !self.id_server.trim().is_empty() && !self.id_username.trim().is_empty() && !self.id_password.is_empty();
            ui.horizontal(|ui| {
                if ui.add_enabled_ui(ready, |ui| t::button(ui, "Sign in")).inner.clicked() {
                    action = Some(false);
                }
                if ui.add_enabled_ui(ready, |ui| t::button(ui, "Create account")).inner.clicked() {
                    action = Some(true);
                }
                if busy {
                    ui.add(egui::Spinner::new().size(16.0).color(MUTED));
                    ui.label(RichText::new("Contacting the server...").color(MUTED));
                }
            });
            if let Some(n) = &st.notice {
                ui.colored_label(BAD, n);
            }
        });
        if let Some(register) = action.filter(|_| !busy && !self.id_password.is_empty()) {
            self.account.send(AccountCmd::SignIn {
                server: self.id_server.trim().to_string(),
                username: self.id_username.trim().to_string(),
                password: self.id_password.clone(),
                register,
            });
        }
    }

    fn save_client(&self) {
        let _ = self.client_saver.send(self.client.clone());
    }
}

/// What a click on a computer row asks for.
#[derive(Clone, Copy)]
enum RowAct {
    Connect,
    /// Cancel a connection attempt, or disconnect.
    Close,
    /// Drop a finished viewer window from the list.
    Remove,
    TrustNew,
    /// Show or hide its controls.
    Controls,
    /// Forget a recent address.
    Forget,
}

/// Which computer a row is about.
enum RowTarget {
    Session(u64),
    Direct(String),
    Friend(String, u64, String),
}

/// A computer in the Computers list, with its viewer window's state (if one
/// is open) and the buttons that fit it. `controls`: whether they show, if it
/// has any.
fn computer_row(
    ui: &mut egui::Ui,
    title: &str,
    detail: &str,
    sess: Option<&ViewerSession>,
    forget: bool,
    removable: bool,
    controls: Option<bool>,
) -> Option<RowAct> {
    let status = sess.map(|s| s.status());
    let mismatch = matches!(&status, Some(SessionStatus::Closed(r)) if launcher::is_fingerprint_mismatch(r));
    let (dot, state, color): (Option<egui::Color32>, String, egui::Color32) = match &status {
        None => (None, String::new(), MUTED),
        Some(SessionStatus::Connecting) => (Some(WARN), "connecting...".into(), MUTED),
        Some(SessionStatus::Waiting(code)) => (Some(WARN), format!("waiting for them to let you in, code {code}"), WARN),
        Some(SessionStatus::Connected { .. }) => (Some(GOOD), "connected".into(), GOOD),
        Some(SessionStatus::Closed(_)) if mismatch => (Some(BAD), "identity changed".into(), BAD),
        Some(SessionStatus::Closed(reason)) => {
            let reason = reason.trim_start_matches("host closed: ").trim_start_matches("host refused: ");
            let short: String = reason.chars().take(30).collect();
            let short = if short.len() < reason.len() { format!("{}...", short.trim_end()) } else { short };
            (Some(egui::Color32::from_gray(90)), short, MUTED)
        }
    };
    let text = match (detail.is_empty(), state.is_empty()) {
        (_, true) => detail.to_string(),
        (true, false) => state,
        (false, false) => format!("{detail} - {state}"),
    };
    let (row, act) = t::list_row(ui, dot, title, &text, color, |ui| {
        let mut act = None;
        match &status {
            None => {
                if t::small_button(ui, "Connect").on_hover_text("They'll be asked to let you in.").clicked() {
                    act = Some(RowAct::Connect);
                }
            }
            Some(SessionStatus::Connecting | SessionStatus::Waiting(_)) => {
                if t::small_button(ui, "Cancel").clicked() {
                    act = Some(RowAct::Close);
                }
            }
            Some(SessionStatus::Connected { .. }) => {
                if t::small_button(ui, "Disconnect").clicked() {
                    act = Some(RowAct::Close);
                }
            }
            Some(SessionStatus::Closed(_)) => {
                if mismatch {
                    if t::small_button(ui, "Trust new identity")
                        .on_hover_text("Only if you know this computer was reinstalled or its keys were reset.")
                        .clicked()
                    {
                        act = Some(RowAct::TrustNew);
                    }
                } else if t::small_button(ui, "Connect").clicked() {
                    act = Some(RowAct::Connect);
                }
                if removable && t::small_button(ui, "Remove").clicked() {
                    act = Some(RowAct::Remove);
                }
            }
        }
        let open = status.as_ref().is_some_and(|s| s.is_open());
        if forget && !open && t::small_button(ui, "Forget").clicked() {
            act = Some(RowAct::Forget);
        }
        if let Some(on) = controls {
            if t::small_toggle(ui, on, "Controls").on_hover_text("Sleep, turn off, displays and more, without opening its screen.").clicked() {
                act = Some(RowAct::Controls);
            }
        }
        act
    });
    if let Some(SessionStatus::Closed(reason)) = &status {
        row.on_hover_text(reason);
    }
    act
}

/// "just now", "12 min", "2 h 5 min".
fn how_long(d: Duration) -> String {
    let m = d.as_secs() / 60;
    match m {
        0 => "just now".into(),
        1..=59 => format!("{m} min"),
        _ => format!("{} h {} min", m / 60, m % 60),
    }
}

fn encoder_label(id: &str) -> &'static str {
    match id {
        "auto" => "Automatic (best available)",
        "nvenc" => "NVIDIA NVENC",
        "amf" => "AMD AMF",
        "qsv" => "Intel Quick Sync",
        "vaapi" => "VA-API (Linux)",
        "videotoolbox" => "VideoToolbox (macOS)",
        "software" => "Software (CPU)",
        _ => "Unknown",
    }
}

struct Pending {
    label: &'static str,
    rx: mpsc::Receiver<Done>,
}

enum Done {
    Started(Option<Arc<HostService>>, Option<String>, SharingKey),
}

/// The settings that need sharing restarted to take effect (video settings
/// apply live, see the host).
#[derive(Clone, PartialEq)]
struct SharingKey(NetworkConfig);

impl SharingKey {
    fn of(cfg: &HostConfig) -> Self {
        Self(cfg.network.clone())
    }
}

/// A background writer: send it values, it saves the latest one (bursts from
/// e.g. dragging a slider collapse into a single write).
fn saver<T: Send + 'static>(save: impl Fn(&T) -> Result<()> + Send + 'static) -> mpsc::Sender<T> {
    let (tx, rx) = mpsc::channel::<T>();
    std::thread::Builder::new()
        .name("om-settings-writer".into())
        .spawn(move || {
            while let Ok(mut v) = rx.recv() {
                std::thread::sleep(Duration::from_millis(150));
                while let Ok(newer) = rx.try_recv() {
                    v = newer;
                }
                if let Err(e) = save(&v) {
                    tracing::warn!("save settings: {e:#}");
                }
            }
        })
        .expect("spawn thread");
    tx
}

/// Keep this PC's LAN address up to date without touching the network in a frame.
fn lan_ip_watcher() -> Arc<Mutex<Option<IpAddr>>> {
    let ip = Arc::new(Mutex::new(crate::host::local_ip()));
    let w = ip.clone();
    std::thread::Builder::new()
        .name("om-lan-ip".into())
        .spawn(move || loop {
            std::thread::sleep(Duration::from_secs(10));
            *w.lock().unwrap() = crate::host::local_ip();
        })
        .expect("spawn thread");
    ip
}
