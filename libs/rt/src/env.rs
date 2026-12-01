//! The process environment: a working directory and environment variables, inherited across
//! [`Command::spawn`](crate::process::Command::spawn) (std-like: [`current_dir`],
//! [`set_current_dir`], [`var`], [`vars`], [`set_var`], [`remove_var`]).
//!
//! This is a userspace convention, not a kernel feature: the environment travels in the
//! startup argument blob, after the arguments, behind a marker element (see [`MARK`]):
//!
//! ```text
//!   prog \0 arg1 \0 ... \0 \x1e \0 /data/src \0 KEY=value \0 KEY2=value2
//!   └──── arguments ─────┘ marker   cwd       └────── variables ──────┘
//! ```
//!
//! An empty cwd element means "the default". Arguments, cwd and variables share the
//! kernel's `limits::ARGS_MAX` (4 KiB); a spawn that does not fit fails with `INVALID`.
//!
//! The default working directory (none inherited) is `/data` when it exists, else `/`
//! (the home of the shell and of the command-line tools). Relative paths given to
//! [`crate::fs`] resolve against the working directory ([`absolute`] does it for other
//! uses; [`Command::new`](crate::process::Command::new) wants an absolute path).
//!
//! **Cost**: nothing at startup. The environment is parsed on first use; a program that never
//! touches it passes what it inherited to its children byte for byte.

use alloc::borrow::Cow;
use alloc::string::String;
use alloc::vec::Vec;

use crate::error::{Error, Result};
use crate::fs;
use crate::sync::Mutex;

/// The argument element that ends the arguments and starts the environment (ASCII record
/// separator alone). `Command::spawn` refuses an argument equal to it.
pub const MARK: &[u8] = b"\x1e";

struct Env {
    cwd: String,
    vars: Vec<(String, String)>,
}

static ENV: Mutex<Option<Env>> = Mutex::new(None);

/// Splits the startup blob: `(arguments, environment)`; the environment part (without the
/// marker) is `None` when the parent passed none.
pub(crate) fn split_blob(blob: &[u8]) -> (&[u8], Option<&[u8]>) {
    let mut start = 0;
    loop {
        let end = blob[start..]
            .iter()
            .position(|&b| b == 0)
            .map_or(blob.len(), |i| start + i);
        if &blob[start..end] == MARK {
            let args = &blob[..start.saturating_sub(1)];
            let env = blob.get(end + 1..).unwrap_or(&[]);
            return (args, Some(env));
        }
        if end >= blob.len() {
            return (blob, None);
        }
        start = end + 1;
    }
}

/// The environment part this process was started with (raw, after the marker).
fn inherited() -> Option<&'static [u8]> {
    split_blob(crate::start::args_blob_all()).1
}

fn default_dir() -> String {
    let home = if fs::metadata("/data").is_ok_and(|m| m.is_dir()) {
        "/data"
    } else {
        "/"
    };
    String::from(home)
}

fn parse(raw: Option<&[u8]>) -> Env {
    let mut env = Env {
        cwd: String::new(),
        vars: Vec::new(),
    };
    if let Some(raw) = raw {
        let mut it = raw.split(|&b| b == 0);
        if let Some(c) = it.next().and_then(|c| core::str::from_utf8(c).ok())
            && c.starts_with('/')
        {
            env.cwd = fs::path::resolve("/", c);
        }
        for e in it {
            if let Some((k, v)) = core::str::from_utf8(e).ok().and_then(|s| s.split_once('='))
                && valid_key(k)
            {
                set(&mut env.vars, k, v);
            }
        }
    }
    if env.cwd.is_empty() {
        env.cwd = default_dir();
    }
    env
}

fn set(vars: &mut Vec<(String, String)>, k: &str, v: &str) {
    match vars.iter_mut().find(|(n, _)| n == k) {
        Some(e) => e.1 = String::from(v),
        None => vars.push((String::from(k), String::from(v))),
    }
}

fn valid_key(k: &str) -> bool {
    !k.is_empty() && !k.contains(['=', '\0'])
}

fn with<R>(f: impl FnOnce(&mut Env) -> R) -> R {
    let mut g = ENV.lock();
    let env = g.get_or_insert_with(|| parse(inherited()));
    f(env)
}

/// The working directory (absolute, normalised).
pub fn current_dir() -> String {
    with(|e| e.cwd.clone())
}

/// Changes the working directory (relative paths resolve against the current one). Fails
/// if `path` is not a directory.
pub fn set_current_dir(path: &str) -> Result<()> {
    let abs = fs::path::resolve("/", &absolute(path));
    if !fs::metadata(&abs)?.is_dir() {
        return Err(Error::NOT_DIR);
    }
    with(|e| e.cwd = abs);
    Ok(())
}

/// `path` made absolute against the working directory and normalised (`.`, `..`, `//`);
/// absolute and empty paths are returned as they are (the kernel normalises or refuses
/// them).
pub fn absolute(path: &str) -> Cow<'_, str> {
    // An empty path stays an error, not the working directory.
    if path.starts_with('/') || path.is_empty() {
        Cow::Borrowed(path)
    } else {
        Cow::Owned(with(|e| fs::path::resolve(&e.cwd, path)))
    }
}

/// The value of variable `key`.
pub fn var(key: &str) -> Option<String> {
    with(|e| {
        e.vars
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    })
}

/// Every variable, in the order they were first set.
pub fn vars() -> Vec<(String, String)> {
    with(|e| e.vars.clone())
}

/// Sets a variable (inherited by children spawned afterwards). `INVALID` if `key` is empty
/// or contains `=` or NUL, or `value` contains NUL.
pub fn set_var(key: &str, value: &str) -> Result<()> {
    if !valid_key(key) || value.contains('\0') {
        return Err(Error::INVALID);
    }
    with(|e| set(&mut e.vars, key, value));
    Ok(())
}

/// Removes a variable.
pub fn remove_var(key: &str) {
    with(|e| e.vars.retain(|(k, _)| k != key));
}

/// What [`crate::process::Command`] changes in the environment it passes.
#[derive(Default)]
pub(crate) struct Changes {
    pub cwd: Option<String>,
    pub clear: bool,
    /// `None` value: remove.
    pub vars: Vec<(String, Option<String>)>,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.cwd.is_none() && !self.clear && self.vars.is_empty()
    }
}

/// Appends the child's environment (marker included) to the argument blob `out`, or
/// nothing when the child would get exactly what an unchanged, never-used environment
/// gives (no environment at all).
pub(crate) fn encode_for_child(c: &Changes, out: &mut Vec<u8>) {
    let g = ENV.lock();
    if c.is_empty() {
        match &*g {
            // Untouched: pass on what we got, byte for byte (no parsing).
            None => {
                if let Some(raw) = inherited() {
                    out.push(0);
                    out.extend_from_slice(MARK);
                    out.push(0);
                    out.extend_from_slice(raw);
                }
                return;
            }
            Some(env) => return encode(&env.cwd, env.vars.iter().map(|(k, v)| (k, v)), out),
        }
    }
    drop(g);
    let (cwd, mut vars) = with(|e| (e.cwd.clone(), e.vars.clone()));
    if c.clear {
        vars.clear();
    }
    for (k, v) in &c.vars {
        match v {
            Some(v) => set(&mut vars, k, v),
            None => vars.retain(|(n, _)| n != k),
        }
    }
    let cwd = match &c.cwd {
        Some(d) => fs::path::resolve(&cwd, d),
        None => cwd,
    };
    encode(&cwd, vars.iter().map(|(k, v)| (k, v)), out);
}

fn encode<'a>(cwd: &str, vars: impl Iterator<Item = (&'a String, &'a String)>, out: &mut Vec<u8>) {
    out.push(0);
    out.extend_from_slice(MARK);
    out.push(0);
    out.extend_from_slice(cwd.as_bytes());
    for (k, v) in vars {
        out.push(0);
        out.extend_from_slice(k.as_bytes());
        out.push(b'=');
        out.extend_from_slice(v.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn blob_without_environment() {
        assert_eq!(split_blob(b""), (&b""[..], None));
        assert_eq!(split_blob(b"prog\0a\0b"), (&b"prog\0a\0b"[..], None));
        // An argument that merely starts with the marker byte is an argument.
        assert_eq!(split_blob(b"prog\0\x1ex"), (&b"prog\0\x1ex"[..], None));
        assert_eq!(split_blob(b"prog\0\0"), (&b"prog\0\0"[..], None));
    }

    #[test]
    fn blob_with_environment() {
        let b = b"prog\0a b\0\x1e\0/data/x\0K=v\0E=";
        assert_eq!(
            split_blob(b),
            (&b"prog\0a b"[..], Some(&b"/data/x\0K=v\0E="[..]))
        );
        assert_eq!(split_blob(b"\x1e\0/"), (&b""[..], Some(&b"/"[..])));
        assert_eq!(split_blob(b"p\0\x1e"), (&b"p"[..], Some(&b""[..])));
        // Only the first marker counts.
        assert_eq!(
            split_blob(b"p\0\x1e\0/\0\x1e"),
            (&b"p"[..], Some(&b"/\0\x1e"[..]))
        );
    }

    #[test]
    fn parse_and_encode_round_trip() {
        let e = parse(Some(b"/data/../tmp/./x\0A=1\0B=x=y\0bad\0=nokey\0A=2\0C="));
        assert_eq!(e.cwd, "/tmp/x");
        let want = vec![
            (String::from("A"), String::from("2")),
            (String::from("B"), String::from("x=y")),
            (String::from("C"), String::new()),
        ];
        assert_eq!(e.vars, want);
        let mut out = Vec::from(&b"prog"[..]);
        encode(&e.cwd, e.vars.iter().map(|(k, v)| (k, v)), &mut out);
        assert_eq!(out, b"prog\0\x1e\0/tmp/x\0A=2\0B=x=y\0C=");
        let (args, env) = split_blob(&out);
        assert_eq!(args, b"prog");
        let back = parse(env);
        assert_eq!((back.cwd, back.vars), (e.cwd, want));
    }
}
