//! Accounts and friendships. Small enough to live in memory: the whole
//! database is a map of users, saved as one postcard file (written to a
//! temporary file and renamed, so a crash never leaves it half-written).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const MAGIC: &[u8; 4] = b"OMID";
const FORMAT: u32 = 1;
/// Sign-ins unused for this long expire.
const TOKEN_TTL_SECS: u64 = 180 * 24 * 3600;
/// Devices signed in per account.
const MAX_TOKENS: usize = 20;
pub const MAX_FRIENDS: usize = 500;
pub const MAX_PENDING: usize = 100;

pub type TokenHash = [u8; 32];

#[derive(Serialize, Deserialize, Default)]
pub struct Db {
    pub users: BTreeMap<String, User>,
    /// Token hash -> username. Rebuilt on load, never saved.
    #[serde(skip)]
    tokens: HashMap<TokenHash, String>,
}

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct User {
    /// Argon2id PHC string.
    pub hash: String,
    pub created: u64,
    pub friends: BTreeSet<String>,
    /// Requests others sent us.
    pub incoming: BTreeSet<String>,
    /// Requests we sent.
    pub outgoing: BTreeSet<String>,
    pub tokens: Vec<Token>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Token {
    /// SHA-256 of the token: a stolen database file can't be used to sign in.
    pub hash: TokenHash,
    pub last_used: u64,
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn hash_token(token: &str) -> TokenHash {
    Sha256::digest(token.as_bytes()).into()
}

pub fn random_hex(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    getrandom::fill(&mut b).expect("OS random numbers");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

impl Db {
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        };
        if bytes.len() < 8 || &bytes[..4] != MAGIC {
            bail!("{} is not an identity database", path.display());
        }
        let format = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        if format != FORMAT {
            bail!("{} has format {format}; this server reads {FORMAT}", path.display());
        }
        let mut db: Db = postcard::from_bytes(&bytes[8..]).context("decode database")?;
        let cutoff = now().saturating_sub(TOKEN_TTL_SECS);
        for (name, u) in db.users.iter_mut() {
            u.tokens.retain(|t| t.last_used >= cutoff);
            for t in &u.tokens {
                db.tokens.insert(t.hash, name.clone());
            }
        }
        Ok(db)
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut out = MAGIC.to_vec();
        out.extend_from_slice(&FORMAT.to_le_bytes());
        out.extend_from_slice(&postcard::to_allocvec(self)?);
        Ok(out)
    }

    pub fn create_user(&mut self, name: &str, hash: String) -> bool {
        if self.users.contains_key(name) {
            return false;
        }
        self.users.insert(name.to_string(), User { hash, created: now(), ..Default::default() });
        true
    }

    /// New sign-in token for `name` (the oldest is dropped past the limit).
    pub fn issue_token(&mut self, name: &str) -> String {
        let token = random_hex(32);
        let hash = hash_token(&token);
        if let Some(u) = self.users.get_mut(name) {
            if u.tokens.len() >= MAX_TOKENS {
                u.tokens.sort_by_key(|t| std::cmp::Reverse(t.last_used));
                for old in u.tokens.drain(MAX_TOKENS - 1..) {
                    self.tokens.remove(&old.hash);
                }
            }
            u.tokens.push(Token { hash, last_used: now() });
            self.tokens.insert(hash, name.to_string());
        }
        token
    }

    /// The user a token belongs to (refreshing its expiry).
    pub fn resume(&mut self, token: &str) -> Option<String> {
        let hash = hash_token(token);
        let name = self.tokens.get(&hash)?.clone();
        let t = self.users.get_mut(&name)?.tokens.iter_mut().find(|t| t.hash == hash)?;
        t.last_used = now();
        Some(name)
    }

    pub fn revoke(&mut self, name: &str, hash: &TokenHash) {
        self.tokens.remove(hash);
        if let Some(u) = self.users.get_mut(name) {
            u.tokens.retain(|t| &t.hash != hash);
        }
    }

    pub fn are_friends(&self, a: &str, b: &str) -> bool {
        self.users.get(a).is_some_and(|u| u.friends.contains(b))
    }

    /// Ask `to` to be friends with `from`, or accept if `to` already asked.
    pub fn add_friend(&mut self, from: &str, to: &str) -> Result<FriendOutcome, String> {
        if from == to {
            return Err("You can't add yourself.".into());
        }
        if !self.users.contains_key(to) {
            return Err(format!("There's no one called '{to}' on this server."));
        }
        let me = &self.users[from];
        if me.friends.contains(to) {
            return Err(format!("You and {to} are already friends."));
        }
        if me.friends.len() >= MAX_FRIENDS {
            return Err("You've reached the friend limit.".into());
        }
        if me.incoming.contains(to) {
            let (a, b) = (from.to_string(), to.to_string());
            let u = self.users.get_mut(&a).unwrap();
            u.incoming.remove(&b);
            u.outgoing.remove(&b);
            u.friends.insert(b.clone());
            let v = self.users.get_mut(&b).unwrap();
            v.incoming.remove(&a);
            v.outgoing.remove(&a);
            v.friends.insert(a);
            return Ok(FriendOutcome::NowFriends);
        }
        if me.outgoing.contains(to) {
            return Err(format!("You've already asked {to}."));
        }
        if me.outgoing.len() >= MAX_PENDING || self.users[to].incoming.len() >= MAX_PENDING {
            return Err("Too many friend requests are waiting.".into());
        }
        self.users.get_mut(from).unwrap().outgoing.insert(to.to_string());
        self.users.get_mut(to).unwrap().incoming.insert(from.to_string());
        Ok(FriendOutcome::Requested)
    }

    /// Unfriend, decline or cancel: whatever links the two.
    pub fn remove_friend(&mut self, a: &str, b: &str) -> bool {
        let mut changed = false;
        for (x, y) in [(a, b), (b, a)] {
            if let Some(u) = self.users.get_mut(x) {
                changed |= u.friends.remove(y) | u.incoming.remove(y) | u.outgoing.remove(y);
            }
        }
        changed
    }
}

#[derive(Debug, PartialEq)]
pub enum FriendOutcome {
    Requested,
    NowFriends,
}

/// Write the encoded database atomically.
pub fn write_atomic(path: &PathBuf, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replace {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Db {
        let mut d = Db::default();
        for n in ["odin", "thor", "loki"] {
            d.create_user(n, "x".into());
        }
        d
    }

    #[test]
    fn friend_requests() {
        let mut d = db();
        assert_eq!(d.add_friend("odin", "thor"), Ok(FriendOutcome::Requested));
        assert!(d.add_friend("odin", "thor").is_err()); // already asked
        assert!(!d.are_friends("odin", "thor"));
        assert_eq!(d.add_friend("thor", "odin"), Ok(FriendOutcome::NowFriends));
        assert!(d.are_friends("odin", "thor") && d.are_friends("thor", "odin"));
        assert!(d.users["odin"].outgoing.is_empty() && d.users["thor"].incoming.is_empty());
        assert!(d.add_friend("odin", "nobody").is_err());
        assert!(d.add_friend("odin", "odin").is_err());
        assert!(d.remove_friend("thor", "odin"));
        assert!(!d.are_friends("odin", "thor"));
    }

    #[test]
    fn tokens_survive_reload_and_revoke() {
        let mut d = db();
        let t = d.issue_token("odin");
        assert_eq!(d.resume(&t).as_deref(), Some("odin"));
        let dir = std::env::temp_dir().join(format!("om-id-test-{}", random_hex(4)));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("db.bin");
        write_atomic(&path, &d.encode().unwrap()).unwrap();
        let mut d2 = Db::load(&path).unwrap();
        assert_eq!(d2.resume(&t).as_deref(), Some("odin"));
        d2.revoke("odin", &hash_token(&t));
        assert_eq!(d2.resume(&t), None);
        assert_eq!(d2.resume("not-a-token"), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn token_limit() {
        let mut d = db();
        let first = d.issue_token("odin");
        for _ in 0..MAX_TOKENS {
            d.issue_token("odin");
        }
        assert_eq!(d.users["odin"].tokens.len(), MAX_TOKENS);
        assert_eq!(d.tokens.len(), MAX_TOKENS);
        let _ = first;
    }
}
