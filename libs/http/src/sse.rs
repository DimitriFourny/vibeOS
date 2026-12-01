//! Server-sent events (the `text/event-stream` format of the WHATWG HTML standard), decoded
//! incrementally: feed body bytes as they arrive, get one [`Event`] per blank-line-terminated
//! block.
//!
//! Lines end in CRLF, LF or CR (a CRLF split across two feeds is one terminator). `:` lines
//! are comments (keep-alives); `data:` lines are joined with `\n`; one space after the colon
//! is dropped; `event:` names the event (`message` when absent); `id:` and `retry:` are
//! recorded / ignored; unknown fields are ignored. A block without data dispatches nothing.
//! The text must be UTF-8 (a stream that is not is malformed, not "replaced"), and a line or
//! an event larger than the limit is an error, so a hostile stream costs bounded memory.

use alloc::string::String;
use alloc::vec::Vec;

/// One dispatched event.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Event {
    /// The `event:` field, `message` if there was none.
    pub event: String,
    pub data: String,
    pub id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SseError {
    /// A line or an event exceeded the limit.
    TooLarge,
    InvalidUtf8,
}

impl core::fmt::Display for SseError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            SseError::TooLarge => "event too large",
            SseError::InvalidUtf8 => "event stream is not UTF-8",
        })
    }
}

pub struct Parser {
    line: Vec<u8>,
    event: String,
    data: String,
    has_data: bool,
    id: Option<String>,
    /// The last byte fed was a CR that ended a line (an LF right after it is part of it).
    after_cr: bool,
    /// The byte order mark is skipped once, at the very start.
    started: bool,
    max: usize,
}

impl Parser {
    /// `max`: largest line and largest event data, in bytes.
    pub fn new(max: usize) -> Parser {
        Parser {
            line: Vec::new(),
            event: String::new(),
            data: String::new(),
            has_data: false,
            id: None,
            after_cr: false,
            started: false,
            max,
        }
    }

    /// Decodes `bytes`, calling `out` for each complete event.
    pub fn feed(&mut self, mut bytes: &[u8], out: &mut dyn FnMut(Event)) -> Result<(), SseError> {
        if !self.started && !bytes.is_empty() {
            // The BOM may itself arrive in pieces: wait for three bytes (or a mismatch).
            let want = b"\xef\xbb\xbf";
            let have = self.line.len();
            let n = (3 - have).min(bytes.len());
            if want[..have] == self.line[..] && want[have..have + n] == bytes[..n] {
                self.line.extend_from_slice(&bytes[..n]);
                bytes = &bytes[n..];
                if self.line.len() < 3 {
                    return Ok(());
                }
                self.line.clear();
            }
            self.started = true;
        }
        while !bytes.is_empty() {
            if self.after_cr {
                self.after_cr = false;
                if bytes[0] == b'\n' {
                    bytes = &bytes[1..];
                    continue;
                }
            }
            let Some(i) = bytes.iter().position(|&b| b == b'\n' || b == b'\r') else {
                self.line.extend_from_slice(bytes);
                if self.line.len() > self.max {
                    return Err(SseError::TooLarge);
                }
                return Ok(());
            };
            self.line.extend_from_slice(&bytes[..i]);
            if self.line.len() > self.max {
                return Err(SseError::TooLarge);
            }
            self.after_cr = bytes[i] == b'\r';
            bytes = &bytes[i + 1..];
            let line = core::mem::take(&mut self.line);
            let r = self.process(&line, out);
            self.line = line;
            self.line.clear();
            r?;
        }
        Ok(())
    }

    /// The stream ended: an unterminated event is discarded (per the standard). Returns
    /// `true` if something was pending (a stream cut in the middle of an event).
    pub fn finish(&mut self) -> bool {
        let pending = !self.line.is_empty() || self.has_data || !self.event.is_empty();
        self.line.clear();
        self.reset();
        pending
    }

    fn reset(&mut self) {
        self.event.clear();
        self.data.clear();
        self.has_data = false;
    }

    fn process(&mut self, line: &[u8], out: &mut dyn FnMut(Event)) -> Result<(), SseError> {
        if line.is_empty() {
            if self.has_data {
                let mut data = core::mem::take(&mut self.data);
                if data.ends_with('\n') {
                    data.pop();
                }
                let event = if self.event.is_empty() {
                    String::from("message")
                } else {
                    core::mem::take(&mut self.event)
                };
                out(Event {
                    event,
                    data,
                    id: self.id.clone(),
                });
            }
            self.reset();
            return Ok(());
        }
        let line = core::str::from_utf8(line).map_err(|_| SseError::InvalidUtf8)?;
        if line.starts_with(':') {
            return Ok(());
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => {
                self.event.clear();
                self.event.push_str(value);
            }
            "data" => {
                if self.data.len() + value.len() + 1 > self.max {
                    return Err(SseError::TooLarge);
                }
                self.data.push_str(value);
                self.data.push('\n');
                self.has_data = true;
            }
            "id" if !value.contains('\0') => self.id = Some(String::from(value)),
            _ => {}
        }
        Ok(())
    }
}
