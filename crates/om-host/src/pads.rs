//! Viewers' controllers: each is plugged into this computer while its viewer
//! has it (see `om_input::pads`). They don't take turns with the host's own
//! mouse, as they don't fight over anything; its user can still take them away
//! from any viewer.

use std::collections::HashMap;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use om_input::pads::{Rumble, VirtualPad};
use om_proto::{ControllerState, HostMsg, Pad, PadUpdate, MAX_PADS};
use tokio::sync::mpsc::UnboundedSender;

/// How a viewer's controllers are doing here; None: they have none.
pub type Status = Arc<Mutex<Option<ControllerState>>>;

pub enum PadCmd {
    /// A viewer began; `say` reaches them.
    Joined { client: u64, say: UnboundedSender<HostMsg>, status: Status },
    Update { client: u64, update: PadUpdate },
    /// Whether they may use controllers.
    Allow { client: u64, allowed: bool },
    Gone(u64),
}

/// Heard nothing for this long: let go of everything. (Viewers repeat
/// themselves four times a second.)
const QUIET: Duration = Duration::from_secs(1);
/// ...and for this long: unplug it.
const LOST: Duration = Duration::from_secs(5);
/// One that couldn't be plugged in is tried again this often, so installing
/// the driver is all it takes.
const RETRY: Duration = Duration::from_secs(3);

struct Slot {
    pad: Box<dyn VirtualPad>,
    heard: Instant,
    now: Pad,
}

struct Viewer {
    say: UnboundedSender<HostMsg>,
    status: Status,
    allowed: bool,
    slots: HashMap<u8, Slot>,
    /// The newest update of each.
    seen: HashMap<u8, u32>,
    failed: Option<Instant>,
}

impl Viewer {
    fn tell(&self, s: Option<ControllerState>) {
        let was = std::mem::replace(&mut *self.status.lock().unwrap(), s);
        if let Some(s) = s.filter(|_| s != was) {
            let _ = self.say.send(HostMsg::Controller(s));
        }
    }
}

type Plug = Box<dyn FnMut(Rumble) -> Result<Box<dyn VirtualPad>, ControllerState>>;

struct Pads {
    viewers: HashMap<u64, Viewer>,
    plug: Plug,
}

impl Pads {
    fn update(&mut self, client: u64, u: PadUpdate, now: Instant) {
        let all: usize = self.viewers.values().map(|v| v.slots.len()).sum();
        let Some(v) = self.viewers.get_mut(&client) else { return };
        if u.pad as usize >= MAX_PADS {
            return;
        }
        if v.seen.get(&u.pad).is_some_and(|s| (u.seq.wrapping_sub(*s) as i32) < 0) {
            return;
        }
        v.seen.insert(u.pad, u.seq);
        if !u.connected {
            if v.slots.remove(&u.pad).is_some() {
                tracing::info!("viewer {client}: controller {} unplugged", u.pad + 1);
            }
            if v.slots.is_empty() {
                v.tell(None);
            }
            return;
        }
        if !v.allowed {
            return v.tell(Some(ControllerState::TurnedOff));
        }
        if !v.slots.contains_key(&u.pad) {
            if v.failed.is_some_and(|t| now.duration_since(t) < RETRY) {
                return;
            }
            let (say, pad) = (v.say.clone(), u.pad);
            let rumble = Box::new(move |strong, weak| drop(say.send(HostMsg::Rumble { pad, strong, weak })));
            let plugged = if all < MAX_PADS { (self.plug)(rumble) } else { Err(ControllerState::Full) };
            match plugged {
                Ok(p) => {
                    tracing::info!("viewer {client}: controller {} plugged in", u.pad + 1);
                    v.failed = None;
                    v.slots.insert(u.pad, Slot { pad: p, heard: now, now: Pad::default() });
                }
                Err(why) => {
                    if v.failed.replace(now).is_none() {
                        tracing::warn!("viewer {client}: their controller can't be used: {why:?}");
                    }
                    // Another of theirs may be working.
                    if v.slots.is_empty() {
                        v.tell(Some(why));
                    }
                    return;
                }
            }
        }
        v.tell(Some(ControllerState::Ready));
        let s = v.slots.get_mut(&u.pad).unwrap();
        s.heard = now;
        if s.now != u.now {
            s.now = u.now;
            if let Err(e) = s.pad.set(&u.now) {
                // It's gone (its driver went away, say): plug it in anew.
                tracing::warn!("viewer {client}: controller {}: {e:#}", u.pad + 1);
                v.slots.remove(&u.pad);
                v.failed = Some(now);
            }
        }
    }

    fn allow(&mut self, client: u64, allowed: bool) {
        let Some(v) = self.viewers.get_mut(&client) else { return };
        v.allowed = allowed;
        let had = v.status.lock().unwrap().is_some();
        if !allowed && had {
            v.slots.clear();
            v.tell(Some(ControllerState::TurnedOff));
        }
        // Given back: their next update plugs it in.
    }

    /// Let go for viewers who have gone quiet.
    fn tick(&mut self, now: Instant) {
        for (client, v) in &mut self.viewers {
            let had = v.slots.len();
            v.slots.retain(|_, s| now.duration_since(s.heard) < LOST);
            if had > 0 && v.slots.is_empty() {
                tracing::info!("viewer {client}: controllers unplugged (nothing heard)");
                v.tell(None);
            }
            for s in v.slots.values_mut().filter(|s| now.duration_since(s.heard) > QUIET && s.now != Pad::default()) {
                s.now = Pad::default();
                let _ = s.pad.set(&s.now);
            }
        }
    }
}

/// Start the thread that looks after them. `plug` plugs one in: usually
/// `om_input::pads::plug`.
pub fn start(plug: impl FnMut(Rumble) -> Result<Box<dyn VirtualPad>, ControllerState> + Send + 'static) -> std::io::Result<std_mpsc::Sender<PadCmd>> {
    let (tx, rx) = std_mpsc::channel();
    let run = move || {
        let mut p = Pads { viewers: HashMap::new(), plug: Box::new(plug) };
        loop {
            // Nobody's controllers to look after: wait for somebody.
            let cmd = if p.viewers.is_empty() { rx.recv().map_err(Into::into) } else { rx.recv_timeout(Duration::from_millis(250)) };
            let now = Instant::now();
            match cmd {
                Ok(PadCmd::Joined { client, say, status }) => {
                    p.viewers.insert(client, Viewer { say, status, allowed: true, slots: HashMap::new(), seen: HashMap::new(), failed: None });
                }
                Ok(PadCmd::Update { client, update }) => p.update(client, update, now),
                Ok(PadCmd::Allow { client, allowed }) => p.allow(client, allowed),
                Ok(PadCmd::Gone(client)) => drop(p.viewers.remove(&client)),
                Err(std_mpsc::RecvTimeoutError::Timeout) => {}
                Err(std_mpsc::RecvTimeoutError::Disconnected) => return,
            }
            p.tick(now);
        }
    };
    std::thread::Builder::new().name("om-pads".into()).spawn(run)?;
    Ok(tx)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What was done to every controller there has been: None is unplugged.
    type Log = Arc<Mutex<Vec<Option<Pad>>>>;

    struct Fake(Log);

    impl VirtualPad for Fake {
        fn set(&mut self, p: &Pad) -> anyhow::Result<()> {
            self.0.lock().unwrap().push(Some(*p));
            Ok(())
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            self.0.lock().unwrap().push(None);
        }
    }

    fn set_up() -> (Pads, Log, Arc<Mutex<Option<ControllerState>>>, tokio::sync::mpsc::UnboundedReceiver<HostMsg>, Status) {
        let (log, broken) = (Log::default(), Arc::new(Mutex::new(None)));
        let (l, b) = (log.clone(), broken.clone());
        let plug: Plug = Box::new(move |mut rumble| match *b.lock().unwrap() {
            Some(why) => Err(why),
            None => {
                rumble(7, 8);
                Ok(Box::new(Fake(l.clone())))
            }
        });
        let (say, heard) = tokio::sync::mpsc::unbounded_channel();
        let status = Status::default();
        let v = Viewer { say, status: status.clone(), allowed: true, slots: HashMap::new(), seen: HashMap::new(), failed: None };
        (Pads { viewers: [(1, v)].into(), plug }, log, broken, heard, status)
    }

    const A: Pad = Pad { buttons: Pad::A, left_trigger: 0, right_trigger: 0, left: (0, 0), right: (0, 0) };

    fn up(seq: u32, now: Pad) -> PadUpdate {
        PadUpdate { pad: 0, seq, connected: true, now }
    }

    #[test]
    fn plugs_in_presses_and_unplugs() {
        let (mut p, log, _, mut heard, status) = set_up();
        let t = Instant::now();
        p.update(1, up(1, A), t);
        p.update(1, up(1, A), t); // a repeat
        p.update(1, up(3, Pad::default()), t);
        p.update(1, up(2, A), t); // late
        assert_eq!(*log.lock().unwrap(), [Some(A), Some(Pad::default())]);
        assert_eq!(heard.try_recv().unwrap(), HostMsg::Rumble { pad: 0, strong: 7, weak: 8 });
        assert_eq!(heard.try_recv().unwrap(), HostMsg::Controller(ControllerState::Ready));
        assert!(heard.try_recv().is_err(), "said once");
        p.update(1, PadUpdate { pad: 0, seq: 4, connected: false, now: A }, t);
        assert_eq!((log.lock().unwrap().last().copied().unwrap(), *status.lock().unwrap()), (None, None));
        // A late one from before doesn't bring it back.
        p.update(1, up(3, A), t);
        assert_eq!(log.lock().unwrap().len(), 3);
    }

    #[test]
    fn silence_lets_go_then_unplugs() {
        let (mut p, log, _, _heard, _) = set_up();
        let t = Instant::now();
        p.update(1, up(1, A), t);
        p.tick(t + QUIET / 2);
        assert_eq!(log.lock().unwrap().len(), 1);
        p.tick(t + QUIET * 2);
        assert_eq!(log.lock().unwrap().last(), Some(&Some(Pad::default())));
        // Heard again, still held.
        p.update(1, up(1, A), t + QUIET * 2);
        assert_eq!(log.lock().unwrap().last(), Some(&Some(A)));
        p.tick(t + QUIET * 2 + LOST);
        assert_eq!(log.lock().unwrap().last(), Some(&None));
    }

    #[test]
    fn taking_it_away_and_giving_it_back() {
        let (mut p, log, _, mut heard, status) = set_up();
        let t = Instant::now();
        p.allow(1, false);
        assert!(heard.try_recv().is_err(), "they have none, so there's nothing to say");
        p.allow(1, true);
        p.update(1, up(1, A), t);
        p.allow(1, false);
        p.update(1, up(2, A), t);
        assert_eq!(*log.lock().unwrap(), [Some(A), None]);
        assert_eq!(*status.lock().unwrap(), Some(ControllerState::TurnedOff));
        p.allow(1, true);
        p.update(1, up(3, A), t);
        assert_eq!(*status.lock().unwrap(), Some(ControllerState::Ready));
        assert_eq!(log.lock().unwrap().last(), Some(&Some(A)));
    }

    #[test]
    fn works_once_the_driver_is_there() {
        let (mut p, log, broken, mut heard, _) = set_up();
        *broken.lock().unwrap() = Some(ControllerState::NoDriver);
        let t = Instant::now();
        p.update(1, up(1, A), t);
        assert_eq!(heard.try_recv().unwrap(), HostMsg::Controller(ControllerState::NoDriver));
        *broken.lock().unwrap() = None;
        p.update(1, up(1, A), t + RETRY / 2);
        assert!(log.lock().unwrap().is_empty());
        p.update(1, up(1, A), t + RETRY);
        assert_eq!(*log.lock().unwrap(), [Some(A)]);
    }

    #[test]
    fn no_more_than_games_can_see() {
        let (mut p, log, _, _heard, _) = set_up();
        for pad in 0..MAX_PADS as u8 + 1 {
            p.update(1, PadUpdate { pad, seq: 1, connected: true, now: A }, Instant::now());
        }
        assert_eq!(log.lock().unwrap().len(), MAX_PADS);
    }
}
