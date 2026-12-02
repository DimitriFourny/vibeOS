//! Storing the agent's API key into a data disk image from the host: `cargo xtask run
//! --agent-key anthropic|deepseek [--agent-origin https://host[:port]]`.
//!
//! The key is read from the host's environment (`ANTHROPIC_API_KEY` / `DEEPSEEK_API_KEY`)
//! inside xtask, at that moment, and written through `vibe-fs` as a record of the protected
//! secret store (`/.secrets/<provider>` in the volume, `/data/.secrets` in the guest; format:
//! `vibe_agent::keystore`), bound to the provider's own origin unless `--agent-origin` names
//! another. It is never printed (only the first 8 hex digits of its SHA-256), never put in an
//! argument or in a child's environment, and xtask's copies are erased. The disk image file on
//! the host then holds the key **in clear**: whoever can read that file can read the key.

use std::path::Path;

use vibe_agent::ProviderId;
use vibe_agent::keystore::{self, Origin};
use vibe_crypto::zeroize::Zeroize;

/// The host variable a provider's key is read from.
pub fn env_var(p: ProviderId) -> &'static str {
    match p {
        ProviderId::Anthropic => "ANTHROPIC_API_KEY",
        ProviderId::DeepSeek => "DEEPSEEK_API_KEY",
    }
}

/// Bytes erased (the whole allocation) when dropped.
pub struct Wiped(pub Vec<u8>);

impl Drop for Wiped {
    fn drop(&mut self) {
        let cap = self.0.capacity();
        self.0.resize(cap, 0);
        self.0.as_mut_slice().zeroize();
    }
}

/// Formats `image` if it is blank (or missing: created with `size` bytes), so a record can be
/// written before the first boot.
fn ensure_formatted(image: &Path, size: u64) -> Result<(), String> {
    if !image.exists() {
        let f = std::fs::File::create(image).map_err(|e| format!("{}: {e}", image.display()))?;
        f.set_len(size).map_err(|e| e.to_string())?;
    }
    let dev = vibe_fs::host::FileDevice::open(image, false)
        .map_err(|e| format!("{}: {e}", image.display()))?;
    match vibe_fs::probe(&dev) {
        Ok(vibe_fs::Probe::Blank) => {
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
            Ok(())
        }
        Ok(vibe_fs::Probe::VibeFs) => Ok(()),
        Ok(vibe_fs::Probe::Other) => Err(format!("{}: not a vibe-fs image", image.display())),
        Err(e) => Err(format!("{}: {e}", image.display())),
    }
}

/// Writes the record for `key` (checked) into the secret store of `image` (formatted first
/// when blank; created with `size` bytes when missing): a temporary file renamed over the
/// record, then committed.
pub fn store_record(
    image: &Path,
    size: u64,
    p: ProviderId,
    origin: &Origin,
    key: &[u8],
) -> Result<(), String> {
    keystore::check_key(key).map_err(|e| format!("the key was not stored: {e}"))?;
    ensure_formatted(image, size)?;
    let mut rec = Wiped(Vec::with_capacity(keystore::record_len(p, origin, key)));
    keystore::encode(p, origin, key, &mut rec.0).map_err(|e| format!("record: {e}"))?;
    let mut fs = vibe_fs::host::open_image(image, false)?;
    let dir = format!("/{}", vibe_abi::fs::SECRETS_DIR);
    let name = keystore::record_name(p);
    let tmp = format!("{dir}/.tmp-{name}");
    let dest = format!("{dir}/{name}");
    crate::ssh::write_file(&mut fs, &tmp, &rec.0)?;
    fs.rename_path(&tmp, &dest)
        .map_err(|e| format!("{dest}: {e}"))?;
    fs.sync().map_err(|e| e.to_string())?;
    Ok(())
}

/// `run --agent-key`: reads the provider's variable now (via `lookup`, the process
/// environment in production) and stores it. Returns the line to print.
pub fn store_from_env(
    image: &Path,
    size: u64,
    p: ProviderId,
    origin: Option<&str>,
    var: &str,
    lookup: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<String, String> {
    let origin = match origin {
        Some(o) => Origin::parse(o).map_err(|e| format!("--agent-origin: {e}"))?,
        None => Origin::default_for(p),
    };
    let Some(v) = lookup(var) else {
        return Err(format!(
            "--agent-key {}: {var} is not set in this shell (export it, then run again)",
            p.name()
        ));
    };
    let mut raw = Wiped(v.into_encoded_bytes());
    // A pasted value often ends with a line break.
    while raw.0.last().is_some_and(|b| b.is_ascii_whitespace()) {
        let n = raw.0.len() - 1;
        raw.0[n] = 0;
        raw.0.truncate(n);
    }
    let start = raw.0.iter().take_while(|b| b.is_ascii_whitespace()).count();
    let key = &raw.0[start..];
    store_record(image, size, p, &origin, key)?;
    // Only the host user may read the image now that it holds a key.
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(image, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("{}: chmod 600: {e}", image.display()))?;
    }
    Ok(format!(
        "xtask: stored the {} key from {var} (SHA-256 {}) in {}, sent only to {origin}.\n\
         xtask: that disk image file now holds the key IN CLEAR (its mode is now 0600: only you \
         can read it; copies and backups of it carry the key) (remove it with: cargo xtask disk \
         rm /.secrets/{})",
        p.name(),
        keystore::fingerprint(key),
        image.display(),
        p.name()
    ))
}

/// Every regular file of the image with its contents (for the tests' leak scans).
pub fn all_files(image: &Path) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut fs = vibe_fs::host::open_image(image, true)?;
    let mut out = Vec::new();
    let mut dirs = vec![String::from("/")];
    while let Some(d) = dirs.pop() {
        let ino = fs.resolve(&d).map_err(|e| format!("{d}: {e}"))?;
        for e in fs.read_dir(ino).map_err(|e| format!("{d}: {e}"))? {
            let name = e.name().to_string();
            let path = if d == "/" {
                format!("/{name}")
            } else {
                format!("{d}/{name}")
            };
            if e.kind == vibe_fs::Kind::Dir {
                dirs.push(path);
            } else if let Some(b) = crate::ssh::read_file_bytes(&mut fs, &path)? {
                out.push((path, b));
            }
        }
    }
    Ok(out)
}

/// Whether `path` (in the volume, `/`-rooted; `.`/`..` resolved) is in the secret store.
pub fn in_secret_store(path: &str) -> bool {
    let mut comps: Vec<&str> = Vec::new();
    for c in path.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                comps.pop();
            }
            c => comps.push(c),
        }
    }
    comps.first() == Some(&vibe_abi::fs::SECRETS_DIR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_from_a_fake_variable_and_never_prints_it() {
        let dir = std::env::temp_dir().join(format!("vibe-agentkey-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let img = dir.join("disk.img");
        let _ = std::fs::remove_file(&img);
        let fake = "sk-ant-fake-xtask-0123456789";
        let var = "VIBE_TEST_FAKE_AGENT_KEY";
        let lookup = |v: &str| (v == var).then(|| std::ffi::OsString::from(format!("  {fake}\n")));
        let line =
            store_from_env(&img, 16 << 20, ProviderId::Anthropic, None, var, &lookup).unwrap();
        assert!(!line.contains(fake) && line.contains("IN CLEAR") && line.contains("SHA-256"));
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&img).unwrap().permissions().mode();
            assert_eq!(
                mode & 0o777,
                0o600,
                "the image is readable by its owner only"
            );
        }
        let files = all_files(&img).unwrap();
        let (_, rec) = files
            .iter()
            .find(|(p, _)| p == "/.secrets/anthropic")
            .expect("record");
        let r = keystore::parse(rec, "anthropic").unwrap();
        assert_eq!(r.key, fake.as_bytes());
        assert_eq!(r.origin, Origin::default_for(ProviderId::Anthropic));
        assert!(!files.iter().any(|(p, _)| p.contains(".tmp-")));
        // A custom origin; a missing variable; a bad key; a bad origin.
        let line = store_from_env(
            &img,
            0,
            ProviderId::DeepSeek,
            Some("https://tls.test:8443"),
            var,
            &lookup,
        )
        .unwrap();
        assert!(line.contains("https://tls.test:8443") && !line.contains(fake));
        let e =
            store_from_env(&img, 0, ProviderId::Anthropic, None, "NOPE", &|_| None).unwrap_err();
        assert!(e.contains("not set"));
        let bad = |_: &str| Some(std::ffi::OsString::from("has a space in it"));
        assert!(store_from_env(&img, 0, ProviderId::Anthropic, None, var, &bad).is_err());
        assert!(
            store_from_env(
                &img,
                0,
                ProviderId::Anthropic,
                Some("http://x"),
                var,
                &lookup
            )
            .is_err()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn secret_store_paths() {
        for p in [
            "/.secrets",
            "/.secrets/anthropic",
            ".secrets/x",
            "/x/../.secrets",
            "//./.secrets/",
        ] {
            assert!(in_secret_store(p), "{p}");
        }
        for p in ["/", "/x/.secrets", "/.secretsx", "/etc/agent.conf"] {
            assert!(!in_secret_store(p), "{p}");
        }
    }
}
