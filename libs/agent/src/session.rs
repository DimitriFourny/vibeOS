//! The session log: one JSON object per line, appended as the conversation grows, so a
//! session survives a crash or a power cut up to its last complete line and `--continue`
//! picks it up.
//!
//! ```text
//! {"type":"session","version":1,"provider":"deepseek","model":"deepseek-flash","workspace":"/data","started":"2026-12-01 10:00:00"}
//! {"type":"message","role":"user","content":[{"type":"text","text":"hi"}]}
//! {"type":"message","role":"assistant","content":[{"type":"text","text":"Hello."}]}
//! {"type":"usage","input":12,"output":3,"cache_read":0,"cache_write":0}
//! ```
//!
//! `message` lines are fragments: consecutive fragments of one role form one message (a
//! prompt typed after interrupted tool results joins their message). Blocks use the neutral
//! form of [`crate::message`]. Unknown line types are skipped (room to grow); a line that
//! does not parse ends the log there (a write cut by a crash).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_json::{Object, Value};

use crate::message::{Conversation, Message, ProviderId};
use crate::provider::Usage;

pub const VERSION: u64 = 1;
pub const DIR: &str = "/data/agent/sessions";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub provider: ProviderId,
    pub model: String,
    pub workspace: String,
    pub started: String,
}

impl Header {
    pub fn line(&self) -> String {
        let mut o = Object::new();
        o.insert("type", "session");
        o.insert("version", VERSION);
        o.insert("provider", self.provider.name());
        o.insert("model", self.model.as_str());
        o.insert("workspace", self.workspace.as_str());
        o.insert("started", self.started.as_str());
        line(Value::Object(o))
    }
}

fn line(v: Value) -> String {
    let mut s = String::new();
    v.write_to(&mut s);
    s.push('\n');
    s
}

/// The log line for a message fragment.
pub fn message_line(m: &Message) -> String {
    let mut v = m.to_json();
    if let Some(o) = v.as_object_mut() {
        let mut t = Object::new();
        t.insert("type", "message");
        for (k, x) in o.iter() {
            t.insert(k, x.clone());
        }
        return line(Value::Object(t));
    }
    line(v)
}

pub fn usage_line(u: &Usage) -> String {
    let mut o = Object::new();
    o.insert("type", "usage");
    o.insert("input", u.input);
    o.insert("output", u.output);
    o.insert("cache_read", u.cache_read);
    o.insert("cache_write", u.cache_write);
    line(Value::Object(o))
}

/// A session read back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Loaded {
    pub header: Header,
    pub conversation: Conversation,
    pub usage: Usage,
    /// Lines ignored at the end (a torn write).
    pub dropped_lines: usize,
}

pub fn load(text: &str) -> Result<Loaded, String> {
    let mut lines = text.split('\n').filter(|l| !l.trim().is_empty());
    let first = lines.next().ok_or("empty session file")?;
    let h = vibe_json::parse(first.as_bytes()).map_err(|e| format!("bad session header: {e}"))?;
    if h.get("type").and_then(Value::as_str) != Some("session") {
        return Err(String::from("not a session log"));
    }
    if h.get("version").and_then(Value::as_u64) != Some(VERSION) {
        return Err(String::from("unsupported session version"));
    }
    let s = |k: &str| String::from(h.get(k).and_then(Value::as_str).unwrap_or(""));
    let header = Header {
        provider: ProviderId::parse(&s("provider")).ok_or("unknown provider in session")?,
        model: s("model"),
        workspace: s("workspace"),
        started: s("started"),
    };
    let mut conv = Conversation::new();
    let mut usage = Usage::default();
    let rest: Vec<&str> = lines.collect();
    let mut dropped = 0;
    for (i, l) in rest.iter().enumerate() {
        let Ok(v) = vibe_json::parse(l.as_bytes()) else {
            dropped = rest.len() - i;
            break;
        };
        match v.get("type").and_then(Value::as_str) {
            Some("message") => {
                let Some(m) = Message::from_json(&v) else {
                    dropped = rest.len() - i;
                    break;
                };
                conv.push(m.role, m.blocks);
            }
            Some("usage") => {
                let n = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
                usage.add(&Usage {
                    input: n("input"),
                    output: n("output"),
                    cache_read: n("cache_read"),
                    cache_write: n("cache_write"),
                    requests: 1,
                });
            }
            _ => {}
        }
    }
    // A session cut while tools ran: their calls get answered at the next prompt.
    Ok(Loaded {
        header,
        conversation: conv,
        usage,
        dropped_lines: dropped,
    })
}

/// The file name of a session started at `stamp` (`YYYYMMDD-HHMMSS`) by process `pid`:
/// names sort by time, so the latest is the greatest.
pub fn file_name(stamp: &str, pid: u64) -> String {
    format!("{stamp}-{pid:08}.jsonl")
}

/// The latest session among `names` (file names in [`DIR`]).
pub fn latest<'a>(names: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    names.filter(|n| n.ends_with(".jsonl")).max()
}
