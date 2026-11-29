//! Release signatures for Odin's Mirror: each release's program carries an
//! Ed25519 signature made with the project's private key, which lives only in
//! the repo's `ODINS_MIRROR_SIGNING_KEY` secret (and the maintainer's password
//! manager). The public key is built in here.
//!
//! - The app's system helper trusts any signed release, not just its own
//!   exact file, so updating the app doesn't mean reinstalling the helper.
//! - The app's updater refuses an unsigned download once it is signed itself.
//! - The `om-sign` program signs release files (in the "Sign release"
//!   workflow) and checks them.
//!
//! The signature is appended to the end of the file: `[program][signature:
//! 64][MAGIC: 8]`, signing SHA-256 of the program part. Windows and Linux
//! ignore data after the program; copies and downloads keep it.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::{bail, Context, Result};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};

/// The release public key (`om-sign keygen` made the pair).
pub const PUBLIC_KEY: [u8; 32] = [19, 192, 208, 173, 186, 32, 43, 57, 15, 38, 7, 187, 19, 221, 1, 130, 5, 242, 252, 129, 35, 185, 98, 168, 225, 93, 12, 153, 196, 133, 77, 196];

const MAGIC: &[u8; 8] = b"OMSIG\x01\0\0";
const TRAILER: u64 = 64 + 8;
/// Signed: this, then SHA-256 of the program.
const CONTEXT: &[u8] = b"odins-mirror release v1";

/// The program part's length, and the signature if the file has one.
fn split(f: &mut File) -> Result<(u64, Option<[u8; 64]>)> {
    let len = f.metadata()?.len();
    if len < TRAILER {
        return Ok((len, None));
    }
    f.seek(SeekFrom::Start(len - TRAILER))?;
    let mut t = [0u8; TRAILER as usize];
    f.read_exact(&mut t)?;
    if &t[64..] != MAGIC {
        return Ok((len, None));
    }
    Ok((len - TRAILER, Some(t[..64].try_into().unwrap())))
}

fn message(f: &mut File, len: u64) -> Result<Vec<u8>> {
    f.seek(SeekFrom::Start(0))?;
    let mut hasher = Sha256::new();
    let mut left = len;
    let mut buf = vec![0u8; 1 << 20];
    while left > 0 {
        let n = f.read(&mut buf[..left.min(1 << 20) as usize])?;
        if n == 0 {
            bail!("file shrank while reading");
        }
        hasher.update(&buf[..n]);
        left -= n as u64;
    }
    let mut m = CONTEXT.to_vec();
    m.extend_from_slice(&hasher.finalize());
    Ok(m)
}

fn verify_with(path: &Path, key: &[u8; 32]) -> Result<bool> {
    let mut f = File::open(path)?;
    let (len, Some(sig)) = split(&mut f)? else { return Ok(false) };
    let vk = VerifyingKey::from_bytes(key)?;
    let m = message(&mut f, len)?;
    Ok(vk.verify_strict(&m, &Signature::from_bytes(&sig)).is_ok())
}

/// Whether `path` is a release signed with the project's key. Cached by
/// path, size and modification time.
pub fn is_signed(path: &Path) -> bool {
    type Key = (PathBuf, u64, std::time::SystemTime);
    static CACHE: OnceLock<Mutex<std::collections::HashMap<Key, bool>>> = OnceLock::new();
    let Ok(meta) = std::fs::metadata(path) else { return false };
    let Ok(modified) = meta.modified() else { return false };
    let key = (path.to_path_buf(), meta.len(), modified);
    let cache = CACHE.get_or_init(Default::default);
    if let Some(v) = cache.lock().unwrap().get(&key) {
        return *v;
    }
    let ok = verify_with(path, &PUBLIC_KEY).unwrap_or(false);
    cache.lock().unwrap().insert(key, ok);
    ok
}

/// Whether the running program is a signed release.
pub fn running_is_signed() -> bool {
    std::env::current_exe().is_ok_and(|p| is_signed(&p))
}

fn parse_key(hex: &str) -> Result<SigningKey> {
    let hex = hex.trim();
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("the signing key should be 64 hex characters");
    }
    let mut seed = [0u8; 32];
    for (i, b) in seed.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)?;
    }
    Ok(SigningKey::from_bytes(&seed))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Sign `path` in place (replacing any earlier signature) with the private
/// key in `ODINS_MIRROR_SIGNING_KEY` (64 hex characters).
pub fn sign_file(path: &Path) -> Result<()> {
    let key = parse_key(&std::env::var("ODINS_MIRROR_SIGNING_KEY").context("set ODINS_MIRROR_SIGNING_KEY to the release signing key")?)?;
    if key.verifying_key().to_bytes() != PUBLIC_KEY {
        bail!("that signing key doesn't match the public key built into this program");
    }
    let mut f = std::fs::OpenOptions::new().read(true).write(true).open(path).with_context(|| format!("open {}", path.display()))?;
    let (len, _) = split(&mut f)?;
    f.set_len(len)?;
    let sig = key.sign(&message(&mut f, len)?);
    f.seek(SeekFrom::End(0))?;
    f.write_all(&sig.to_bytes())?;
    f.write_all(MAGIC)?;
    f.flush()?;
    drop(f);
    if !verify_with(path, &PUBLIC_KEY)? {
        bail!("the signature didn't verify");
    }
    Ok(())
}

/// `keygen <file> | sign <file> | verify <file>` (the `om-sign` program,
/// and `odins-mirror release ...`).
pub fn command(args: &[String]) -> Result<()> {
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["keygen", file] => {
            // To files: the private key never goes through a terminal.
            let mut seed = [0u8; 32];
            getrandom::fill(&mut seed).map_err(|e| anyhow::anyhow!("random: {e}"))?;
            let key = SigningKey::from_bytes(&seed);
            let path = Path::new(file);
            if path.exists() {
                bail!("{file} already exists; not overwriting a key");
            }
            std::fs::write(path, hex(&seed))?;
            std::fs::write(path.with_extension("pub"), format!("{:?}", key.verifying_key().to_bytes()))?;
            Ok(())
        }
        ["sign", file] => {
            sign_file(Path::new(file))?;
            Ok(())
        }
        ["verify", file] => {
            if is_signed(Path::new(file)) {
                // Success is the exit code (a GUI program has no output in a pipe).
                Ok(())
            } else {
                bail!("{file}: not signed with the release key")
            }
        }
        _ => bail!("usage: om-sign keygen <file> | sign <file> | verify <file>"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_and_verify_round_trip() {
        let dir = std::env::temp_dir().join(format!("om-sign-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("prog.bin");
        std::fs::write(&p, b"pretend program").unwrap();
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let public = key.verifying_key().to_bytes();
        // Sign by hand with the test key (sign_file only uses the real one).
        let mut f = std::fs::OpenOptions::new().read(true).write(true).open(&p).unwrap();
        let (len, none) = split(&mut f).unwrap();
        assert!(none.is_none());
        let sig = key.sign(&message(&mut f, len).unwrap());
        f.seek(SeekFrom::End(0)).unwrap();
        f.write_all(&sig.to_bytes()).unwrap();
        f.write_all(MAGIC).unwrap();
        drop(f);
        assert!(verify_with(&p, &public).unwrap());
        assert!(!verify_with(&p, &[9u8; 32]).unwrap_or(false), "another key doesn't verify");
        // Change one byte of the program: no longer valid.
        let mut bytes = std::fs::read(&p).unwrap();
        bytes[0] ^= 1;
        std::fs::write(&p, &bytes).unwrap();
        assert!(!verify_with(&p, &public).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
