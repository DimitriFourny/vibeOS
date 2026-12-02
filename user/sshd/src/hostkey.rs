//! The host key file: loaded, or generated on first start from the kernel CSPRNG.
//!
//! `/data/etc/ssh/host_ed25519_key` holds [`HostKey`]'s 72-byte format (magic, private key,
//! public key); `host_ed25519_key.pub` the OpenSSH public line, for the owner to compare
//! fingerprints (Settings shows it). The `.pub` file is checked at every start and rewritten
//! from the loaded key when missing or different (a start killed between the two writes, a
//! failed write, an edit), so it always names the key being served. The private key is read
//! into a fixed buffer that is erased afterwards (no growing `Vec` leaving copies behind) and
//! never printed.

use vibe_crypto::zeroize::Zeroizing;
use vibe_rt::fs::{self, File};
use vibe_rt::initctl::reason;
use vibe_rt::random::OsRng;
use vibe_ssh::HostKey;
use vibe_ssh::keys::openssh_line;

pub const DIR: &str = "/data/etc/ssh";
pub const PATH: &str = "/data/etc/ssh/host_ed25519_key";
pub const PUB_PATH: &str = "/data/etc/ssh/host_ed25519_key.pub";

/// The host key, created if missing. The caller has checked that randomness is available.
/// Errors: the message and its `initctl` reason code.
pub fn load_or_create() -> Result<HostKey, (&'static str, u8)> {
    match File::open(PATH) {
        Ok(f) => {
            let mut buf = Zeroizing::new([0u8; HostKey::FILE_LEN + 1]);
            let mut n = 0;
            while n < buf.len() {
                match f.read(&mut buf[n..]) {
                    Ok(0) => break,
                    Ok(k) => n += k,
                    Err(_) => {
                        return Err(("cannot read the host key file", reason::HOST_KEY_UNREADABLE));
                    }
                }
            }
            let k = HostKey::from_file(&buf[..n]).map_err(|_| {
                (
                    "the host key file is corrupt (remove it to make a new key)",
                    reason::HOST_KEY_CORRUPT,
                )
            })?;
            check_pub(&k);
            Ok(k)
        }
        Err(vibe_rt::Error::NOT_FOUND) => {
            let k = HostKey::generate(&mut OsRng);
            fs::create_dir_all(DIR).map_err(|_| {
                (
                    "cannot create /data/etc/ssh (is /data mounted?)",
                    reason::HOST_KEY_WRITE,
                )
            })?;
            let file = k.to_file();
            fs::write_atomic(PATH, &file[..])
                .map_err(|_| ("cannot write the host key file", reason::HOST_KEY_WRITE))?;
            drop(file);
            vibe_rt::println!("sshd: generated a new host key");
            write_pub(&k);
            Ok(k)
        }
        Err(_) => Err(("cannot open the host key file", reason::HOST_KEY_UNREADABLE)),
    }
}

/// Writes the `.pub` line of `k` (a failure is logged: the key still serves).
fn write_pub(k: &HostKey) {
    let mut line = openssh_line(k.public(), "vibeOS host key");
    line.push('\n');
    if let Err(e) = fs::write_atomic(PUB_PATH, line.as_bytes()) {
        vibe_rt::println!("sshd: cannot write {}: {:?}", PUB_PATH, e);
    }
}

/// Rewrites the `.pub` file unless its first line is `k`'s public key.
fn check_pub(k: &HostKey) {
    let ok = crate::read_capped(PUB_PATH, 4096).is_some_and(|b| {
        core::str::from_utf8(&b)
            .ok()
            .and_then(|t| t.lines().next())
            .and_then(|l| vibe_ssh::keys::parse_public_line(l.trim()).ok())
            == Some(*k.public())
    });
    if !ok {
        vibe_rt::println!("sshd: {} missing or stale: rewritten", PUB_PATH);
        write_pub(k);
    }
}
