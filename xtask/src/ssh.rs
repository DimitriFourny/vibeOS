//! Host side of the remote shell: `run --ssh [PORT]` (boot argument + a port forward bound to
//! 127.0.0.1 only) and `--ssh-key FILE.pub` (authorize a public key in the data disk image,
//! formatting a blank image first). Only a file the owner names on the command line is read;
//! nothing under `~/.ssh` is ever touched.

use std::path::Path;

use vibe_fs::{BlockDevice, Fs, Kind};

/// The default host port of `run --ssh`.
pub const DEFAULT_PORT: u16 = 2222;
/// `authorized_keys` inside the data volume (`/data/etc/ssh/authorized_keys` in the guest).
pub const AUTHORIZED_KEYS: &str = "/etc/ssh/authorized_keys";

/// The kernel command line and QEMU forward for `run --ssh PORT`.
pub fn boot_options(port: u16) -> (String, String) {
    ("sshd=22".into(), format!("tcp:127.0.0.1:{port}-:22"))
}

/// The keys of a `.pub` file (every non-comment line must be an `ssh-ed25519` key).
pub fn read_pub(path: &Path) -> Result<Vec<[u8; 32]>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut keys = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with("-----BEGIN") {
            return Err(format!(
                "{} is a private key: give the public key file (FILE.pub) instead",
                path.display()
            ));
        }
        // The line itself is never echoed (it might be something secret pasted by mistake).
        let k = vibe_ssh::keys::parse_public_line(line).map_err(|e| {
            let why = match e {
                vibe_ssh::keys::Skipped::Options => {
                    "not an \"ssh-ed25519 AAAA...\" public key line"
                }
                other => return format!("{} line {}: {other}", path.display(), i + 1),
            };
            format!("{} line {}: {why}", path.display(), i + 1)
        })?;
        keys.push(k);
    }
    if keys.is_empty() {
        return Err(format!("{}: no ssh-ed25519 key", path.display()));
    }
    Ok(keys)
}

/// Adds the keys of `pubfile` to `authorized_keys` in the vibe-fs image `image` (created as
/// a formatted image if blank). Keys already there are not repeated.
pub fn authorize_key(image: &Path, pubfile: &Path) -> Result<(), String> {
    let keys = read_pub(pubfile)?;
    let dev = vibe_fs::host::FileDevice::open(image, false)
        .map_err(|e| format!("{}: {e}", image.display()))?;
    if let Ok(vibe_fs::Probe::Blank) = vibe_fs::probe(&dev) {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        let opts = vibe_fs::FormatOptions {
            blocks: None,
            uuid: t ^ (std::process::id() as u64).rotate_left(32),
            time: t,
        };
        vibe_fs::format(&dev, &opts).map_err(|e| format!("mkfs: {e}"))?;
        eprintln!("xtask: formatted blank disk {}", image.display());
    }
    drop(dev);
    let mut fs = vibe_fs::host::open_image(image, false)?;
    let mut text = read_file(&mut fs, AUTHORIZED_KEYS)?.unwrap_or_default();
    let (have, _) = vibe_ssh::AuthorizedKeys::parse(&text);
    let mut added = 0;
    for k in keys {
        if have.contains(&k) {
            continue;
        }
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&vibe_ssh::keys::openssh_line(&k, "added by cargo xtask"));
        text.push('\n');
        eprintln!("xtask: authorized {}", vibe_ssh::keys::fingerprint(&k));
        added += 1;
    }
    if added > 0 {
        write_file(&mut fs, AUTHORIZED_KEYS, text.as_bytes())?;
    }
    fs.sync().map_err(|e| e.to_string())?;
    Ok(())
}

/// A whole file of the image as text, `None` if missing.
pub fn read_file<D: BlockDevice>(fs: &mut Fs<D>, path: &str) -> Result<Option<String>, String> {
    match read_file_bytes(fs, path)? {
        None => Ok(None),
        Some(b) => String::from_utf8(b)
            .map(Some)
            .map_err(|_| format!("{path}: not UTF-8")),
    }
}

/// A whole file of the image, `None` if missing.
pub fn read_file_bytes<D: BlockDevice>(
    fs: &mut Fs<D>,
    path: &str,
) -> Result<Option<Vec<u8>>, String> {
    let ino = match fs.resolve(path) {
        Ok(i) => i,
        Err(vibe_fs::Error::NotFound) => return Ok(None),
        Err(e) => return Err(format!("{path}: {e}")),
    };
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = fs
            .read_at(ino, out.len() as u64, &mut buf)
            .map_err(|e| format!("{path}: {e}"))?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(Some(out))
}

/// Creates or replaces a file of the image (parents created).
pub fn write_file<D: BlockDevice>(fs: &mut Fs<D>, path: &str, data: &[u8]) -> Result<(), String> {
    if let Some((dir, _)) = path.rsplit_once('/')
        && !dir.is_empty()
    {
        fs.mkdir_all(dir).map_err(|e| format!("{dir}: {e}"))?;
    }
    let (dir, name) = fs
        .resolve_parent(path)
        .map_err(|e| format!("{path}: {e}"))?;
    let ino = match fs.lookup(dir, name) {
        Ok(i) => {
            fs.truncate(i, 0).map_err(|e| format!("{path}: {e}"))?;
            i
        }
        Err(vibe_fs::Error::NotFound) => fs
            .create(dir, name, Kind::File)
            .map_err(|e| format!("{path}: {e}"))?,
        Err(e) => return Err(format!("{path}: {e}")),
    };
    fs.write_at(ino, 0, data)
        .map_err(|e| format!("{path}: {e}"))?;
    Ok(())
}
