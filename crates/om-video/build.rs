//! With `ffmpeg-static`, FFmpeg's own dependencies must be linked by whoever
//! links FFmpeg. Emitting them here (the crate that uses FFmpeg) makes them
//! reach every binary built on om-video: the app, tests and examples alike.

fn main() {
    println!("cargo:rerun-if-env-changed=FFMPEG_DIR");
    if std::env::var("CARGO_FEATURE_FFMPEG_STATIC").is_err() || std::env::var("CARGO_CFG_WINDOWS").is_err() {
        return;
    }
    if let Ok(dir) = std::env::var("FFMPEG_DIR") {
        println!("cargo:rustc-link-search=native={}", std::path::Path::new(&dir).join("lib").display());
    }
    // Quick Sync dispatcher (oneVPL), built by scripts/build-ffmpeg-static.ps1.
    println!("cargo:rustc-link-lib=static=vpl");
    // System libraries used by FFmpeg and oneVPL.
    for sys in ["advapi32", "ole32", "user32", "gdi32", "bcrypt", "mfuuid", "strmiids", "shlwapi"] {
        println!("cargo:rustc-link-lib=dylib={sys}");
    }
}
