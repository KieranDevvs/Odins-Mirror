//! App icon and logo, embedded in the binary.

use std::sync::OnceLock;

/// Window/taskbar icon.
pub const ICON_256: &[u8] = include_bytes!("../assets/odins_mirror_256.png");
/// Small logo for UI headers.
const LOGO_64: &[u8] = include_bytes!("../assets/odins_mirror_64.png");

struct Rgba {
    data: Vec<u8>,
    width: u32,
    height: u32,
}

fn decode(png: &[u8]) -> Option<Rgba> {
    let img = image::load_from_memory_with_format(png, image::ImageFormat::Png).ok()?.into_rgba8();
    let (width, height) = img.dimensions();
    Some(Rgba { data: img.into_raw(), width, height })
}

fn icon() -> Option<&'static Rgba> {
    static ICON: OnceLock<Option<Rgba>> = OnceLock::new();
    ICON.get_or_init(|| decode(ICON_256)).as_ref()
}

/// Icon for eframe windows (host settings).
pub fn egui_icon() -> Option<egui::IconData> {
    icon().map(|i| egui::IconData { rgba: i.data.clone(), width: i.width, height: i.height })
}

/// Icon for plain winit windows (viewer).
pub fn winit_icon() -> Option<winit::window::Icon> {
    icon().and_then(|i| winit::window::Icon::from_rgba(i.data.clone(), i.width, i.height).ok())
}

/// Upload the header logo as an egui texture.
pub fn logo_texture(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let l = decode(LOGO_64)?;
    let img = egui::ColorImage::from_rgba_unmultiplied([l.width as usize, l.height as usize], &l.data);
    Some(ctx.load_texture("odins-mirror-logo", img, egui::TextureOptions::LINEAR))
}

#[cfg(test)]
mod tests {
    #[test]
    fn embedded_images_decode() {
        let i = super::decode(super::ICON_256).expect("icon");
        assert_eq!((i.width, i.height), (256, 256));
        let l = super::decode(super::LOGO_64).expect("logo");
        assert_eq!((l.width, l.height), (64, 64));
    }
}
