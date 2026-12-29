//! - Windows: embed the app icon and version info in the .exe.
//! - Windows + `ffmpeg` feature: copy the FFmpeg DLLs next to the built
//!   executable so it runs without touching PATH.

fn main() {
    println!("cargo:rerun-if-env-changed=FFMPEG_DIR");
    println!("cargo:rerun-if-changed=assets/odins_mirror.ico");
    if std::env::var("CARGO_CFG_WINDOWS").is_err() {
        return;
    }

    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/odins_mirror.ico")
        .set("ProductName", "Odins Mirror")
        // Windows shows FileDescription as the app's name (Task Manager, the
        // volume mixer, permission prompts), so it holds just the name.
        .set("FileDescription", "Odins Mirror")
        .set("Comments", "Odins Mirror remote desktop and game streaming");
    if let Err(e) = res.compile() {
        println!("cargo:warning=could not embed the Windows icon (needs rc.exe from the Windows SDK): {e}");
    }

    if std::env::var("CARGO_FEATURE_FFMPEG").is_err() {
        return;
    }
    if std::env::var("CARGO_FEATURE_FFMPEG_STATIC").is_ok() {
        // Linked into the exe; nothing to copy (om-video's build script adds
        // FFmpeg's own link dependencies).
        return;
    }
    let Ok(dir) = std::env::var("FFMPEG_DIR") else { return };
    let bin = std::path::Path::new(&dir).join("bin");
    // OUT_DIR = target/<profile>/build/<pkg>-<hash>/out
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let Some(profile_dir) = out.ancestors().nth(3) else { return };
    let Ok(entries) = std::fs::read_dir(&bin) else {
        println!("cargo:warning=FFmpeg bin dir {} not found; copy the DLLs next to the exe yourself", bin.display());
        return;
    };
    // Only the libraries the exe actually loads (avcodec also loads swresample);
    // avformat/avfilter/avdevice would be ~58 MB of unused weight.
    // Debug builds keep unused imports (no /OPT:REF), so they also load avformat.
    let debug = std::env::var("PROFILE").is_ok_and(|p| p == "debug");
    let needed: &[&str] = if debug {
        &["avcodec-", "avutil-", "swscale-", "swresample-", "avformat-"]
    } else {
        &["avcodec-", "avutil-", "swscale-", "swresample-"]
    };
    for e in entries.flatten() {
        let p = e.path();
        let name = p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        if name.ends_with(".dll") && needed.iter().any(|n| name.starts_with(n)) {
            let dst = profile_dir.join(p.file_name().unwrap());
            if std::fs::metadata(&dst).map(|m| m.len()).ok() != std::fs::metadata(&p).map(|m| m.len()).ok() {
                let _ = std::fs::copy(&p, &dst);
            }
        }
    }
}
