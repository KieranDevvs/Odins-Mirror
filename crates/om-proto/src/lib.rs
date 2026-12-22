//! Wire protocol shared by host and client.
//!
//! Transport layout (see `om-net`):
//! - one bidirectional QUIC stream for control: `ClientMsg` up, `HostMsg` down,
//!   each message length-prefixed (u32 LE) and postcard-encoded;
//! - one unidirectional QUIC stream per encoded video frame (host -> client),
//!   holding a `FrameHeader` followed by the raw bitstream. A late frame never
//!   blocks the next one (no head-of-line blocking between frames);
//! - one bidirectional QUIC stream per clipboard fetch, opened by either side
//!   when something the other copied is pasted: a `ClipRequest` up, then a
//!   `ClipReply` header and the bytes down (see `ClipOffer`);
//! - QUIC datagrams (unreliable, never held up by a lost packet): audio and
//!   video repair data down (see `FecHeader`), the viewer's mouse position and
//!   controllers up (see `Pointer` and `PadUpdate`).

use serde::{Deserialize, Serialize};

pub mod identity;

/// Wire protocol version. Bump it whenever messages change shape.
pub const PROTOCOL_VERSION: u32 = 15;
/// Oldest client protocol a host still accepts (raise when dropping support).
pub const MIN_PROTOCOL_VERSION: u32 = 15;
/// Stable across versions on purpose: version mismatches are reported by the
/// handshake below, with a readable reason, instead of failing TLS.
pub const ALPN: &[u8] = b"odins-mirror";

// ---------------------------------------------------------------- version handshake
//
// The very first bytes on the control stream, in both directions, use a
// layout that must NEVER change, so any two versions of the app can always
// tell each other "we're incompatible, and here's who needs to update":
//
//   client -> host:  "ODMR" | protocol u32 LE | app-version (u16 LE length + UTF-8)
//   host -> client:  "ODMR" | protocol u32 LE | app-version (...) | accepted u8 | reason (u16 len + UTF-8)

pub const HANDSHAKE_MAGIC: [u8; 4] = *b"ODMR";

/// This build's app version, e.g. "1.0.0".
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerVersion {
    pub protocol: u32,
    pub app_version: String,
}

impl PeerVersion {
    pub fn ours() -> Self {
        // Debug builds only: pretend to be another version, to test mismatches.
        #[cfg(debug_assertions)]
        if let Some(p) = std::env::var("ODINS_MIRROR_TEST_PROTOCOL").ok().and_then(|v| v.parse().ok()) {
            return Self { protocol: p, app_version: format!("test-protocol-{p}") };
        }
        Self { protocol: PROTOCOL_VERSION, app_version: APP_VERSION.to_string() }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandshakeReply {
    pub host: PeerVersion,
    pub accepted: bool,
    pub reason: String,
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    let b = &s.as_bytes()[..s.len().min(u16::MAX as usize)];
    out.extend_from_slice(&(b.len() as u16).to_le_bytes());
    out.extend_from_slice(b);
}

pub fn encode_hello_version(v: &PeerVersion) -> Vec<u8> {
    let mut out = HANDSHAKE_MAGIC.to_vec();
    out.extend_from_slice(&v.protocol.to_le_bytes());
    put_str(&mut out, &v.app_version);
    out
}

pub fn encode_handshake_reply(r: &HandshakeReply) -> Vec<u8> {
    let mut out = encode_hello_version(&r.host);
    out.push(r.accepted as u8);
    put_str(&mut out, &r.reason);
    out
}

fn take_str(b: &[u8]) -> Option<(String, &[u8])> {
    let len = u16::from_le_bytes(b.get(..2)?.try_into().ok()?) as usize;
    let s = b.get(2..2 + len)?;
    Some((String::from_utf8_lossy(s).into_owned(), &b[2 + len..]))
}

/// Parse a whole version frame (for transports that deliver complete messages).
/// `None`: not a version frame from any version of the app.
pub fn decode_hello_version(b: &[u8]) -> Option<(PeerVersion, &[u8])> {
    if b.get(..4)? != HANDSHAKE_MAGIC {
        return None;
    }
    let protocol = u32::from_le_bytes(b.get(4..8)?.try_into().ok()?);
    let (app_version, rest) = take_str(&b[8..])?;
    Some((PeerVersion { protocol, app_version }, rest))
}

pub fn decode_handshake_reply(b: &[u8]) -> Option<HandshakeReply> {
    let (host, rest) = decode_hello_version(b)?;
    let accepted = *rest.first()? == 1;
    let (reason, _) = take_str(&rest[1..])?;
    Some(HandshakeReply { host, accepted, reason })
}

/// Host side: is a client speaking `client` protocol acceptable? `Err` holds the
/// reason shown to the client.
pub fn check_client_version(client: &PeerVersion) -> Result<(), String> {
    let ours = PeerVersion::ours();
    if client.protocol > PROTOCOL_VERSION {
        Err(format!(
            "This host runs Odin's Mirror {} and your app is {}. The host needs updating before you can connect.",
            ours.app_version, client.app_version
        ))
    } else if client.protocol < MIN_PROTOCOL_VERSION {
        Err(format!(
            "This host runs Odin's Mirror {} and your app is {}. Update this app to connect.",
            ours.app_version, client.app_version
        ))
    } else {
        Ok(())
    }
}


/// Physical key, identified by its USB HID usage ID (keyboard page 0x07).
/// Platform-neutral: the client maps from its windowing toolkit, the host maps
/// to native scancodes when injecting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HidKey(pub u16);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum InputEvent {
    /// Absolute position, normalised to the streamed monitor: (0,0) top-left, (1,1) bottom-right.
    MouseMoveAbs { x: f32, y: f32 },
    /// Relative motion in host pixels (for games with pointer lock).
    MouseMoveRel { dx: i32, dy: i32 },
    MouseButton { button: MouseButton, pressed: bool },
    /// Scroll in "lines"; positive y = away from user, positive x = right.
    Scroll { dx: f32, dy: f32 },
    Key { key: HidKey, pressed: bool },
    /// Type this character, whatever the host's keyboard layout (for viewers
    /// with an on-screen keyboard, which has characters rather than keys).
    Text(char),
}

impl InputEvent {
    pub fn is_mouse(&self) -> bool {
        !matches!(self, InputEvent::Key { .. } | InputEvent::Text(_))
    }
}

/// The viewer's mouse, as running totals rather than individual moves: sent
/// as a datagram whenever it moves, so a lost update costs nothing (the next
/// one carries everything) and nothing waits for a lost packet to be resent.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Pointer {
    /// Goes up with every update; older (reordered) updates are ignored.
    pub seq: u32,
    /// Relative motion (game mode) since connecting, in mouse counts.
    pub rel_x: i64,
    pub rel_y: i64,
    /// The latest absolute position, normalised to the streamed monitor.
    pub abs: Option<(f32, f32)>,
    /// How many ordered events (`ClientMsg::Input` with a pointer) were sent
    /// before this update: the host applies it only after those, so a click
    /// never lands after the motion that followed it.
    pub after: u32,
    /// When the viewer sent it, on the host's clock as the viewer estimates
    /// it (0 = not known yet).
    pub sent_us: u64,
}

/// `[DATAGRAM_POINTER][postcard Pointer]`, viewer -> host.
pub const DATAGRAM_POINTER: u8 = 2;

pub fn pointer_datagram(p: &Pointer) -> Vec<u8> {
    let mut v = vec![DATAGRAM_POINTER];
    v.extend_from_slice(&encode(p).unwrap_or_default());
    v
}

pub fn parse_pointer_datagram(d: &[u8]) -> Option<Pointer> {
    match d.split_first() {
        Some((&DATAGRAM_POINTER, rest)) => decode(rest).ok(),
        _ => None,
    }
}

/// A controller, as an Xbox 360 one has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Pad {
    /// The buttons held, by the numbers below (Windows' own).
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    /// The sticks: (x, y), right and up positive.
    pub left: (i16, i16),
    pub right: (i16, i16),
}

impl Pad {
    pub const UP: u16 = 0x0001;
    pub const DOWN: u16 = 0x0002;
    pub const LEFT: u16 = 0x0004;
    pub const RIGHT: u16 = 0x0008;
    pub const START: u16 = 0x0010;
    pub const BACK: u16 = 0x0020;
    pub const LEFT_STICK: u16 = 0x0040;
    pub const RIGHT_STICK: u16 = 0x0080;
    pub const LB: u16 = 0x0100;
    pub const RB: u16 = 0x0200;
    pub const GUIDE: u16 = 0x0400;
    pub const A: u16 = 0x1000;
    pub const B: u16 = 0x2000;
    pub const X: u16 = 0x4000;
    pub const Y: u16 = 0x8000;
}

/// Controllers one viewer can have, and one host takes: what games can see.
pub const MAX_PADS: usize = 4;

/// One of the viewer's controllers, in full. Sent when it changes and
/// repeated a few times a second while it's connected. A host from before
/// controllers ignores it; one that knows them answers with
/// `HostMsg::Controller`, which is never sent to a viewer that hasn't sent
/// this (it may not know that message).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PadUpdate {
    /// Which one: 0..MAX_PADS.
    pub pad: u8,
    /// Goes up with every change; older ones are ignored.
    pub seq: u32,
    pub connected: bool,
    pub now: Pad,
}

/// `[DATAGRAM_PAD][postcard PadUpdate]`, viewer -> host.
pub const DATAGRAM_PAD: u8 = 4;

pub fn pad_datagram(p: &PadUpdate) -> Vec<u8> {
    let mut v = vec![DATAGRAM_PAD];
    v.extend_from_slice(&encode(p).unwrap_or_default());
    v
}

pub fn parse_pad_datagram(d: &[u8]) -> Option<PadUpdate> {
    match d.split_first() {
        Some((&DATAGRAM_PAD, rest)) => decode(rest).ok(),
        _ => None,
    }
}

/// How a viewer's controllers are doing at the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControllerState {
    /// Games there see it.
    Ready,
    /// The host's user has turned it off for this viewer.
    TurnedOff,
    /// Windows needs a driver for it that isn't installed.
    NoDriver,
    /// This kind of host can't have one.
    Unsupported,
    /// As many as games can see are in use already.
    Full,
    Failed,
}

/// Repair data for one video frame, host -> viewer:
/// `[DATAGRAM_FEC][postcard FecHeader][shard bytes]`. The frame's stream
/// bytes, cut into `data` shards of `shard` bytes (the last zero-padded),
/// have `recovery` Reed-Solomon recovery shards; this is number `index`.
/// With any `data` of the shards (stream or recovery) the frame can be
/// rebuilt without waiting for lost packets to be resent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FecHeader {
    /// The frame's QUIC stream (its index among the host's unidirectional streams).
    pub stream: u64,
    /// Bytes on the stream.
    pub len: u32,
    pub shard: u16,
    pub data: u16,
    pub recovery: u16,
    pub index: u16,
}

pub const DATAGRAM_FEC: u8 = 3;

pub fn fec_datagram(h: &FecHeader, shard: &[u8]) -> Vec<u8> {
    let mut v = vec![DATAGRAM_FEC];
    v.extend_from_slice(&encode(h).unwrap_or_default());
    v.extend_from_slice(shard);
    v
}

pub fn parse_fec_datagram(d: &[u8]) -> Option<(FecHeader, &[u8])> {
    match d.split_first() {
        Some((&DATAGRAM_FEC, rest)) => postcard::take_from_bytes::<FecHeader>(rest).ok(),
        _ => None,
    }
}

/// The host's mouse pointer image, sent once per shape before a
/// `HostMsg::Cursor` names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorShape {
    /// Same image, same id.
    pub id: u64,
    pub width: u32,
    pub height: u32,
    pub hot_x: u32,
    pub hot_y: u32,
    /// width * height * 4 bytes, straight (not premultiplied) alpha.
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Codec {
    H264,
    H265,
    Av1,
}

/// YCbCr matrix the host's encoder used for RGB->YUV. Sent by the host
/// because encoders don't reliably signal it in the bitstream (AMF uses
/// BT.709 but leaves it unspecified; NVENC's RGB path uses BT.601).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ColorMatrix {
    Bt601,
    Bt709,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColorInfo {
    pub matrix: ColorMatrix,
    /// true = 0..255, false = 16..235 (TV range).
    pub full_range: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorDesc {
    pub index: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

/// How a viewer proves it may connect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Auth {
    /// Direct connection by address: the person at the host decides.
    Direct,
    /// A friend introduced by the identity server: its one-time ticket, which
    /// proves to the host who they are (the host still decides).
    Ticket(String),
}

/// Something was copied on one side. Text travels here; an image or files
/// are only listed, and fetched (`ClipRequest`) when they're pasted.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ClipOffer {
    /// Changes with every copy; fetches name the copy they want.
    pub serial: u64,
    pub text: Option<String>,
    /// An image (PNG) of this many bytes.
    pub image: Option<u64>,
    /// Copied files and folders, folders' contents included, folders before
    /// what's in them.
    pub files: Vec<ClipFile>,
}

impl ClipOffer {
    pub fn is_empty(&self) -> bool {
        self.text.is_none() && self.image.is_none() && self.files.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipFile {
    /// Relative to where it was copied from, '/'-separated ("photos/a.jpg").
    pub path: String,
    pub dir: bool,
    pub size: u64,
    /// Last change, Windows FILETIME (100 ns since 1601); 0 if unknown.
    pub modified: u64,
}

/// Text longer than this isn't shared (it goes in a control message).
pub const MAX_CLIP_TEXT: usize = 1 << 20;
/// Copies of more files and folders than this aren't shared.
pub const MAX_CLIP_FILES: usize = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipItem {
    Image,
    /// Index into `ClipOffer::files`.
    File(u32),
}

/// First (and only) message from the side fetching, on a new bidirectional stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipRequest {
    pub serial: u64,
    pub item: ClipItem,
}

/// The answer, then (if `Ok`) exactly `len` bytes, then the stream ends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipReply {
    Ok { len: u64 },
    /// Copied over since, not allowed, or unreadable.
    Refused { reason: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ClientMsg {
    /// First message on the control stream. Travels inside TLS.
    Hello { version: u32, name: String, auth: Auth },
    /// A click, wheel turn or key. Mouse movement goes in `Pointer` datagrams;
    /// `pointer` (desktop mode clicks and wheel turns) is where the mouse was,
    /// applied first, and makes this an ordered event (see `Pointer::after`).
    Input { ev: InputEvent, pointer: Option<Pointer> },
    /// Decoder lost sync (dropped or corrupt frame); ask for an IDR frame.
    RequestKeyframe,
    Ping { nonce: u64 },
    /// Switch this client's view to another host monitor.
    SelectMonitor { index: u32 },
    /// Press Ctrl+Alt+Del on the host (if it allows it; see `HostMsg::Access`).
    SecureAttention,
    /// Something was copied on the viewer (only if `HostMsg::Clipboard`
    /// allows sending).
    Clipboard(ClipOffer),
    /// First message, instead of `Hello`: ask to be trusted from now on. The
    /// person at the host decides, comparing the pairing code on both screens.
    /// `AwaitingApproval`, then `Trusted` or `Bye` follow.
    ///
    /// The message only asks. *Who* is trusted is the certificate this
    /// connection proved its key to, never anything in a message.
    Pair { name: String },
    /// First message, instead of `Hello`: send commands without watching.
    /// Trusted devices only: `Status` follows, or `Bye` for anyone else
    /// (nobody is asked).
    Control,
    /// After `Control`. `CommandResult` follows each.
    Command(HostCommand),
    /// Press one of a phone's own buttons (`HostKind::Phone` only).
    PhoneButton(PhoneButton),
}

/// What kind of host this is. A phone has one screen, touch instead of a
/// mouse, and can't be put to sleep, turned off or woken from elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum HostKind {
    #[default]
    Computer,
    Phone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PhoneButton {
    Back,
    Home,
    Recents,
    Notifications,
}

/// `HostMsg::Bye` reason for `ClientMsg::Control` from a device that isn't trusted.
pub const NOT_TRUSTED: &str = "this computer doesn't trust this device";
/// Reason the connection closes with when trust is taken away while it's open.
pub const REVOKED: &str = "the host no longer trusts this device";

/// What a trusted device can tell the host to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostCommand {
    Sleep,
    /// `force`: close programs even if they have unsaved work.
    Shutdown { force: bool },
    Restart { force: bool },
    Lock,
    /// Screens off until someone uses the computer.
    ScreensOff,
    Display(DisplayMode),
}

/// The choices of Windows key + P.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DisplayMode {
    PcOnly,
    Duplicate,
    Extend,
    SecondOnly,
}

/// The host, as a trusted device sees it without watching.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostStatus {
    pub kind: HostKind,
    pub host_name: String,
    pub monitors: Vec<MonitorDesc>,
    pub viewers: u32,
    pub can_sleep: bool,
    /// Turning off and restarting.
    pub can_turn_off: bool,
    pub can_lock: bool,
    pub can_blank: bool,
    /// None where the displays can't be switched.
    pub display: Option<DisplayMode>,
    /// Network adapters, to wake the computer with (Wake-on-LAN).
    pub wake: Vec<[u8; 6]>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum HostMsg {
    /// The viewer's password or ticket checked out; the person at the host is
    /// now being asked to allow it. `Welcome` or `Bye` follows.
    AwaitingApproval,
    Welcome { version: u32, host_name: String, kind: HostKind },
    /// Monitors this client may pick from (sent after Welcome and whenever it changes).
    Monitors { list: Vec<MonitorDesc> },
    /// A (new) video stream is starting. Sent after Welcome and after every
    /// monitor switch; frames carry `stream_id` so stale ones can be dropped.
    Stream {
        stream_id: u32,
        monitor: u32,
        codec: Codec,
        color: ColorInfo,
        width: u32,
        height: u32,
        fps: u32,
    },
    /// Whether audio datagrams will follow (host may have audio disabled).
    Audio { enabled: bool },
    /// The host's own user is moving their mouse; remote mouse input is being
    /// ignored until they stop. Clients should show an indicator.
    InputLock { locked: bool },
    /// What this viewer may do beyond ordinary input. Sent after Welcome and
    /// whenever the host changes it.
    Access {
        /// Windows key, Alt+Tab, Ctrl+Esc, Alt+F4… go to the host.
        system_keys: bool,
        /// `ClientMsg::SecureAttention` is honoured.
        ctrl_alt_del: bool,
        /// The host can't be controlled at all: a phone whose user hasn't
        /// turned that on.
        view_only: bool,
    },
    /// Which way the clipboard is shared with this viewer. Sent after
    /// Welcome and whenever the host changes it.
    ClipboardAccess {
        /// The host's copies come to the viewer.
        to_viewer: bool,
        /// The viewer's copies go to the host.
        from_viewer: bool,
        /// Copied files too (sent when pasted).
        files: bool,
    },
    /// Something was copied on the host.
    Clipboard(ClipOffer),
    /// `host_us`: the host's clock (same as `FrameHeader::capture_us`), so the
    /// viewer can line up the clocks and measure capture-to-display latency.
    Pong { nonce: u64, host_us: u64 },
    /// How this viewer's mouse is arriving, every couple of seconds while it moves.
    InputStats {
        /// Average time from the viewer sending a mouse update to the host
        /// getting it, in microseconds (0 = not known).
        delay_us: u32,
        /// Times mouse updates arrived 25+ ms further apart than they were
        /// sent (held up on the way), and the worst such hold-up.
        stalls: u32,
        worst_stall_ms: u32,
    },
    /// The host's pointer image (sent before the first `Cursor` that uses it).
    CursorShape(CursorShape),
    /// The host's pointer. Hidden means a game (or app) has taken the mouse:
    /// the viewer switches to relative mouse (game mode). (x, y) is normalised
    /// to the streamed monitor and may lie outside it.
    Cursor { visible: bool, shape: u64, x: f32, y: f32 },
    /// What the host lets this viewer control (switched per viewer at the
    /// host; both on when connecting). Input that isn't allowed is ignored.
    InputAccess { keyboard: bool, mouse: bool },
    Bye { reason: String },
    /// Answer to `ClientMsg::Pair`: this device is trusted now.
    Trusted { host_name: String },
    /// Answer to `ClientMsg::Control`.
    Status(HostStatus),
    /// Answer to `ClientMsg::Command`. Sleeping, turning off and restarting
    /// are answered just before they happen.
    CommandResult(Result<(), String>),
    /// How the viewer's controllers are doing (see `PadUpdate`).
    Controller(ControllerState),
    /// Shake one of the viewer's controllers, until the next of these: the
    /// strong (left) and weak motor, 0..=255.
    Rumble { pad: u8, strong: u8, weak: u8 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameHeader {
    pub stream_id: u32,
    pub seq: u64,
    /// When the host captured this frame, in microseconds on the host's clock
    /// (see `HostMsg::Pong`).
    pub capture_us: u64,
    pub keyframe: bool,
    pub width: u32,
    pub height: u32,
}

/// Audio: 48 kHz stereo Opus, 10 ms per packet, one QUIC datagram each:
/// `[DATAGRAM_AUDIO][seq: u32 LE][opus bytes]`.
pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: usize = 2;
pub const AUDIO_FRAME_SAMPLES: usize = 480;
pub const DATAGRAM_AUDIO: u8 = 1;

pub fn audio_datagram(seq: u32, opus: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(5 + opus.len());
    v.push(DATAGRAM_AUDIO);
    v.extend_from_slice(&seq.to_le_bytes());
    v.extend_from_slice(opus);
    v
}

/// Returns (seq, opus payload) for an audio datagram.
pub fn parse_audio_datagram(d: &[u8]) -> Option<(u32, &[u8])> {
    if d.len() < 5 || d[0] != DATAGRAM_AUDIO {
        return None;
    }
    Some((u32::from_le_bytes([d[1], d[2], d[3], d[4]]), &d[5..]))
}
#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    #[error("encode/decode: {0}")]
    Postcard(#[from] postcard::Error),
    #[error("message too large: {0} bytes")]
    TooLarge(usize),
}

/// Cap control messages so a bad peer can't make us allocate GBs. Room for
/// copied text and a long file list.
pub const MAX_CONTROL_MSG: usize = 4 * 1024 * 1024;

pub fn encode<T: Serialize>(msg: &T) -> Result<Vec<u8>, ProtoError> {
    Ok(postcard::to_allocvec(msg)?)
}

pub fn decode<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, ProtoError> {
    Ok(postcard::from_bytes(bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_client_msg() {
        let m = ClientMsg::Input { ev: InputEvent::Scroll { dx: 0.0, dy: 1.0 }, pointer: Some(Pointer::default()) };
        let b = encode(&m).unwrap();
        assert_eq!(decode::<ClientMsg>(&b).unwrap(), m);
    }

    #[test]
    fn pointer_datagram_roundtrip() {
        let p = Pointer { seq: 7, rel_x: -12, rel_y: 99_000, abs: Some((0.5, 0.25)), after: 3, sent_us: 1234 };
        let d = pointer_datagram(&p);
        assert_eq!(parse_pointer_datagram(&d), Some(p));
        assert_eq!(parse_pointer_datagram(&audio_datagram(1, &[1])), None);
        assert!(d.len() < 40, "small enough to send every millisecond");
    }

    #[test]
    fn pad_datagram_roundtrip() {
        let now = Pad { buttons: Pad::A | Pad::Y, left_trigger: 255, right_trigger: 1, left: (i16::MIN, i16::MAX), right: (0, -5) };
        let u = PadUpdate { pad: 3, seq: 9, connected: true, now };
        let d = pad_datagram(&u);
        assert_eq!(parse_pad_datagram(&d), Some(u));
        assert_eq!(parse_pointer_datagram(&d), None, "older hosts ignore it");
    }

    #[test]
    fn fec_datagram_roundtrip() {
        let h = FecHeader { stream: 300, len: 5000, shard: 1100, data: 5, recovery: 1, index: 0 };
        let d = fec_datagram(&h, &[7; 1100]);
        let (back, shard) = parse_fec_datagram(&d).unwrap();
        assert_eq!((back, shard.len()), (h, 1100));
        assert!(parse_fec_datagram(&audio_datagram(1, &[1])).is_none());
    }

    #[test]
    fn handshake_layout_is_frozen() {
        // These bytes must never change: every past and future version relies on them.
        let v = PeerVersion { protocol: 4, app_version: "0.1.0".into() };
        assert_eq!(encode_hello_version(&v), b"ODMR\x04\x00\x00\x00\x05\x000.1.0");
        let r = HandshakeReply { host: v, accepted: false, reason: "no".into() };
        assert_eq!(encode_handshake_reply(&r), b"ODMR\x04\x00\x00\x00\x05\x000.1.0\x00\x02\x00no");
        assert_eq!(decode_handshake_reply(&encode_handshake_reply(&r)), Some(r.clone()));
        assert_eq!(decode_hello_version(&encode_hello_version(&r.host)).map(|(v, _)| v), Some(r.host));
        assert_eq!(decode_hello_version(b"HTTP/1.1 200"), None);
        assert_eq!(decode_handshake_reply(b"ODMR\x04\x00"), None);
    }

    #[test]
    fn version_rules() {
        let me = PeerVersion::ours();
        assert!(check_client_version(&me).is_ok());
        let newer = PeerVersion { protocol: PROTOCOL_VERSION + 1, app_version: "9.9.9".into() };
        assert!(check_client_version(&newer).unwrap_err().contains("host needs updating"));
        let older = PeerVersion { protocol: MIN_PROTOCOL_VERSION - 1, app_version: "0.0.1".into() };
        assert!(check_client_version(&older).unwrap_err().contains("Update this app"));
    }

    #[test]
    fn audio_datagram_roundtrip() {
        let d = audio_datagram(77, &[1, 2, 3]);
        assert_eq!(parse_audio_datagram(&d), Some((77, &[1u8, 2, 3][..])));
        assert_eq!(parse_audio_datagram(&[9, 0, 0, 0, 0]), None);
    }

    #[test]
    fn roundtrip_clipboard() {
        let offer = ClipOffer {
            serial: 3,
            text: Some("hi".into()),
            image: None,
            files: vec![ClipFile { path: "a/b.txt".into(), dir: false, size: 5, modified: 1 }],
        };
        let m = HostMsg::Clipboard(offer.clone());
        assert_eq!(decode::<HostMsg>(&encode(&m).unwrap()).unwrap(), m);
        assert!(!offer.is_empty() && ClipOffer::default().is_empty());
        let r = ClipRequest { serial: 3, item: ClipItem::File(0) };
        assert_eq!(decode::<ClipRequest>(&encode(&r).unwrap()).unwrap(), r);
    }

    #[test]
    fn roundtrip_frame_header() {
        let h = FrameHeader { stream_id: 2, seq: 9, capture_us: 123, keyframe: true, width: 1920, height: 1080 };
        assert_eq!(decode::<FrameHeader>(&encode(&h).unwrap()).unwrap(), h);
    }
}
