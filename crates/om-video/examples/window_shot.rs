//! Diagnostic: save a screenshot of the first window whose title contains TEXT.
//!   cargo run -p om-video --example window_shot -- "Odin's Mirror" out.png [--desktop]
//!
//! `--desktop` grabs the composited desktop under the window instead of the
//! window's own surface, i.e. what the user actually sees (transparency included).

fn main() -> anyhow::Result<()> {
    // Physical pixels everywhere, so window and monitor coordinates agree.
    om_input::init_process();
    let args: Vec<String> = std::env::args().skip(1).collect();
    // --at X Y W H OUT: grab a fixed desktop rectangle (e.g. after the window closed).
    if args.first().map(String::as_str) == Some("--at") {
        let n = |i: usize| args[i].parse::<i32>().unwrap();
        let (x, y, w, h) = (n(1), n(2), n(3) as u32, n(4) as u32);
        let m = xcap::Monitor::from_point(x, y)?;
        let shot = m.capture_image()?;
        let img = image::imageops::crop_imm(&shot, (x - m.x()?) as u32, (y - m.y()?) as u32, w, h).to_image();
        img.save(&args[5])?;
        return Ok(());
    }
    let desktop = args.iter().any(|a| a == "--desktop");
    let exact = args.iter().any(|a| a == "--exact");
    let mut pos = args.iter().filter(|a| *a != "--desktop" && *a != "--exact");
    let needle = pos.next().cloned().unwrap_or_default().to_lowercase();
    let out = pos.next().cloned().unwrap_or_else(|| "window.png".into());
    for w in xcap::Window::all()? {
        let title = w.title().unwrap_or_default();
        let hit = if exact { title.to_lowercase() == needle } else { title.to_lowercase().contains(&needle) };
        if !hit || w.is_minimized().unwrap_or(false) {
            continue;
        }
        let img = if desktop {
            let (x, y, ww, wh) = (w.x()?, w.y()?, w.width()?, w.height()?);
            let m = w.current_monitor()?;
            let shot = m.capture_image()?;
            let (mx, my) = (x - m.x()?, y - m.y()?);
            let (cx, cy) = (mx.max(0) as u32, my.max(0) as u32);
            let cw = ww.min(shot.width().saturating_sub(cx));
            let ch = wh.min(shot.height().saturating_sub(cy));
            image::imageops::crop_imm(&shot, cx, cy, cw, ch).to_image()
        } else {
            w.capture_image()?
        };
        img.save(&out)?;
        println!("saved '{title}' {}x{} -> {out}", img.width(), img.height());
        println!("at {} {} {} {}", w.x()?, w.y()?, w.width()?, w.height()?);
        return Ok(());
    }
    anyhow::bail!("no window matching '{needle}'")
}
