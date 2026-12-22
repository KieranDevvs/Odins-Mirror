//! This phone, shared: its card on top of the list, whoever asks to be let in,
//! and its settings. The same things, in the same words, as This PC in the
//! desktop app.

use std::time::{Duration, Instant};

use egui::{Color32, RichText, Ui};
use om_audio::FilterMode;
use om_friends::presence::PresenceStatus;
use om_friends::upnp::UpnpStatus;
use om_host::door::{ApprovalRequest, APPROVAL_TIMEOUT};
use om_host::input::Allowed;
use om_ui::menu::{self, Item, Menu};
use om_ui::modal::{over, Question, THINK};
use om_ui::{self as t, card, list_item, pill, ListItem, BAD, GOOD, MUTED, TEXT, WARN};

use crate::clip;
use crate::host::{Host, Sharing};
use crate::phone::{self, Do};

/// Where someone is in letting viewers control the phone. Android turns apps
/// from outside a store away at first, and tells no app that it did, so
/// they're asked.
#[derive(Clone, Copy, PartialEq)]
pub enum Guide {
    TurnOn,
    /// They've been to Android's settings, and it's still off.
    StillOff,
    /// Android said that access was denied.
    Denied,
    /// They've been to App info to allow it.
    Allowed,
}

/// What the share screens remember between frames.
#[derive(Default)]
pub struct Share {
    /// Whoever is asking: which one, since when it's been on screen, whether
    /// the question about trusting it is, and why that failed.
    asked: Option<(u64, Instant, bool, String)>,
    /// The apps whose sound can be shared, once they've been looked up.
    apps: Vec<(String, String)>,
    /// How to let viewers control the phone, if that's on screen.
    pub guide: Option<Guide>,
}

fn note(ui: &mut Ui, text: &str, color: Color32) {
    ui.add(egui::Label::new(RichText::new(text).color(color)).wrap());
}

fn how_long(d: Duration) -> String {
    match d.as_secs() / 60 {
        0 => "just now".into(),
        m @ 1..=59 => format!("{m} min"),
        m => format!("{} h {} min", m / 60, m % 60),
    }
}

fn wide(ui: &mut Ui, text: &str, color: Option<Color32>) -> bool {
    let w = ui.available_width();
    t::touch_button(ui, text, w, false, color).clicked()
}

/// The card on top of the list. Returns a device to stop trusting, once asked.
pub fn this_phone(ui: &mut Ui, host: &Host, name: &str, guide: &mut Option<Guide>) -> Option<(Question, String)> {
    let sharing = host.sharing();
    let address = match &sharing {
        Sharing::On(port) => om_host::local_ip().map(|ip| format!("{ip}:{port}")),
        _ => None,
    };
    let control = *phone::control().borrow();
    let watchers: Vec<_> = host.door.clients.lock().unwrap().iter().map(|c| (c.id, c.name.clone(), c.since, c.allowed())).collect();
    let mut revoke = None;
    card(ui, "This phone", |ui| {
        let (state, color) = match &sharing {
            Sharing::Off => ("Not shared", MUTED),
            Sharing::Starting => ("Starting", MUTED),
            Sharing::On(_) => ("Shared", GOOD),
            Sharing::Failed(_) => ("Sharing failed", BAD),
        };
        let detail = match (&sharing, &address) {
            (Sharing::On(_), None) => "No network",
            (Sharing::On(_), Some(a)) => a.as_str(),
            _ => "Let others see and control it",
        };
        let (row, ()) = list_item(ui, "this-phone", ListItem { title: name, detail, detail_color: MUTED, child: false }, |ui| pill(ui, state, color));
        if row.clicked() {
            if let Some(p) = row.interact_pointer_pos() {
                menu::open(ui.ctx(), row.id, p);
            }
        }
        menu::context(&row, |m| revoke = phone_menu(m, host, address.as_deref(), control, guide));

        for (id, name, since, allowed) in &watchers {
            let limits = match (allowed.keyboard, allowed.mouse) {
                (true, true) => "",
                (true, false) => ", no mouse",
                (false, true) => ", no keyboard",
                (false, false) => ", view only",
            };
            let detail = format!("{}{limits}", how_long(since.elapsed()));
            let (row, ()) = list_item(ui, ("watcher", id), ListItem { title: name, detail: &detail, detail_color: MUTED, child: true }, |ui| {
                pill(ui, "Watching", GOOD);
            });
            if row.clicked() {
                if let Some(p) = row.interact_pointer_pos() {
                    menu::open(ui.ctx(), row.id, p);
                }
            }
            menu::context(&row, |m| {
                let mut now: Allowed = *allowed;
                if m.check("Keyboard", &mut now.keyboard) | m.check("Mouse", &mut now.mouse) {
                    host.door.allow(*id, now);
                }
                m.separator();
                if m.item(Item::new("Disconnect").bad()) {
                    host.door.disconnect(*id);
                }
            });
        }
        if let Sharing::Failed(why) = &sharing {
            note(ui, why, BAD);
        }
        ui.add_space(4.0);
        match &sharing {
            Sharing::On(_) => {
                if !control {
                    note(ui, "Viewers can only watch. To let them touch and type too:", WARN);
                    if wide(ui, "Let viewers control it", None) {
                        *guide = Some(Guide::TurnOn);
                    }
                    ui.add_space(4.0);
                } else if *host.locked.borrow() && !watchers.is_empty() {
                    note(ui, "You're using the phone, so viewers' touches are paused.", WARN);
                }
                if wide(ui, "Stop sharing", Some(BAD)) {
                    host.stop();
                }
            }
            Sharing::Starting => note(ui, "Android is asking whether to share the screen...", MUTED),
            Sharing::Off | Sharing::Failed(_) => {
                if wide(ui, "Share this phone", Some(GOOD)) {
                    host.start();
                }
            }
        }
    });
    revoke
}

fn phone_menu(m: &mut Menu, host: &Host, address: Option<&str>, control: bool, guide: &mut Option<Guide>) -> Option<(Question, String)> {
    let mut revoke = None;
    let on = address.is_some();
    if !on {
        m.note("Shared only while you want it to be: Android asks you each time.", MUTED);
    }
    let upnp = host.upnp.lock().unwrap().clone();
    let public = match &upnp {
        UpnpStatus::Forwarded { public, .. } if on => Some(*public),
        _ => None,
    };
    if m.item(Item::new("Copy address").enabled(on)) {
        m.ctx().copy_text(address.unwrap_or_default().to_string());
    }
    if let Some(p) = public {
        if m.item("Copy internet address") {
            m.ctx().copy_text(p.to_string());
        }
    }
    if m.item(Item::new("Copy invite").enabled(on)) {
        let internet = public.map(|p| format!("internet:      {p}\n")).unwrap_or_default();
        m.ctx().copy_text(format!("Odin's Mirror\nsame network:  {}\n{internet}fingerprint:   {}", address.unwrap_or_default(), host.fingerprint));
    }
    m.submenu("Sharing details", |m| {
        details(m, host, address, &upnp);
    });
    m.separator();
    m.submenu("Trusted devices", |m| {
        if let Some(p) = host.door.trust.problem() {
            m.note(&p, BAD);
        }
        let list = host.door.trust.list();
        if list.is_empty() {
            m.note("None. When a device asks to connect or pair, choose Always trust.", MUTED);
        }
        for d in list {
            m.submenu(Item::new(&d.name), |m| {
                let question = format!("Stop trusting {}?", d.name);
                let detail = "It's cut off at once, and has to ask before it can connect again.";
                if m.ask(&question, detail, "Revoke", Some(BAD), |_| {}) {
                    revoke = Some((Question::new(question, detail), d.fingerprint.clone()));
                }
            });
        }
    });
    m.submenu("Touch and typing", |m| {
        if control {
            m.note("Viewers can touch and type here, unless you turn it off for one of them. Your own touches come first.", MUTED);
        } else {
            m.note("Viewers can only watch until you turn this on.", MUTED);
            if m.item("Let viewers control it") {
                *guide = Some(Guide::TurnOn);
            }
        }
        if m.item("Accessibility settings") {
            phone::call(Do::ControlSettings);
        }
        if m.item("App info") {
            phone::call(Do::AppSettings);
        }
    });
    revoke
}

fn details(m: &mut Menu, host: &Host, address: Option<&str>, upnp: &UpnpStatus) {
    m.note("Same network", MUTED);
    m.note(address.unwrap_or("Not shared right now"), TEXT);
    if address.is_some() {
        m.note("Internet", MUTED);
        match upnp {
            UpnpStatus::Forwarded { public, carrier_nat } => {
                m.note(&public.to_string(), TEXT);
                if *carrier_nat {
                    m.note("Your router's own address is private (often your provider's doing), so this probably can't be reached from the internet. Friends can still connect.", WARN);
                }
            }
            UpnpStatus::Searching => m.note("Asking the router...", TEXT),
            UpnpStatus::Unavailable(_) => m.note("Not forwarded: there's no router that does that here. That's usual on mobile data.", TEXT),
            UpnpStatus::Off => m.note("Router forwarding is off (Settings > Sharing)", TEXT),
        }
        m.note("Friends", MUTED);
        match &*host.presence.lock().unwrap() {
            PresenceStatus::Off => m.note("Sign in (Settings > Account) and your friends can ask to connect", TEXT),
            PresenceStatus::Connecting => m.note("Telling the identity server...", TEXT),
            PresenceStatus::Online { username } => m.note(&format!("{username}'s other devices and friends see this phone"), GOOD),
            PresenceStatus::Failed(why) => m.note(why, WARN),
        }
    }
    let f = &host.fingerprint;
    if f.len() > 22 {
        m.note("Fingerprint, which proves to viewers that they reached this phone", MUTED);
        m.note(&format!("{}...{}", &f[..11], &f[f.len() - 11..]), TEXT);
        m.separator();
        if m.item("Copy fingerprint") {
            m.ctx().copy_text(f.clone());
        }
    }
}

impl Share {
    /// Whoever wants in, over whatever is on screen; true while someone does.
    pub fn requests(&mut self, ctx: &egui::Context, host: &Host) -> bool {
        let waiting = host.door.pending_approvals();
        let Some(r) = waiting.first() else {
            self.asked = None;
            return false;
        };
        if self.asked.as_ref().is_none_or(|a| a.0 != r.id) {
            self.asked = Some((r.id, Instant::now(), false, String::new()));
        }
        let Some((_, since, trusting, failed)) = &mut self.asked else { return false };
        // A tap meant for what was here a moment ago is no answer.
        let ready = since.elapsed().as_secs_f64() >= THINK;
        ctx.request_repaint_after(Duration::from_millis(if ready { 1000 } else { 100 }));
        over(ctx, "om-request", "Connection request", |ui| {
            who(ui, r);
            if *trusting {
                trust_question(ui, host, r, trusting, failed, ready);
                return;
            }
            ui.add_space(6.0);
            ui.add_enabled_ui(ready, |ui| {
                if !r.pairing && wide(ui, "Allow", Some(GOOD)) {
                    host.door.answer(r.id, true);
                }
                if r.fingerprint.is_some() && wide(ui, "Always trust...", None) {
                    *trusting = true;
                }
                if wide(ui, "Deny", Some(BAD)) {
                    host.door.answer(r.id, false);
                }
            });
            let left = APPROVAL_TIMEOUT.saturating_sub(r.since.elapsed()).as_secs();
            let more = if waiting.len() > 1 { format!(" {} more waiting.", waiting.len() - 1) } else { String::new() };
            note(ui, &format!("Declined automatically in {left} s.{more}"), MUTED);
        });
        true
    }

    /// How to let viewers control the phone, step by step; closes itself once
    /// it's on.
    pub fn show_guide(&mut self, ctx: &egui::Context) {
        let Some(at) = self.guide else { return };
        if *phone::control().borrow() {
            self.guide = None;
            return;
        }
        over(ctx, "om-control-guide", "Let viewers control it", |ui| {
            let mut next = None;
            match at {
                Guide::TurnOn => {
                    note(ui, "Android only lets you turn this on yourself, in its own settings:", TEXT);
                    note(ui, "1. Open Accessibility settings below.", TEXT);
                    note(ui, "2. Tap Odin's Mirror, even if it's greyed out. It may be under Downloaded apps or Installed apps.", TEXT);
                    note(ui, "3. Turn it on and tap Allow, then come back here.", TEXT);
                    note(ui, "Android may say that the app was denied access. That's expected: close that, come back here, and the next steps sort it out.", WARN);
                }
                Guide::StillOff => {
                    note(ui, "It's still off. What happened?", TEXT);
                    ui.add_space(4.0);
                    if wide(ui, "Android said access was denied", Some(GOOD)) {
                        next = Some(Guide::Denied);
                    }
                    note(ui, "If it was greyed out, tap it anyway, so that Android says that. Or if you haven't turned it on yet:", MUTED);
                }
                Guide::Denied => {
                    note(ui, "Android does this to every app that isn't from a store, until you allow it once:", TEXT);
                    note(ui, "1. Open App info below.", TEXT);
                    note(ui, "2. Tap the three dots in the top corner, then Allow restricted settings. Android may ask for your PIN or fingerprint.", TEXT);
                    note(ui, "3. Come back here to turn it on.", TEXT);
                    ui.add_space(4.0);
                    if wide(ui, "App info", Some(GOOD)) {
                        phone::call(Do::AppSettings);
                        next = Some(Guide::Allowed);
                    }
                }
                Guide::Allowed => {
                    note(ui, "Allowed it? Then it can be turned on now: open Accessibility settings, tap Odin's Mirror, turn it on and tap Allow.", TEXT);
                }
            }
            ui.add_space(4.0);
            if at != Guide::Denied && wide(ui, "Accessibility settings", (at != Guide::StillOff).then_some(GOOD)) {
                phone::call(Do::ControlSettings);
                next = Some(Guide::StillOff);
            }
            if at == Guide::Allowed {
                note(ui, "No Allow restricted settings there? It only appears once Android has denied access: tap Odin's Mirror in Accessibility settings, close what Android says, then look in App info again. On some phones it's at the bottom of that page.", MUTED);
                if wide(ui, "App info", None) {
                    phone::call(Do::AppSettings);
                }
            }
            if wide(ui, "Not now", None) {
                self.guide = None;
            } else if next.is_some() {
                self.guide = next;
            }
        });
    }

    /// Android's back gesture: out of the question about trust, if it's open.
    pub fn back(&mut self) {
        if let Some((_, _, trusting, _)) = &mut self.asked {
            *trusting = false;
        }
    }

    pub fn settings(&mut self, ui: &mut Ui, host: &Host) {
        let mut c = host.config();
        let before = c.clone();
        card(ui, "Sharing this phone", |ui| {
            note(ui, "Frame rate", MUTED);
            ui.horizontal(|ui| {
                t::radio_value(ui, &mut c.fps, 30, "30 fps");
                ui.add_space(12.0);
                t::radio_value(ui, &mut c.fps, 60, "60 fps");
            });
            note(ui, "Picture quality", MUTED);
            let w = ui.available_width() - 90.0;
            let mut mbps = c.bitrate_kbps / 1000;
            t::slider(ui, &mut mbps, 2..=40, 1.0, w, |v| format!("{v} Mbit/s"));
            c.bitrate_kbps = mbps * 1000;
            note(ui, "Video format", MUTED);
            ui.horizontal(|ui| {
                t::radio_value(ui, &mut c.hevc, false, "H.264");
                ui.add_space(12.0);
                t::radio_value(ui, &mut c.hevc, true, "H.265");
            });
            note(ui, "H.265 looks better in the same data, but some phones make it more slowly, or not at all: those use H.264.", MUTED);

            t::separator(ui);
            note(ui, "Your touches come first. Viewers' wait until you've stopped for", MUTED);
            t::slider(ui, &mut c.cooldown_ms, 100..=3000, 50.0, w, |v| format!("{v} ms"));
            t::checkbox(ui, &mut c.block_keyboard, "So does what they type");

            t::separator(ui);
            t::checkbox(ui, &mut c.clipboard, "Viewers can copy text and pictures to it");
            if clip::can_save() {
                ui.add_enabled_ui(c.clipboard, |ui| t::checkbox(ui, &mut c.files, "And files, to save in Downloads"));
            }
            note(ui, "What's copied on this phone stays here: Android doesn't let apps in the background read it.", MUTED);

            t::separator(ui);
            t::checkbox(ui, &mut c.sound, "Share sound");
            if c.sound {
                note(ui, "Sound quality", MUTED);
                t::slider(ui, &mut c.sound_kbps, 64..=320, 32.0, w, |v| format!("{v} kbit/s"));
                t::radio_value(ui, &mut c.filter.mode, FilterMode::Exclude, "From every app but those chosen");
                t::radio_value(ui, &mut c.filter.mode, FilterMode::Include, "Only from those chosen");
                let n = c.filter.apps.len();
                let w = ui.available_width();
                let r = t::touch_button(ui, &format!("Choose apps ({n})"), w, false, None);
                if r.clicked() {
                    self.apps = installed();
                    // Chosen ones that aren't installed can still be let go of.
                    let missing: Vec<_> = c.filter.apps.iter().filter(|a| !self.apps.iter().any(|(p, _)| p == *a)).map(|a| (a.clone(), a.clone())).collect();
                    self.apps.extend(missing);
                    menu::open(ui.ctx(), r.id, r.rect.left_bottom());
                }
                menu::show(ui.ctx(), r.id, |m| {
                    for (package, name) in &self.apps {
                        let mut on = c.filter.contains(package);
                        if m.check(name, &mut on) {
                            if on { c.filter.add(package) } else { c.filter.remove(package) }
                        }
                    }
                });
                note(ui, "Some apps don't let their sound be shared. Needs Android 10 or later.", MUTED);
            }

            t::separator(ui);
            note(ui, "Port", MUTED);
            let id = ui.scope_id().with("port");
            let mut text = ui.data(|d| d.get_temp::<String>(id)).unwrap_or_else(|| c.port.to_string());
            let w = ui.available_width() - 16.0;
            if t::text_field(ui, &mut text, "47800", w).changed() {
                if let Some(p) = text.trim().parse::<u16>().ok().filter(|p| *p >= 1024) {
                    c.port = p;
                }
                ui.data_mut(|d| d.insert_temp(id, text.clone()));
            }
            let (says, color) = match text.trim().parse::<u16>() {
                Ok(p) if p >= 1024 => ("Used the next time you share.", MUTED),
                _ => ("A number from 1024 to 65535.", WARN),
            };
            note(ui, says, color);
            t::checkbox(ui, &mut c.upnp, "Have the router let others in (UPnP)");
            note(ui, "For connecting to this phone's address from the internet, while it's shared on Wi-Fi. Friends can usually do without.", MUTED);
        });
        if c != before {
            host.configure(|now| *now = c);
        }
    }
}

fn installed() -> Vec<(String, String)> {
    let mut list: Vec<(String, String)> =
        phone::call(Do::Apps).lines().filter_map(|l| l.split_once('\t')).map(|(p, n)| (p.to_string(), n.to_string())).collect();
    list.sort_by_key(|(_, n)| n.to_lowercase());
    list.dedup();
    list
}

fn who(ui: &mut Ui, r: &ApprovalRequest) {
    let machine = r.friend.as_ref().and_then(|f| r.name.strip_prefix(f.as_str())).map(|m| m.trim().trim_matches(['(', ')']));
    ui.horizontal(|ui| {
        ui.label(RichText::new(r.friend.as_ref().filter(|_| !r.own).unwrap_or(&r.name)).strong().size(t::LARGE).color(TEXT));
        match &r.friend {
            Some(_) if r.own => pill(ui, "Your account", GOOD),
            Some(_) => pill(ui, "Friend", GOOD),
            None if !r.pairing => pill(ui, "Not a friend", WARN),
            None => {}
        }
    });
    match machine {
        Some(m) if !m.is_empty() => note(ui, &format!("On {m}"), MUTED),
        _ => note(ui, &format!("From {}", r.addr.ip()), MUTED),
    }
    note(ui, if r.pairing { "Wants this phone to trust it." } else { "Wants to view and control this phone." }, TEXT);
}

/// The second step of trusting a device: what it means, and the code to compare.
fn trust_question(ui: &mut Ui, host: &Host, r: &ApprovalRequest, trusting: &mut bool, failed: &mut String, ready: bool) {
    note(ui, "A trusted device can connect whenever you share this phone, control it and lock it, without asking, until you revoke it here.", TEXT);
    note(ui, "Its screen must show this code:", TEXT);
    ui.vertical_centered(|ui| ui.label(RichText::new(&r.code).size(48.0).color(TEXT)));
    note(ui, "If it shows a different one, someone is intercepting the connection: choose Deny.", WARN);
    let blocked = host.door.trust_blocked();
    if blocked {
        // One of them could be the one tapping.
        note(ui, "Turn off viewers' Keyboard and Mouse first (hold them under This phone), so only someone holding this phone can say yes.", WARN);
    }
    if !failed.is_empty() {
        note(ui, failed, BAD);
    }
    ui.add_space(6.0);
    if ui.add_enabled_ui(ready && !blocked, |ui| wide(ui, "Codes match, trust it", Some(GOOD))).inner {
        if let Err(e) = host.door.trust(r.id) {
            *failed = e;
        }
    }
    if wide(ui, "Deny", Some(BAD)) {
        host.door.answer(r.id, false);
    }
    if wide(ui, "Back", None) {
        *trusting = false;
    }
}
