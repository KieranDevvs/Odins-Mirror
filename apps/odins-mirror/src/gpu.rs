//! Noticing that a window's graphics device is gone: the app's, or a viewer's
//! (which is its own process).
//!
//! Windows takes the device away when the graphics driver restarts or is
//! updated, or fails. egui's renderer doesn't recover from that: at best every
//! frame is dropped from then on, at worst it panics while uploading the next
//! one. A minimised window draws nothing, so that next frame is often the one
//! after it's restored. So both ask `lost` before drawing. The app opens its
//! window again on a new device (see `app::open_window`); the viewer keeps its
//! window and sets up its own drawing again (see `client::App::revive`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Watched {
    device: wgpu::Device,
    lost: Arc<AtomicBool>,
}

/// The device this process's window (and the app's notification) draws with now.
static NOW: Mutex<Option<Watched>> = Mutex::new(None);

/// Watch the device a window has just been given. Call on the window's thread.
pub fn watch(adapter: &wgpu::Adapter, device: &wgpu::Device) {
    WINDOW_THREAD.with(|w| w.set(true));
    let info = adapter.get_info();
    tracing::info!("window drawn by {} ({:?})", info.name, info.backend);
    let lost = Arc::new(AtomicBool::new(false));
    let flag = lost.clone();
    device.set_device_lost_callback(move |reason, message| {
        // Also called when we let go of a device ourselves.
        if reason != wgpu::DeviceLostReason::Destroyed {
            tracing::warn!("the window's graphics device was lost: {message}");
        }
        flag.store(true, Ordering::Relaxed);
    });
    // wgpu panics on errors nobody handles, and on a lost device most calls
    // are errors: drawing just has no effect until there's a new one.
    let flag = lost.clone();
    device.on_uncaptured_error(Arc::new(move |e: wgpu::Error| {
        // Its own flag too: this may be the device before the current one.
        if flag.load(Ordering::Relaxed) || self::lost() {
            tracing::debug!("on the lost graphics device: {e}");
        } else {
            panic!("graphics error: {e}");
        }
    }));
    *NOW.lock().unwrap() = Some(Watched { device: device.clone(), lost });
}

/// Let go of the lost device. Windows only gives out one device per graphics
/// card and program, so while any of the lost one is held, asking for a new one
/// can give the lost one back.
pub fn forget() {
    let old = NOW.lock().unwrap().take();
    drop(old);
}

/// Is the window's device gone? Nothing may be drawn with it then.
pub fn lost() -> bool {
    let now = NOW.lock().unwrap();
    let Some(w) = now.as_ref() else { return false };
    // wgpu only finds out when it next uses the device, which is too late: ask.
    if !w.lost.load(Ordering::Relaxed) && removed(&w.device) {
        w.lost.store(true, Ordering::Relaxed);
    }
    w.lost.load(Ordering::Relaxed)
}

/// Is this thread the window's, with its device gone? A panic there comes from
/// drawing on it, and the window recovers.
pub fn recovering() -> bool {
    WINDOW_THREAD.with(|w| w.get()) && lost()
}

thread_local! {
    /// Set on the thread the window runs on.
    static WINDOW_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(windows)]
fn removed(device: &wgpu::Device) -> bool {
    let Some(d) = (unsafe { device.as_hal::<wgpu::hal::api::Dx12>() }) else { return false };
    match unsafe { d.raw_device().GetDeviceRemovedReason() } {
        Ok(()) => false,
        Err(e) => {
            tracing::warn!("the window's graphics device was removed: {e}");
            true
        }
    }
}

#[cfg(not(windows))]
fn removed(_: &wgpu::Device) -> bool {
    false
}

/// For tests (`odins-mirror ui lose-gpu`): take the device away after `wait`,
/// as a driver restart would.
pub fn remove_after(wait: Duration) -> Result<(), &'static str> {
    #[cfg(windows)]
    {
        use windows::core::Interface;
        use windows::Win32::Graphics::Direct3D12::ID3D12Device5;
        let raw: Option<ID3D12Device5> = NOW.lock().unwrap().as_ref().and_then(|w| {
            let d = unsafe { w.device.as_hal::<wgpu::hal::api::Dx12>() }?;
            d.raw_device().cast().ok()
        });
        let raw = raw.ok_or("the window isn't drawn with Direct3D 12")?;
        std::thread::spawn(move || {
            std::thread::sleep(wait);
            tracing::warn!("test: removing the window's graphics device");
            unsafe { raw.RemoveDevice() };
        });
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = wait;
        Err("only on Windows")
    }
}
