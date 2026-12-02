//! The host key file: loaded, or generated on first start from the kernel CSPRNG.
//!
//! `/data/etc/ssh/host_ed25519_key` holds [`HostKey`]'s 72-byte format (magic, private key,
//! public key); `host_ed25519_key.pub` the OpenSSH public line, for the owner to compare
//! fingerprints. The private key is read into a fixed buffer that is erased afterwards (no
//! growing `Vec` leaving copies behind) and never printed.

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
                        return Err((
                            "cannot read the host key file",
                            reason::HOST_KEY_UNREADABLE,
                        ));
                    }
                }
            }
            HostKey::from_file(&buf[..n]).map_err(|_| {
                (
                    "the host key file is corrupt (remove it to make a new key)",
                    reason::HOST_KEY_CORRUPT,
                )
            })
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
            let mut line = openssh_line(k.public(), "vibeOS host key");
            line.push('\n');
            let _ = fs::write_atomic(PUB_PATH, line.as_bytes());
            vibe_rt::println!("sshd: generated a new host key");
            Ok(k)
        }
        Err(_) => Err((
            "cannot open the host key file",
            reason::HOST_KEY_UNREADABLE,
        )),
    }
}
