//! Leaving a trace when the app dies.
//!
//! The app has no console, so a Rust panic used to close it without a word.
//! Now panics, and errors that end the app, go to its log file and, on
//! Windows, to the event log (Event Viewer, Windows Logs, Application, source
//! "Odin's Mirror"). Crashes outside Rust, such as access violations, Windows
//! records there itself ("Application Error").

/// Who the entries are from, in the event log.
#[cfg(windows)]
const SOURCE: &str = "Odin's Mirror";
/// Event ids: what happened. (`register`'s message file knows 1 to 1000.)
const PANIC: u32 = 1;
const FATAL: u32 = 2;

/// Record every panic from here on. `part` is which part of the app this
/// process is: the app itself, a viewer, the helper service.
pub fn record_panics(part: &'static str) {
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let thread = thread.name().unwrap_or("unnamed");
        // Rough in release builds, which have few names in them, but it helps.
        let trace = std::backtrace::Backtrace::force_capture();
        let what = info.payload_as_str().unwrap_or("(no message)").trim_end();
        let place = info.location().map(|l| l.to_string()).unwrap_or_default();
        tracing::error!("panic in thread '{thread}' at {place}: {what}\n{trace}");
        // The window opens again after this one (see `app::open_window`).
        if !crate::gpu::recovering() {
            report(PANIC, &format!("{}\n\nPanic in thread '{thread}' at {place}:\n{what}\n\n{trace}", heading(part)));
        }
        before(info);
    }));
}

/// Record an error the app is about to exit with.
pub fn record_fatal(part: &str, error: &anyhow::Error) {
    tracing::error!("exiting: {error:#}");
    report(FATAL, &format!("{}\n\nIt had to close: {error:#}", heading(part)));
}

fn heading(part: &str) -> String {
    format!("Odin's Mirror {} ({part}) crashed.", env!("CARGO_PKG_VERSION"))
}

#[cfg(windows)]
fn report(id: u32, text: &str) {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::System::EventLog::{DeregisterEventSource, RegisterEventSourceW, ReportEventW, EVENTLOG_ERROR_TYPE};
    let text = HSTRING::from(fit(text));
    unsafe {
        let Ok(log) = RegisterEventSourceW(None, &HSTRING::from(SOURCE)) else { return };
        let _ = ReportEventW(log, EVENTLOG_ERROR_TYPE, 0, id, None, 0, Some(&[PCWSTR(text.as_ptr())]), None);
        let _ = DeregisterEventSource(log);
    }
}

#[cfg(not(windows))]
fn report(_id: u32, _text: &str) {}

/// An event's text can be 31,839 characters at most. Also, Event Viewer would
/// fill in "%1" and such, so those are split up.
#[cfg(any(windows, test))]
fn fit(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars().filter(|c| *c != '\0').take(15_000) {
        if out.ends_with('%') && (c == '%' || c.is_ascii_digit()) {
            out.push(' ');
        }
        out.push(c);
    }
    out
}

/// Tell Windows how to show our entries. Without this Event Viewer shows them
/// under a note that the source isn't installed. Needs administrator rights,
/// so the system helper's installer does it.
#[cfg(windows)]
pub fn register() {
    use windows::core::HSTRING;
    use windows::Win32::System::Registry::{RegSetKeyValueW, HKEY_LOCAL_MACHINE, REG_DWORD, REG_EXPAND_SZ};
    let key = HSTRING::from(format!(r"SYSTEM\CurrentControlSet\Services\EventLog\Application\{SOURCE}"));
    // Windows' own message file for `eventcreate`: events 1 to 1000 are just their text.
    let file: Vec<u16> = r"%SystemRoot%\System32\EventCreate.exe".encode_utf16().chain([0]).collect();
    let types = 7u32; // errors, warnings and information
    unsafe {
        let a = RegSetKeyValueW(HKEY_LOCAL_MACHINE, &key, &HSTRING::from("EventMessageFile"), REG_EXPAND_SZ.0, Some(file.as_ptr().cast()), file.len() as u32 * 2);
        let b = RegSetKeyValueW(HKEY_LOCAL_MACHINE, &key, &HSTRING::from("TypesSupported"), REG_DWORD.0, Some((&raw const types).cast()), 4);
        if a.is_err() || b.is_err() {
            tracing::warn!("couldn't register with the event log ({a:?}, {b:?})");
        }
    }
}

/// Undo `register`.
#[cfg(windows)]
pub fn unregister() {
    use windows::core::HSTRING;
    use windows::Win32::System::Registry::{RegDeleteKeyW, HKEY_LOCAL_MACHINE};
    let key = HSTRING::from(format!(r"SYSTEM\CurrentControlSet\Services\EventLog\Application\{SOURCE}"));
    unsafe {
        let _ = RegDeleteKeyW(HKEY_LOCAL_MACHINE, &key);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn event_text_fits_and_has_no_placeholders() {
        assert_eq!(super::fit("100% sure, not %1\0"), "100% sure, not % 1");
        assert_eq!(super::fit(&"é".repeat(40_000)).chars().count(), 15_000);
    }
}
