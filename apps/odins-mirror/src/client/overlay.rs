//! In-viewer overlay (Ctrl+Alt+O): monitor picker, stream stats, audio, game mode.

use egui::RichText;
use om_proto::MonitorDesc;

use crate::ui_theme::{self as t, pill, GOOD, MUTED, WARN};

pub struct View<'a> {
    pub host_name: &'a str,
    pub monitors: &'a [MonitorDesc],
    pub current_monitor: Option<u32>,
    pub stream: &'a str,
    pub fps: f32,
    pub mbps: f32,
    pub rtt_ms: Option<f32>,
    /// Capture on the host to display here (5 s average).
    pub latency_ms: Option<f32>,
    /// Over the last 5 s: frames rebuilt from repair data, and frames held up
    /// on the way.
    pub repaired: u32,
    pub hitches: u32,
    /// The host's last report on this viewer's mouse.
    pub mouse: Option<MouseView>,
    pub audio: AudioView,
    pub game_mode: bool,
    /// None: this display can't tear (no Immediate presentation).
    pub tearing: Option<bool>,
    /// Smooth frame pacing is on.
    pub smooth: bool,
    pub host_locked: bool,
    /// What the host has turned off for us ("keyboard", "mouse"...).
    pub input_off: Option<&'static str>,
    /// The host takes Ctrl+Alt+Del from this viewer.
    pub ctrl_alt_del: bool,
    pub logo: Option<egui::TextureId>,
}

pub struct MouseView {
    /// Viewer to host, one way.
    pub delay_ms: Option<f32>,
    /// Updates held up on the way in the last couple of seconds, and the worst.
    pub stalls: u32,
    pub worst_stall_ms: u32,
}

pub enum AudioView {
    Disabled,
    Playing { volume: f32, muted: bool, buffered_ms: f32 },
}

pub enum Action {
    SelectMonitor(u32),
    SetVolume(f32),
    SetMuted(bool),
    ToggleGameMode,
    ToggleTearing,
    ToggleSmooth,
    CtrlAltDel,
    Close,
    Disconnect,
}

pub fn show(ctx: &egui::Context, v: &View) -> Vec<Action> {
    let mut actions = Vec::new();
    const WIDTH: f32 = 340.0;
    let id = egui::Id::unique("odins-mirror-overlay");
    let screen = ctx.content_rect();
    // Where the user left it (top-right to start), kept inside the window.
    let saved: Option<egui::Pos2> = ctx.data(|d| d.get_temp(id.with("pos")));
    let size: egui::Vec2 = ctx.data(|d| d.get_temp(id.with("size"))).unwrap_or(egui::vec2(WIDTH, 300.0));
    let pos = keep_inside(saved.unwrap_or(egui::pos2(screen.right() - 16.0 - WIDTH, screen.top() + 16.0)), size, screen);
    egui::Area::new(id)
        .fixed_pos(pos)
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            ui.set_width(WIDTH);
            let title = format!("Odin's Mirror - {}", v.host_name);
            let (_, a) = t::form(ui, &title, v.logo, t::Controls::CloseOnly, false, |ui| {
                // ---- monitors
                ui.label(RichText::new("Monitor").strong());
                ui.horizontal_wrapped(|ui| {
                    for m in v.monitors {
                        let selected = v.current_monitor == Some(m.index);
                        let resp = t::tile(ui, selected, &format!("{}", m.index + 1)).on_hover_text(format!(
                            "{}{} - {}x{}\nCtrl+Alt+{}",
                            m.name,
                            if m.primary { " (primary)" } else { "" },
                            m.width,
                            m.height,
                            m.index + 1
                        ));
                        if resp.clicked() && !selected {
                            actions.push(Action::SelectMonitor(m.index));
                        }
                    }
                });
                ui.add_space(4.0);

                // ---- stats
                ui.label(RichText::new(v.stream).small().color(MUTED));
                ui.horizontal(|ui| {
                    pill(ui, &format!("{:.0} fps", v.fps), if v.fps > 55.0 { GOOD } else { WARN });
                    pill(ui, &format!("{:.1} Mbit/s", v.mbps), MUTED);
                    if let Some(rtt) = v.rtt_ms {
                        let txt = if rtt < 1.0 { "<1 ms RTT".to_string() } else { format!("{rtt:.0} ms RTT") };
                        pill(ui, &txt, if rtt < 30.0 { GOOD } else { WARN });
                    }
                    if let Some(l) = v.latency_ms {
                        // Host capturing its screen -> this window showing it.
                        pill(ui, &format!("{l:.0} ms latency"), if l < 40.0 { GOOD } else { WARN });
                    }
                });
                // Last 5 s: losses repaired from recovery data, and frames
                // that still arrived late (the picture stuttered).
                ui.horizontal(|ui| {
                    let (txt, colour) = match v.hitches {
                        0 => ("Video smooth".to_string(), GOOD),
                        n => (format!("{n} video hitches"), WARN),
                    };
                    pill(ui, &txt, colour);
                    if v.repaired > 0 {
                        pill(ui, &format!("{} frames rebuilt from repair data", v.repaired), MUTED);
                    }
                });
                if let Some(m) = &v.mouse {
                    ui.horizontal(|ui| {
                        if let Some(d) = m.delay_ms {
                            pill(ui, &format!("Mouse {d:.0} ms to host"), if d < 25.0 { GOOD } else { WARN });
                        }
                        let (txt, colour) = match m.stalls {
                            0 => ("Mouse steady".to_string(), GOOD),
                            n => (format!("{n} mouse hold-ups, worst {} ms", m.worst_stall_ms), WARN),
                        };
                        pill(ui, &txt, colour);
                    });
                }
                // Always one line, so nothing below jumps when the host takes the mouse.
                if let Some(off) = v.input_off {
                    ui.colored_label(WARN, format!("The host has turned off your {off}."));
                } else if v.host_locked {
                    ui.colored_label(WARN, "The host is using their mouse; yours is paused.");
                } else {
                    ui.label(RichText::new("Your mouse is in control.").color(MUTED));
                }
                t::separator(ui);

                // ---- audio
                match &v.audio {
                    AudioView::Disabled => {
                        ui.label(RichText::new("Host isn't sharing audio.").color(MUTED));
                    }
                    AudioView::Playing { volume, muted, buffered_ms } => {
                        ui.horizontal(|ui| {
                            if t::toggle(ui, *muted, if *muted { "Unmute" } else { "Mute" }).clicked() {
                                actions.push(Action::SetMuted(!*muted));
                            }
                            let mut vol = volume * 100.0;
                            if t::slider(ui, &mut vol, 0.0..=150.0, 5.0, 150.0, |v| format!("{v:.0}%")).changed() {
                                actions.push(Action::SetVolume(vol / 100.0));
                            }
                        });
                        ui.label(RichText::new(format!("Audio buffer {buffered_ms:.0} ms")).small().color(MUTED));
                    }
                }
                t::separator(ui);

                // Two rows: the buttons don't fit side by side.
                ui.horizontal(|ui| {
                    if t::toggle(ui, v.game_mode, "Game mode").on_hover_text("Capture the mouse for games (Ctrl+Alt+G)").clicked() {
                        actions.push(Action::ToggleGameMode);
                    }
                    if let Some(on) = v.tearing {
                        if t::toggle(ui, on, "Allow tearing")
                            .on_hover_text("Show each frame the moment it arrives instead of at the next screen refresh. Lowest latency; fast motion can show a seam.")
                            .clicked()
                        {
                            actions.push(Action::ToggleTearing);
                        }
                    }
                });
                ui.horizontal(|ui| {
                    if t::toggle(ui, v.smooth, "Smooth video")
                        .on_hover_text("Show frames evenly spaced instead of the moment each arrives, so an uneven connection doesn't make motion judder. Adds about one frame of delay.")
                        .clicked()
                    {
                        actions.push(Action::ToggleSmooth);
                    }
                    if v.ctrl_alt_del && t::button(ui, "Ctrl+Alt+Del").on_hover_text("Press Ctrl+Alt+Del on the host (Ctrl+Alt+End)").clicked() {
                        actions.push(Action::CtrlAltDel);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if t::button(ui, "Disconnect").clicked() {
                            actions.push(Action::Disconnect);
                        }
                    });
                });
                ui.label(RichText::new("Ctrl+Alt+O overlay - Ctrl+Alt+G game mode - Ctrl+Alt+1-9 monitor - Ctrl+Alt+End Ctrl+Alt+Del").small().color(MUTED));
            });
            if a.close {
                actions.push(Action::Close);
            }
            // Drag by the title bar.
            if a.header_hovered {
                ui.ctx().set_cursor_icon(egui::CursorIcon::Move);
            }
            let moved = keep_inside(pos + a.drag_delta, ui.min_rect().size(), screen);
            ui.ctx().data_mut(|d| {
                d.insert_temp(id.with("pos"), moved);
                d.insert_temp(id.with("size"), ui.min_rect().size());
            });
            if a.drag_delta != egui::Vec2::ZERO {
                ui.ctx().request_repaint();
            }
        });
    actions
}
/// Keep a `size` box at `pos` fully inside `screen` (when it fits).
fn keep_inside(pos: egui::Pos2, size: egui::Vec2, screen: egui::Rect) -> egui::Pos2 {
    let max = (screen.max - size).max(screen.min);
    egui::pos2(pos.x.clamp(screen.min.x, max.x), pos.y.clamp(screen.min.y, max.y))
}

