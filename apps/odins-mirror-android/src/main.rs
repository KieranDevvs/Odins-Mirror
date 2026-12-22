//! The Android app in a desktop window, for working on it without a phone.
//! Its key and computers go in `ODINS_MIRROR_CONFIG_DIR`, which is required so
//! it never mixes with the real app's settings.

fn main() -> eframe::Result {
    tracing_subscriber::fmt().with_env_filter("info,wgpu=warn,naga=warn").init();
    let dir = std::env::var_os("ODINS_MIRROR_CONFIG_DIR").expect("set ODINS_MIRROR_CONFIG_DIR to a scratch folder");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([400.0, 800.0]),
        ..Default::default()
    };
    let system = odins_mirror_android::System { insets: Box::new(|| [0; 4]), stay_on: Box::new(|_| {}), paste: std::sync::Arc::new(|give| give("Pasted: £5\nand é".into())) };
    odins_mirror_android::run(dir.into(), "Desktop test".into(), options, system)
}
