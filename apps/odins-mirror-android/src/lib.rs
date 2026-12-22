//! Odin's Mirror for Android: control computers that trust this phone, or send
//! them one command at a time (sleep, turn off, switch displays…) without
//! watching their screen; and share this phone with others.
//!
//! Android's own `NativeActivity` runs `android_main`, and egui draws the app.
//! The little that only Java can do (capture the screen, touch for viewers) is
//! in `java/`, reached through `phone`. `main.rs` opens the same app in a desktop window.

mod clip;
mod decode;
mod friends;
mod hands;
mod host;
mod model;
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
mod pads;
mod phone;
mod picture;
mod share;
mod touch;
mod typing;
mod ui;
mod updates;
mod viewer;
mod watch;

use std::path::PathBuf;

pub use ui::System;

pub fn run(dir: PathBuf, device_name: String, options: eframe::NativeOptions, system: ui::System) -> eframe::Result {
    eframe::run_native(
        "Odin's Mirror",
        options,
        Box::new(move |cc| {
            ui::style(&cc.egui_ctx);
            let read = system.paste.clone();
            om_ui::edit::paste_from(&cc.egui_ctx, move |give| read(give));
            let model = model::Model::start(dir, device_name, cc.egui_ctx.clone())?;
            Ok(Box::new(ui::App::new(model, system, ui::icon(&cc.egui_ctx))))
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
    let insets = Box::new(move || {
        // What the status and navigation bars leave us, in pixels.
        let r = bars.content_rect();
        let (w, h) = bars.native_window().map_or((0, 0), |n| (n.width(), n.height()));
        if r.right <= r.left || r.bottom <= r.top || w == 0 {
            return [0; 4];
        }
        [r.left, r.top, (w - r.right).max(0), (h - r.bottom).max(0)]
    });
    let window = app.clone();
    let stay_on = Box::new(move |on| keep_screen_on(&window, on));
    let clip = app.clone();
    let paste = std::sync::Arc::new(move |give: ui::Give| read_clipboard(&clip, give));
    let system = ui::System { insets, stay_on, paste };
    let options = eframe::NativeOptions { android_app: Some(app), ..Default::default() };
    if let Err(e) = run(dir, name.unwrap_or_else(|| "Android phone".into()), options, system) {
        log::error!("{e}");
    }
    // The window is gone for good. winit can't start again in the same
    // process, which Android would otherwise reuse and leave frozen.
    std::process::exit(0);
}

/// Asks the window itself, on Android's main thread. (`set_window_flags` would
/// wait forever for a lock the event loop holds while the app is drawn.)
#[cfg(target_os = "android")]
fn keep_screen_on(app: &winit::platform::android::activity::AndroidApp, on: bool) {
    use jni::objects::JObject;
    const FLAG_KEEP_SCREEN_ON: i32 = 0x80;

    let inner = app.clone();
    app.run_on_java_main_thread(Box::new(move || {
        // SAFETY: both belong to the running app and outlive this call.
        let vm = unsafe { jni::JavaVM::from_raw(inner.vm_as_ptr().cast()) };
        let r = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
            let activity = unsafe { JObject::from_raw(env, inner.activity_as_ptr().cast()) };
            let window =
                env.call_method(&activity, jni::jni_str!("getWindow"), jni::jni_sig!("()Landroid/view/Window;"), &[])?.l()?;
            let method = if on { jni::jni_str!("addFlags") } else { jni::jni_str!("clearFlags") };
            env.call_method(&window, method, jni::jni_sig!("(I)V"), &[FLAG_KEEP_SCREEN_ON.into()])?;
            Ok(())
        });
        if let Err(e) = r {
            log::warn!("keep the screen on ({on}): {e}");
        }
    }));
}

/// The clipboard's text (nothing if it has none), also on Android's main
/// thread. Android itself shows a note that the app read it.
#[cfg(target_os = "android")]
fn read_clipboard(app: &winit::platform::android::activity::AndroidApp, give: ui::Give) {
    use jni::objects::{JObject, JString};

    let inner = app.clone();
    app.run_on_java_main_thread(Box::new(move || {
        // SAFETY: as in `keep_screen_on`.
        let vm = unsafe { jni::JavaVM::from_raw(inner.vm_as_ptr().cast()) };
        let r = vm.attach_current_thread(|env| -> jni::errors::Result<Option<String>> {
            let activity = unsafe { JObject::from_raw(env, inner.activity_as_ptr().cast()) };
            let service = env.new_string("clipboard")?;
            let manager = env
                .call_method(
                    &activity,
                    jni::jni_str!("getSystemService"),
                    jni::jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
                    &[(&service).into()],
                )?
                .l()?;
            let clip = env
                .call_method(&manager, jni::jni_str!("getPrimaryClip"), jni::jni_sig!("()Landroid/content/ClipData;"), &[])?
                .l()?;
            if clip.is_null() {
                return Ok(None);
            }
            let item = env
                .call_method(&clip, jni::jni_str!("getItemAt"), jni::jni_sig!("(I)Landroid/content/ClipData$Item;"), &[0i32.into()])?
                .l()?;
            let text = env
                .call_method(
                    &item,
                    jni::jni_str!("coerceToText"),
                    jni::jni_sig!("(Landroid/content/Context;)Ljava/lang/CharSequence;"),
                    &[(&activity).into()],
                )?
                .l()?;
            if text.is_null() {
                return Ok(None);
            }
            let text = env.call_method(&text, jni::jni_str!("toString"), jni::jni_sig!("()Ljava/lang/String;"), &[])?.l()?;
            let text = env.cast_local::<JString>(text)?;
            Ok(Some(text.try_to_string(env)?))
        });
        match r {
            Ok(text) => give(text.unwrap_or_default()),
            Err(e) => {
                log::warn!("read the clipboard: {e}");
                give(String::new());
            }
        }
    }));
}
