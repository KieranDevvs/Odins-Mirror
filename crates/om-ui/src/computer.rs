//! What a computer that trusts this device can be told to do, as menus: the
//! same in the desktop app, its viewer and the phone app.

use om_proto::DisplayMode;
use om_remote::fleet::{Action, Ask, Live};
use om_remote::Error;

use crate::menu::{Item, Menu};
use crate::modal::Question;
use crate::{checkbox, BAD, MUTED, WARN};

pub struct About<'a> {
    pub name: &'a str,
    /// It's been reached before, so there's no mistaking it for another.
    pub known: bool,
    /// Its network adapters are known.
    pub can_wake: bool,
    /// "this PC" or "this phone".
    pub this: &'a str,
}

pub enum Picked {
    /// Ask whether that's really meant (`question`), then send it.
    Do(Ask),
    Wake,
}

/// The Power and Displays menus. `force`: programs are to be closed, while
/// the menu asking about it is open.
pub fn power_and_displays(m: &mut Menu, about: &About, l: Option<&Live>, force: &mut bool) -> Option<Picked> {
    let status = l.and_then(|l| l.state.as_ref());
    let on = status.and_then(|s| s.as_ref().ok()).filter(|_| l.is_some_and(|l| !l.busy));
    let asleep = matches!(status, Some(Err(Error::Unreachable)));
    let (mut ask, mut wake) = (None, false);
    m.submenu(Item::new("Power").enabled(on.is_some() || asleep), |m| {
        for a in [Action::Sleep, Action::Lock, Action::Restart, Action::TurnOff] {
            let can = on.is_some_and(|s| a != Action::Sleep || s.can_sleep);
            ask = ask.or(pick(m, about.name, a, can, false, force));
        }
        m.separator();
        wake = m.item(Item::new("Wake up").enabled(asleep && about.can_wake));
        if asleep {
            let why = if about.can_wake {
                "Works on the same network, if Wake-on-LAN is on in that computer's settings.".to_string()
            } else {
                format!("It can be woken from here once it has trusted {}.", about.this)
            };
            m.note(&why, MUTED);
        }
    });
    m.submenu(Item::new("Displays").enabled(on.is_some()), |m| {
        let now = on.and_then(|s| s.display);
        if now.is_some() {
            for d in [DisplayMode::PcOnly, DisplayMode::SecondOnly, DisplayMode::Extend, DisplayMode::Duplicate] {
                ask = ask.or(pick(m, about.name, Action::Display(d), true, now == Some(d), force));
            }
            m.separator();
        }
        ask = ask.or(pick(m, about.name, Action::ScreensOff, true, false, force));
    });
    match status {
        Some(Err(Error::NotTrusted)) => m.note(&format!("Power and displays need it to trust {} first.", about.this), MUTED),
        Some(Err(e @ (Error::WrongHost | Error::Other(_)))) => m.note(&e.to_string(), WARN),
        _ if !about.known => m.note(&format!("Power and displays work once you've connected or it trusts {}.", about.this), MUTED),
        _ => {}
    }
    if wake {
        return Some(Picked::Wake);
    }
    ask.map(Picked::Do)
}

/// One action, with its question in a menu of its own.
fn pick(m: &mut Menu, name: &str, a: Action, enabled: bool, current: bool, force: &mut bool) -> Option<Ask> {
    let item = Item::new(a.label()).enabled(enabled).current(current);
    let (item, color) = match a {
        Action::TurnOff => (item.bad(), Some(BAD)),
        Action::Restart => (item.warn(), Some(WARN)),
        _ => (item, None),
    };
    let mut picked = None;
    m.submenu(item, |m| {
        if m.age() == 0.0 {
            *force = false;
        }
        let yes = if matches!(a, Action::Display(_)) { "Switch" } else { a.label() };
        let pressed = m.ask(&a.question(name), a.warning(), yes, color, |ui| {
            if a.can_force() {
                checkbox(ui, force, "Force programs to close");
            }
        });
        if pressed {
            let mut ask = Ask::new(a);
            ask.force = a.can_force() && *force;
            picked = Some(ask);
        }
    });
    picked
}

/// The box over the window that has the last word.
pub fn question(name: &str, ask: &Ask) -> Question {
    let detail = if ask.force { "Its programs are closed at once, and unsaved work is lost." } else { ask.action.warning() };
    Question::new(ask.action.question(name), detail)
}
