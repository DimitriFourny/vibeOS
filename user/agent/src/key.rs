//! Storing the API key: `/key status|set|remove` in a session and `agent key ...` on the
//! command line, both only with access to the secret store (the launcher's Agent entry).
//!
//! The key is typed or pasted at a hidden prompt (no echo, no line editor, no history), kept in
//! an erasing buffer, checked, written into the store as a record bound to its origin, and
//! erased. It never reaches the output, the session log, an argument or an error message;
//! `status` shows the provider, the origin and the first 8 hex digits of the key's SHA-256.

use alloc::format;
use alloc::string::String;

use vibe_agent::ProviderId;
use vibe_agent::keystore::{self, Origin};
use vibe_rt::secret::{self, SecretBuf, SecretKeeper};

use crate::term::{In, Out, Reply};

pub const NO_ACCESS: &str = "no access to the key store: only the agent started from the launcher's Agent entry can read or store a key (not one started in a terminal, over SSH or on the serial console)";

const USAGE: &str = "usage: key status | key set anthropic|deepseek [https://host[:port]] | key remove anthropic|deepseek";

/// One line per provider (never the key).
pub fn status(k: &SecretKeeper) -> String {
    let mut s = String::new();
    for p in [ProviderId::Anthropic, ProviderId::DeepSeek] {
        let name = keystore::record_name(p);
        let line = match k.read(name) {
            Ok(buf) => match keystore::parse(buf.as_slice(), name) {
                Ok(r) => format!(
                    "{name}: key stored, sent only to {}, SHA-256 {}",
                    r.origin,
                    keystore::fingerprint(r.key)
                ),
                Err(e) => {
                    format!("{name}: the stored record is damaged ({e}); store the key again")
                }
            },
            Err(vibe_rt::Error::NOT_FOUND) => format!("{name}: no key stored"),
            Err(e) => format!("{name}: {}", secret::error_text(e)),
        };
        s.push_str(&line);
        s.push('\n');
    }
    s
}

/// What a `key` command line asks for.
pub enum Cmd {
    Status,
    Set(ProviderId, Origin, bool),
    Remove(ProviderId),
}

/// Parses `status`, `set PROVIDER [ORIGIN]`, `remove PROVIDER` (`--yes` anywhere skips the
/// confirmations).
pub fn parse(words: &[&str]) -> Result<(Cmd, bool), String> {
    let yes = words.iter().any(|w| *w == "--yes" || *w == "-y");
    let w: alloc::vec::Vec<&str> = words
        .iter()
        .copied()
        .filter(|w| *w != "--yes" && *w != "-y")
        .collect();
    let provider = |s: Option<&&str>| -> Result<ProviderId, String> {
        match s.copied() {
            Some("anthropic") => Ok(ProviderId::Anthropic),
            Some("deepseek") => Ok(ProviderId::DeepSeek),
            _ => Err(String::from(USAGE)),
        }
    };
    match w.first().copied() {
        Some("status") if w.len() == 1 => Ok((Cmd::Status, yes)),
        Some("set") if w.len() == 2 || w.len() == 3 => {
            let p = provider(w.get(1))?;
            let (origin, custom) = match w.get(2) {
                Some(o) => {
                    let o = Origin::parse(o).map_err(String::from)?;
                    let custom = !o.is_default_for(p);
                    (o, custom)
                }
                None => (Origin::default_for(p), false),
            };
            Ok((Cmd::Set(p, origin, custom), yes))
        }
        Some("remove") if w.len() == 2 => Ok((Cmd::Remove(provider(w.get(1))?), yes)),
        _ => Err(String::from(USAGE)),
    }
}

/// Asks a yes/no question; `true` for a line `y` or `yes` typed after it is shown (see
/// `main.rs`'s `ask`: the whole line is the answer, a paste never is one).
fn confirm(input: &mut In, out: &mut Out, q: &str) -> bool {
    loop {
        out.flush();
        let gone = input.discard_typeahead().is_some();
        out.str(q);
        out.str(" [y]es / [n]o, then Enter: ");
        if gone {
            out.str("^C\n");
            return false;
        }
        let why = match input.read_answer(out) {
            None => return false,
            Some(Reply::Paste) => "a paste is not an answer",
            Some(Reply::Line(l)) => match l.trim().to_ascii_lowercase().as_str() {
                "y" | "yes" => return true,
                "n" | "no" => return false,
                _ => "not an answer",
            },
        };
        out.str(&format!("{why}: type y or n, then Enter\n"));
    }
}

/// Runs one command; returns the text to show (or an error message).
pub fn run(
    k: &SecretKeeper,
    cmd: Cmd,
    yes: bool,
    input: &mut In,
    out: &mut Out,
) -> Result<String, String> {
    match cmd {
        Cmd::Status => Ok(status(k)),
        Cmd::Remove(p) => {
            let name = keystore::record_name(p);
            if !yes && !confirm(input, out, &format!("remove the stored {name} key?")) {
                return Ok(String::from("nothing removed\n"));
            }
            match k.remove(name) {
                Ok(()) => Ok(format!("removed the stored {name} key\n")),
                Err(vibe_rt::Error::NOT_FOUND) => Ok(format!("no {name} key was stored\n")),
                Err(e) => Err(format!("cannot remove the key: {}", secret::error_text(e))),
            }
        }
        Cmd::Set(p, origin, custom) => {
            let name = keystore::record_name(p);
            if custom
                && !yes
                && !confirm(
                    input,
                    out,
                    &format!(
                        "store the {name} key, to be sent only to {origin} (not the provider's own {})?",
                        Origin::default_for(p)
                    ),
                )
            {
                return Ok(String::from("nothing stored\n"));
            }
            out.str(&format!(
                "{name} API key (typing is hidden; Enter stores it, Ctrl-C cancels): "
            ));
            let Some(key) = input.read_secret(out, keystore::KEY_MAX) else {
                return Ok(String::from("cancelled: nothing stored\n"));
            };
            store(k, p, &origin, &key)
        }
    }
}

/// Writes the record for `key`.
pub fn store(
    k: &SecretKeeper,
    p: ProviderId,
    origin: &Origin,
    key: &SecretBuf,
) -> Result<String, String> {
    let name = keystore::record_name(p);
    keystore::check_key(key.as_slice()).map_err(|e| format!("not stored: {e}"))?;
    let mut rec = SecretBuf::with_capacity(keystore::record_len(p, origin, key.as_slice()));
    keystore::encode(p, origin, key.as_slice(), rec.vec_mut())
        .map_err(|e| format!("not stored: {e}"))?;
    k.write(name, rec.as_slice())
        .map_err(|e| format!("cannot store the key: {}", secret::error_text(e)))?;
    let warn = if p == ProviderId::Anthropic && !key.as_slice().starts_with(b"sk-ant-") {
        "\n(note: Anthropic keys usually start with sk-ant-)"
    } else {
        ""
    };
    Ok(format!(
        "stored the {name} key (SHA-256 {}), sent only to {origin}; the agent uses it from its next start{warn}\n",
        keystore::fingerprint(key.as_slice())
    ))
}
