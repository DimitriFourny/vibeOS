//! The stored API key: the record format in the protected secret store, the origins a key may
//! be sent to, and helpers that keep the key out of messages.
//!
//! A record is named after its provider (`anthropic`, `deepseek`) and is exactly four lines of
//! printable ASCII, each ending in LF, in this order:
//!
//! ```text
//! vibe-agent-key 1
//! provider anthropic
//! origin https://api.anthropic.com
//! key <the key>
//! ```
//!
//! Anything else is refused: another version, a missing, extra, repeated or reordered line, CR,
//! tab, NUL or any other control byte, a space anywhere but after the field name, a provider
//! that is not the record's name, more than [`RECORD_MAX`] bytes. The **origin** is where the
//! key may go, and nowhere else: `https://` + a lower-case DNS name or dotted IPv4 address +
//! an optional `:port` (not `:443`, which is implied), with no user, path, query or fragment.
//! The provider's own origin is the default; another one is recorded only when whoever stored
//! the key said so. `agent.conf`, the command line and the environment never change it.
//!
//! The **key** is 8..=[`KEY_MAX`] bytes of `0x21..=0x7e` (no space, so it cannot break a
//! header). It is borrowed from the caller's buffer (which erases itself), never copied into a
//! `String`; [`Record`]'s `Debug` does not show it. [`fingerprint`] is all of it that is ever
//! shown: the first 8 hex digits of its SHA-256.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use vibe_crypto::hash::{Hash, Sha256};

use crate::message::ProviderId;

/// The first line of every record.
pub const VERSION_LINE: &str = "vibe-agent-key 1";
pub const KEY_MIN: usize = 8;
pub const KEY_MAX: usize = 512;
/// Largest record (the store's own limit is larger).
pub const RECORD_MAX: usize = 1024;

/// Where a stored key may be sent: an `https` origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin {
    /// Lower-case DNS name or dotted IPv4 address.
    pub host: String,
    pub port: u16,
}

impl Origin {
    /// The provider's own API origin.
    pub fn default_for(p: ProviderId) -> Origin {
        Origin {
            host: String::from(match p {
                ProviderId::Anthropic => "api.anthropic.com",
                ProviderId::DeepSeek => "api.deepseek.com",
            }),
            port: 443,
        }
    }

    /// Parses `https://host[:port]` strictly (see the module docs).
    pub fn parse(s: &str) -> Result<Origin, &'static str> {
        let rest = s
            .strip_prefix("https://")
            .ok_or("the origin must start with https://")?;
        if rest.is_empty() {
            return Err("the origin has no host");
        }
        if rest.contains(['/', '?', '#', '@']) {
            return Err("the origin is scheme, host and port only (no path, user or query)");
        }
        let (host, port) = match rest.rsplit_once(':') {
            Some((h, p)) => {
                if p.is_empty() || p.len() > 5 || !p.bytes().all(|b| b.is_ascii_digit()) {
                    return Err("bad port in the origin");
                }
                if p.starts_with('0') {
                    return Err("bad port in the origin");
                }
                let port: u32 = p.parse().map_err(|_| "bad port in the origin")?;
                if port == 0 || port > 65535 {
                    return Err("bad port in the origin");
                }
                if port == 443 {
                    return Err("leave out :443 in the origin (it is the https default)");
                }
                (h, port as u16)
            }
            None => (rest, 443),
        };
        if !valid_host(host) {
            return Err("the origin's host must be a lower-case DNS name or IPv4 address");
        }
        Ok(Origin {
            host: String::from(host),
            port,
        })
    }

    pub fn is_default_for(&self, p: ProviderId) -> bool {
        *self == Origin::default_for(p)
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.port == 443 {
            write!(f, "https://{}", self.host)
        } else {
            write!(f, "https://{}:{}", self.host, self.port)
        }
    }
}

fn valid_host(h: &str) -> bool {
    if h.is_empty() || h.len() > 253 {
        return false;
    }
    h.split('.').all(|l| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

/// The record name (in the secret store) for a provider's key.
pub fn record_name(p: ProviderId) -> &'static str {
    p.name()
}

/// Checks a key's bytes (length and alphabet).
pub fn check_key(key: &[u8]) -> Result<(), &'static str> {
    if key.len() < KEY_MIN {
        return Err("the key is too short");
    }
    if key.len() > KEY_MAX {
        return Err("the key is too long");
    }
    if !key.iter().all(|&b| (0x21..=0x7e).contains(&b)) {
        return Err("the key may hold only printable ASCII without spaces");
    }
    Ok(())
}

/// A parsed record; `key` borrows the caller's (erasing) buffer.
#[derive(Clone, PartialEq, Eq)]
pub struct Record<'a> {
    pub provider: ProviderId,
    pub origin: Origin,
    pub key: &'a [u8],
}

impl fmt::Debug for Record<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Record")
            .field("provider", &self.provider)
            .field("origin", &self.origin)
            .field("key", &"[redacted]")
            .finish()
    }
}

/// Parses the record stored under `name` (strict, see the module docs). Errors never contain
/// record bytes.
pub fn parse<'a>(bytes: &'a [u8], name: &str) -> Result<Record<'a>, &'static str> {
    if bytes.len() > RECORD_MAX {
        return Err("record too large");
    }
    if !bytes
        .iter()
        .all(|&b| b == b'\n' || (0x20..=0x7e).contains(&b))
    {
        return Err("record holds a control or non-ASCII byte");
    }
    if bytes.last() != Some(&b'\n') {
        return Err("record does not end with a line break");
    }
    let lines: Vec<&'a [u8]> = bytes[..bytes.len() - 1].split(|&b| b == b'\n').collect();
    if lines.first() != Some(&VERSION_LINE.as_bytes()) {
        return Err("not a vibe-agent-key 1 record");
    }
    if lines.len() != 4 {
        return Err("record does not have exactly four lines");
    }
    let field = |l: &'a [u8], want: &str| -> Result<&'a [u8], &'static str> {
        let v = l
            .strip_prefix(want.as_bytes())
            .and_then(|r| r.strip_prefix(b" "))
            .ok_or("record lines are out of order or malformed")?;
        if v.is_empty() || v.contains(&b' ') {
            return Err("record field is empty or holds a space");
        }
        Ok(v)
    };
    let provider =
        core::str::from_utf8(field(lines[1], "provider")?).map_err(|_| "bad provider")?;
    let provider = match provider {
        "anthropic" => ProviderId::Anthropic,
        "deepseek" => ProviderId::DeepSeek,
        _ => return Err("unknown provider in the record"),
    };
    if provider.name() != name {
        return Err("the record's provider is not its name");
    }
    let origin = core::str::from_utf8(field(lines[2], "origin")?).map_err(|_| "bad origin")?;
    let origin = Origin::parse(origin)?;
    let key = field(lines[3], "key")?;
    check_key(key)?;
    Ok(Record {
        provider,
        origin,
        key,
    })
}

/// The size of the record for `key` and `origin`.
pub fn record_len(p: ProviderId, origin: &Origin, key: &[u8]) -> usize {
    use core::fmt::Write;
    struct Count(usize);
    impl fmt::Write for Count {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            self.0 += s.len();
            Ok(())
        }
    }
    let mut c = Count(0);
    let _ = write!(c, "{origin}");
    VERSION_LINE.len()
        + 1
        + "provider ".len()
        + p.name().len()
        + 1
        + "origin ".len()
        + c.0
        + 1
        + "key ".len()
        + key.len()
        + 1
}

/// Appends the record for `key` to `out`, which must already have room for
/// [`record_len`] more bytes (so nothing is reallocated: no copy of the key is left in a
/// freed block). Refuses a key [`check_key`] refuses.
pub fn encode(
    p: ProviderId,
    origin: &Origin,
    key: &[u8],
    out: &mut Vec<u8>,
) -> Result<(), &'static str> {
    check_key(key)?;
    let need = record_len(p, origin, key);
    if need > RECORD_MAX {
        return Err("record too large");
    }
    if out.capacity() - out.len() < need {
        return Err("record buffer too small");
    }
    let o = alloc::format!("{origin}");
    for part in [
        VERSION_LINE.as_bytes(),
        b"\nprovider ",
        p.name().as_bytes(),
        b"\norigin ",
        o.as_bytes(),
        b"\nkey ",
        key,
        b"\n",
    ] {
        out.extend_from_slice(part);
    }
    Ok(())
}

/// The first 8 hex digits of the key's SHA-256: what `status` shows (never the key).
pub fn fingerprint(key: &[u8]) -> String {
    let d = Sha256::digest(key);
    let mut s = String::with_capacity(8);
    for b in &d[..4] {
        s.push(char::from_digit((b >> 4) as u32, 16).unwrap());
        s.push(char::from_digit((b & 15) as u32, 16).unwrap());
    }
    s
}

/// `text` with every occurrence of `key` replaced by `[key]` (error bodies are shown and
/// logged: a server echoing the key must not print it).
pub fn redact(text: &str, key: &[u8]) -> String {
    if key.is_empty() || !contains(text.as_bytes(), key) {
        return String::from(text);
    }
    let mut out = Vec::with_capacity(text.len());
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i..].starts_with(key) {
            out.extend_from_slice(b"[key]");
            i += key.len();
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    // Keys are ASCII, so cutting them out keeps the text valid UTF-8.
    String::from_utf8(out).unwrap_or_default()
}

/// Whether `hay` contains `needle`.
pub fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}
