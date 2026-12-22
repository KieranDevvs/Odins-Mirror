//! Typing a whole text on the computer, key by key, for fields that don't
//! allow pasting.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use om_input::shortcuts::HID_TAB;
use om_proto::{HidKey, InputEvent};
use om_remote::view::Controls;

const HID_ENTER: u16 = 0x28;
/// Between characters: about 300 a second. All at once is faster, but plenty of
/// programs (remote desktops, web consoles, sign-in boxes) then lose some.
const PACE: Duration = Duration::from_millis(3);

/// What can be typed: one kind of line end, no other control characters.
pub fn tidy(text: &str) -> String {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    text.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).collect()
}

/// What to send for one character.
fn strokes(c: char) -> Vec<InputEvent> {
    let key = |k| [true, false].map(|pressed| InputEvent::Key { key: HidKey(k), pressed }).to_vec();
    match c {
        '\n' => key(HID_ENTER),
        '\t' => key(HID_TAB),
        c => vec![InputEvent::Text(c)],
    }
}

/// A text on its way. Stops when dropped.
pub struct Typing {
    text: Vec<char>,
    sent: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl Typing {
    pub fn start(rt: &tokio::runtime::Handle, controls: Controls, text: &str) -> Self {
        let text: Vec<char> = tidy(text).chars().collect();
        let sent = Arc::new(AtomicUsize::new(0));
        let task = rt.spawn({
            let (text, sent) = (text.clone(), sent.clone());
            async move {
                let mut tick = tokio::time::interval(PACE);
                for c in text {
                    // Late ticks catch up, so the pace holds on average.
                    tick.tick().await;
                    strokes(c).into_iter().for_each(|e| controls.input(e));
                    sent.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        Self { text, sent, task }
    }

    /// How many characters went, of how many.
    pub fn progress(&self) -> (usize, usize) {
        (self.sent.load(Ordering::Relaxed), self.text.len())
    }

    /// Stop, and give back what hasn't been typed.
    pub fn stop(self) -> String {
        self.task.abort();
        self.text[self.sent.load(Ordering::Relaxed).min(self.text.len())..].iter().collect()
    }
}

impl Drop for Typing {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_ends_and_tabs_are_keys() {
        assert_eq!(tidy("a\r\nb\rc\n\td\u{7}\u{0}"), "a\nb\nc\n\td");
        let key = |k| vec![InputEvent::Key { key: HidKey(k), pressed: true }, InputEvent::Key { key: HidKey(k), pressed: false }];
        assert_eq!(strokes('\n'), key(0x28));
        assert_eq!(strokes('\t'), key(0x2B));
        assert_eq!(strokes('£'), vec![InputEvent::Text('£')]);
    }
}
