//! Friends, for both apps: signing in to an identity server ([`account`]),
//! being there for friends while sharing ([`presence`]), reaching a friend's
//! device ([`route`]) and having the router let others in ([`upnp`]).
//!
//! The server only introduces people: video, sound and input go straight
//! between their devices.

pub mod account;
mod natpmp;
pub mod presence;
pub mod route;
pub mod upnp;

use om_proto::identity::{FriendList, Machine};
use serde::{Deserialize, Serialize};

/// A friend's device by name: the identity server's number for it changes
/// every time it reconnects.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Via {
    pub friend: String,
    pub name: String,
}

impl Via {
    /// It, if it's being shared right now.
    pub fn find(&self, list: &FriendList) -> Option<Machine> {
        let f = list.friends.iter().find(|f| f.online && f.username == self.friend)?;
        // Two with the same name can't be told apart.
        let mut same = f.machines.iter().filter(|m| m.name == self.name);
        same.next().filter(|_| same.next().is_none()).cloned()
    }
}

/// Add `port` unless `address` already has one.
pub fn with_port(address: &str, port: u16) -> String {
    let a = address.trim();
    let has_port = match a.rfind(':') {
        Some(i) if a.starts_with('[') => a[..i].ends_with(']'),
        Some(i) => a[..i].find(':').is_none() && a[i + 1..].parse::<u16>().is_ok(),
        None => false,
    };
    if has_port || a.is_empty() {
        a.to_string()
    } else if a.contains(':') && !a.starts_with('[') {
        format!("[{a}]:{port}") // bare IPv6
    } else {
        format!("{a}:{port}")
    }
}
