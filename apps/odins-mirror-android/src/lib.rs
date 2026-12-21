//! Odin's Mirror for Android: a remote for computers that trust this phone.
//! It sends one command at a time (sleep, turn off, switch displays…) without
//! watching the computer's screen.
//!
//! All Rust: Android's own `NativeActivity` runs `android_main`, and egui
//! draws the app. `main.rs` opens the same app in a desktop window.

mod model;
mod ui;

use std::path::PathBuf;

pub fn run(dir: PathBuf, device_name: String, options: eframe::NativeOptions, insets: ui::Insets) -> eframe::Result {
    eframe::run_native(
        "Odin's Mirror",
        options,
        Box::new(move |cc| {
            ui::style(&cc.egui_ctx);
            let model = model::Model::start(dir, device_name, cc.egui_ctx.clone())?;
            Ok(Box::new(ui::App::new(model, insets, ui::icon(&cc.egui_ctx))))
        }),
    )
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: winit::platform::android::activity::AndroidApp) {
    android_logger::init_once(
        android_logger::Config::default().with_tag("OdinsMirror").with_max_level(log::LevelFilter::Info),
    );
    std::panic::set_hook(Box::new(|p| log::error!("{p}")));

    // Private to this app: no other app can read the key kept here.
    let Some(dir) = app.internal_data_path() else {
        log::error!("no data folder");
        return;
    };
    let model = std::process::Command::new("getprop").arg("ro.product.model").output();
    let name = model.ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).filter(|s| !s.is_empty());

    let bars = app.clone();
    let insets: ui::Insets = Box::new(move || {
        // What the status and navigation bars leave us, in pixels.
        let r = bars.content_rect();
        let (w, h) = bars.native_window().map_or((0, 0), |n| (n.width(), n.height()));
        if r.right <= r.left || r.bottom <= r.top || w == 0 {
            return [0; 4];
        }
        [r.left, r.top, (w - r.right).max(0), (h - r.bottom).max(0)]
    });
    let options = eframe::NativeOptions { android_app: Some(app), ..Default::default() };
    if let Err(e) = run(dir, name.unwrap_or_else(|| "Android phone".into()), options, insets) {
        log::error!("{e}");
    }
    // The window is gone for good. winit can't start again in the same
    // process, which Android would otherwise reuse and leave frozen.
    std::process::exit(0);
}
