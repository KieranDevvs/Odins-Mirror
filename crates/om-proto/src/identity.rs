//! Identity server protocol: accounts, friends, presence, and introductions
//! so friends can connect without knowing each other's IP address.
//!
//! Transport: a WebSocket (`wss://<server>/v1`), so the server can sit behind
//! an HTTPS proxy such as Cloudflare and never expose its own address. Each
//! binary WebSocket message is one postcard-encoded message. The first one in
//! each direction is the frozen version frame from the crate root, carrying
//! [`ID_PROTOCOL_VERSION`]; then `IdRequest`s go up and `IdEvent`s come down.
//!
//! The server never sees the computers' UDP traffic, so it can't learn where
//! friends should send packets. Each computer finds its own public UDP address
//! by asking a STUN server **from its streaming socket** (see `om_net::nat`):
//! 1. A sharing host advertises its machine with [`IdRequest::Hosting`],
//!    including that public address, and keeps it fresh.
//! 2. A viewer finds its public address the same way and sends
//!    [`IdRequest::Reach`] with it and its other ones (IPv6, its own network).
//! 3. The server sends the host [`IdEvent::Incoming`] (the viewer's public
//!    address and a one-time ticket), [`IdEvent::AlsoFrom`] (the others) and the
//!    viewer [`IdEvent::Route`] (the host's candidate addresses, certificate
//!    fingerprint and the ticket). Addresses only ever go to friends, and only
//!    when they connect. A host that turns out to be gone is a `Notice`.
//! 4. Both sides send packets to each other at once, which opens both routers
//!    (UDP hole punching). The viewer presents the ticket instead of a password.

use std::net::{IpAddr, SocketAddr};

use serde::{Deserialize, Serialize};

/// Bump whenever identity messages change shape. 3 added recovering accounts
/// and changing passwords, 4 an account's own devices, at the end of both
/// lists: older apps skip what they don't know, so they still work with a newer
/// server. 5 added connecting by name and from several addresses.
pub const ID_PROTOCOL_VERSION: u32 = 5;
pub const MIN_ID_PROTOCOL_VERSION: u32 = 2;
/// WebSocket path on the server.
pub const ID_PATH: &str = "/v1";
/// Port the server listens on when not behind a proxy (plain `ws://`, for
/// local testing or a reverse proxy on the same machine).
pub const DEFAULT_ID_PORT: u16 = 47900;
pub const USERNAME_MIN: usize = 3;
pub const USERNAME_MAX: usize = 20;
pub const PASSWORD_MIN: usize = 8;
pub const PASSWORD_MAX: usize = 256;
/// Letters and digits in a recovery code, without those that look alike: 100
/// random bits.
pub const CODE_LEN: usize = 20;
pub const CODE_CHARS: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IdRequest {
    Register { username: String, password: String },
    Login { username: String, password: String },
    /// Sign in with a token from an earlier Register/Login.
    Resume { token: String },
    /// Revoke this connection's token.
    Logout,
    /// Send a friend request, or accept theirs if they already sent one.
    AddFriend { username: String },
    /// Unfriend, decline their request, or cancel ours.
    RemoveFriend { username: String },
    /// Advertise this connection's machine as hosting (or stop, with `None`).
    Hosting(Option<HostAd>),
    /// Ask to be introduced to a friend's machine, or another of our own. `from` is this viewer's
    /// public UDP address (from STUN), passed to the host so it can open its router.
    Connect { username: String, machine: u64, from: Option<SocketAddr> },
    /// Instead of signing in: set a new password with a recovery code, or a
    /// reset code from whoever runs the server. Signs every device out.
    Recover { username: String, code: String, password: String },
    /// Signs the other devices out.
    ChangePassword { old: String, new: String },
    /// Answered with `RecoveryCode`. The one before keeps working until the new
    /// one is confirmed, so one that's never seen or kept locks nobody out.
    NewRecoveryCode { password: String },
    /// The person has kept the code.
    ConfirmRecoveryCode { code: String },
    /// What this device is called, for the account's other devices. Whoever
    /// says so is told about those (`MyDevices`), now and when they change.
    Here { name: String },
    /// `Connect`, for a machine that may have reconnected since it was listed:
    /// if there's no `machine` any more, the one with this name is meant.
    /// `from`: every address this viewer may send from, its public one first.
    Reach { username: String, machine: u64, name: String, from: Vec<SocketAddr> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostAd {
    pub name: String,
    pub fingerprint: String,
    /// Addresses on the host's own network, for friends behind the same router.
    pub lan: Vec<SocketAddr>,
    /// Public address of the sharing socket, as a STUN server saw it.
    pub public: Option<SocketAddr>,
    /// Address the router forwards to the host (UPnP), if any.
    pub forwarded: Option<SocketAddr>,
    pub accepts_friends: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IdEvent {
    /// Signed in. `token` is set after Register/Login: keep it to sign in
    /// next time without the password.
    SignedIn { username: String, token: Option<String> },
    /// Sign-in refused; the server closes the connection after this.
    Refused { reason: String },
    /// The full friend list; sent after sign-in and whenever it changes.
    Friends(FriendList),
    /// A request failed (e.g. no such user); the connection stays up.
    Notice { message: String },
    /// Answer to `Connect`: try these addresses, expect this certificate,
    /// and present the ticket.
    Route { ticket: String, fingerprint: String, host_name: String, candidates: Vec<SocketAddr> },
    /// To a hosting connection: a friend is about to connect from `addr`.
    Incoming { ticket: String, from: String, addr: Option<SocketAddr> },
    /// Answer to `Logout`; or this device was signed out from elsewhere (a
    /// `Notice` before it says why).
    SignedOut,
    /// After signing in, and when it changes.
    AccountInfo { has_recovery: bool },
    /// Shown once; the server only keeps its hash.
    RecoveryCode { code: String },
    PasswordChanged,
    /// Changing the password or making a code didn't work.
    AccountRefused { reason: String },
    /// The account's other devices that are online.
    MyDevices(Vec<MyDevice>),
    /// After `Incoming`: other addresses the friend may connect from.
    AlsoFrom { addrs: Vec<SocketAddr> },
}

/// Another device signed in to the same account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MyDevice {
    pub name: String,
    /// While it's being shared.
    pub shared: Option<MyShared>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MyShared {
    /// For `Connect`.
    pub machine: u64,
    /// Tells whether it's one that's known by its address already.
    pub fingerprint: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FriendList {
    pub friends: Vec<Friend>,
    /// People who asked to be our friend.
    pub incoming: Vec<String>,
    /// People we asked.
    pub outgoing: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Friend {
    pub username: String,
    pub online: bool,
    /// Machines this friend is sharing right now.
    pub machines: Vec<Machine>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Machine {
    pub id: u64,
    pub name: String,
    pub accepts_friends: bool,
}

/// Reachable from anywhere, as far as the address itself says: not one that
/// only means something on its own network (or behind a provider's shared NAT).
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            let shared = o[0] == 100 && (64..128).contains(&o[1]);
            !(v4.is_private() || v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() || shared)
        }
        // Everything handed out so far is in 2000::/3.
        IpAddr::V6(v6) => v6.segments()[0] & 0xe000 == 0x2000,
    }
}

/// Usernames are case-insensitive: compare and store `normalise_username`.
pub fn normalise_username(s: &str) -> String {
    s.trim().to_ascii_lowercase()
}

/// A recovery or reset code as it's hashed, however it was typed.
pub fn normalise_code(s: &str) -> String {
    s.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_uppercase()).collect()
}

/// In groups of four, to read and type.
pub fn show_code(code: &str) -> String {
    code.as_bytes().chunks(4).map(String::from_utf8_lossy).collect::<Vec<_>>().join("-")
}

/// `Err` is a reason fit to show the user.
pub fn check_username(s: &str) -> Result<(), String> {
    let n = s.chars().count();
    if !(USERNAME_MIN..=USERNAME_MAX).contains(&n) {
        return Err(format!("Usernames are {USERNAME_MIN} to {USERNAME_MAX} characters."));
    }
    if !s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-' | '.')) {
        return Err("Usernames may only use letters, digits, '_', '-' and '.'.".into());
    }
    Ok(())
}

pub fn check_password(s: &str) -> Result<(), String> {
    match s.len() {
        n if n < PASSWORD_MIN => Err(format!("Passwords need at least {PASSWORD_MIN} characters.")),
        n if n > PASSWORD_MAX => Err("That password is too long.".into()),
        _ => Ok(()),
    }
}

/// Server side: is a client speaking `client` identity protocol acceptable?
pub fn check_id_client_version(client: &crate::PeerVersion) -> Result<(), String> {
    if client.protocol > ID_PROTOCOL_VERSION {
        Err(format!(
            "This identity server runs Odin's Mirror {} and your app is {}. The server needs updating.",
            crate::APP_VERSION,
            client.app_version
        ))
    } else if client.protocol < MIN_ID_PROTOCOL_VERSION {
        Err(format!(
            "This identity server runs Odin's Mirror {} and your app is {}. Update the app to sign in.",
            crate::APP_VERSION,
            client.app_version
        ))
    } else {
        Ok(())
    }
}

pub fn our_id_version() -> crate::PeerVersion {
    crate::PeerVersion { protocol: ID_PROTOCOL_VERSION, app_version: crate::APP_VERSION.to_string() }
}

/// What apps say they speak: the oldest that will do, as servers refuse newer
/// ones. The server's answer says what it can do.
pub fn our_id_client_version() -> crate::PeerVersion {
    crate::PeerVersion { protocol: MIN_ID_PROTOCOL_VERSION, app_version: crate::APP_VERSION.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usernames() {
        assert!(check_username("odin").is_ok());
        assert!(check_username("a.b-c_9").is_ok());
        assert!(check_username("ab").is_err());
        assert!(check_username("Odin").is_err()); // callers normalise first
        assert!(check_username("odin smith").is_err());
        assert_eq!(normalise_username("  Odin "), "odin");
    }

    #[test]
    fn public_addresses() {
        for yes in ["81.2.69.160", "100.128.0.1", "2a00:1450::1"] {
            assert!(is_public(yes.parse().unwrap()), "{yes}");
        }
        for no in ["192.168.1.1", "10.0.0.1", "100.72.1.1", "127.0.0.1", "fd00::1", "fe80::1", "::1"] {
            assert!(!is_public(no.parse().unwrap()), "{no}");
        }
    }

    #[test]
    fn codes() {
        let code = "ABCDEFGH23456789JKLM";
        assert_eq!(show_code(code), "ABCD-EFGH-2345-6789-JKLM");
        assert_eq!(normalise_code(" abcd efgh-2345 6789–jklm\n"), code);
    }

    /// Apps and servers of version 2 are still out there.
    #[test]
    fn what_was_there_before_stays_the_same() {
        assert_eq!(crate::encode(&IdRequest::Logout).unwrap(), [3]);
        assert_eq!(crate::encode(&IdRequest::Hosting(None)).unwrap(), [6, 0]);
        assert_eq!(crate::encode(&IdEvent::SignedOut).unwrap(), [6]);
        assert_eq!(crate::encode(&IdRequest::Here { name: String::new() }).unwrap(), [12, 0]);
        assert_eq!(crate::encode(&IdEvent::MyDevices(vec![])).unwrap(), [11, 0]);
        assert_eq!(crate::encode(&IdRequest::Reach { username: String::new(), machine: 0, name: String::new(), from: vec![] }).unwrap(), [13, 0, 0, 0, 0]);
        assert_eq!(crate::encode(&IdEvent::AlsoFrom { addrs: vec![] }).unwrap(), [12, 0]);
        assert!(check_id_client_version(&crate::PeerVersion { protocol: 2, app_version: String::new() }).is_ok());
    }

    #[test]
    fn roundtrip() {
        let e = IdEvent::Friends(FriendList {
            friends: vec![Friend {
                username: "thor".into(),
                online: true,
                machines: vec![Machine { id: 7, name: "PC".into(), accepts_friends: true }],
            }],
            incoming: vec!["loki".into()],
            outgoing: vec![],
        });
        assert_eq!(crate::decode::<IdEvent>(&crate::encode(&e).unwrap()).unwrap(), e);
    }
}
