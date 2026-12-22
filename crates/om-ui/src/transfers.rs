//! Files the other side copied, as cards: Save to Downloads, progress, Cancel.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use egui::RichText;
use om_clip::transfers::{bytes, duration, Incoming, Stage, Transfers};

use crate::{self as t, BAD, GOOD, MUTED};

/// The inside of an offer's card: what was copied, and Save / progress /
/// result. The caller draws the card around it ("Files from <name>").
pub fn show(ui: &mut egui::Ui, transfers: &Arc<Transfers>, item: &Incoming) {
    let id = item.id;
    match item.stage() {
        Stage::Offered => {
            ui.label(format!("{} copied {}.", item.from, item.summary()));
            let names = item.names();
            let mut list = names.iter().take(3).copied().collect::<Vec<_>>().join(", ");
            if names.len() > 3 {
                list.push_str(&format!(" and {} more", names.len() - 3));
            }
            ui.label(RichText::new(list).small().color(MUTED));
            ui.add_space(4.0);
            buttons(ui, |ui| {
                if button(ui, "Save to Downloads").clicked() {
                    transfers.save(id);
                }
                if button(ui, "Dismiss").clicked() {
                    transfers.dismiss(id);
                }
            });
        }
        Stage::Saving => {
            let done = item.done.load(Ordering::Relaxed);
            let frac = if item.total > 0 { done as f32 / item.total as f32 } else { 0.0 };
            t::progress(ui, frac, ui.available_width());
            let secs = item.started.lock().unwrap().map_or(0.0, |s| s.elapsed().as_secs_f64()).max(0.1);
            let rate = done as f64 / secs;
            let left = if rate > 1.0 { ((item.total.saturating_sub(done)) as f64 / rate) as u64 } else { 0 };
            ui.label(format!("{} of {} - {}/s - {} left", bytes(done), bytes(item.total), bytes(rate as u64), duration(left)));
            ui.label(RichText::new(item.current.lock().unwrap().clone()).small().color(MUTED));
            ui.add_space(4.0);
            buttons(ui, |ui| {
                if button(ui, "Cancel").clicked() {
                    transfers.cancel(id);
                }
            });
        }
        Stage::Done(path) => {
            ui.colored_label(GOOD, format!("Saved {} to {}", item.summary(), path.parent().unwrap_or(&path).display()));
            ui.add_space(4.0);
            buttons(ui, |ui| {
                if button(ui, "Dismiss").clicked() {
                    transfers.dismiss(id);
                }
                if button(ui, "Show in folder").clicked() {
                    transfers.show(&path);
                }
            });
        }
        Stage::Failed(e) => {
            ui.colored_label(BAD, format!("Couldn't save: {e}"));
            ui.add_space(4.0);
            buttons(ui, |ui| {
                if button(ui, "Dismiss").clicked() {
                    transfers.dismiss(id);
                }
                if button(ui, "Try again").clicked() {
                    transfers.save(id);
                }
            });
        }
        Stage::Cancelled => {
            ui.label(RichText::new("Cancelled. Files already saved are kept.").color(MUTED));
            ui.add_space(4.0);
            buttons(ui, |ui| {
                if button(ui, "Dismiss").clicked() {
                    transfers.dismiss(id);
                }
                if button(ui, "Save again").clicked() {
                    transfers.save(id);
                }
            });
        }
    }
}

/// A framed window in a corner of the viewer, over the stream: what the
/// host copied, with Save. Its close button dismisses everything that isn't
/// being saved.
pub fn corner(ctx: &egui::Context, transfers: &Arc<Transfers>, logo: Option<egui::TextureId>) {
    let items = transfers.list();
    if items.is_empty() {
        return;
    }
    let title = match items.as_slice() {
        [one] => format!("Files from {}", one.from),
        many => format!("{} file transfers", many.len()),
    };
    egui::Area::new(egui::Id::unique("odins-mirror-transfers"))
        .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -16.0))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            ui.set_width(400.0);
            let (_, actions) = t::form(ui, &title, logo, t::Controls::CloseOnly, false, |ui| {
                for (n, item) in items.iter().enumerate() {
                    if n > 0 {
                        ui.add_space(6.0);
                        t::separator(ui);
                        ui.add_space(6.0);
                    }
                    if items.len() > 1 {
                        ui.label(RichText::new(format!("From {}", item.from)).strong());
                    }
                    show(ui, transfers, item);
                }
            });
            if actions.close {
                for item in &items {
                    transfers.dismiss(item.id);
                }
            }
        });
}

/// A row of buttons on the right, primary added first (furthest right). One
/// row high: `t::dialog_buttons` fills the height it's given, fine at the
/// bottom of a dialog but not inside a card.
fn buttons(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), if t::touch() { t::TOUCH_H } else { 24.0 }), egui::Layout::right_to_left(egui::Align::Center), add);
}

/// As big as suits a mouse or a thumb.
fn button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    if t::touch() {
        t::touch_button(ui, text, 28.0 + 8.0 * text.len() as f32, false, None)
    } else {
        t::button(ui, text)
    }
}
