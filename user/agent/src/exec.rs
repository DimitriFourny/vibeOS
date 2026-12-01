//! Running a command for the `run` tool: the one place that starts processes.
//!
//! Today it spawns `/bin/<program>` with its arguments directly (there is no `sh -c` yet),
//! gives it an empty input and a channel as its output, and collects that output bounded
//! (the first and the last bytes are kept, the middle is counted), until the program exits,
//! the deadline passes or the user presses Ctrl-C (the program is then killed). When the
//! shell can run a line non-interactively this function switches to `/bin/sh -c LINE`.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_rt::Error;
use vibe_rt::abi::{WaitItem, signals};
use vibe_rt::channel::Channel;
use vibe_rt::handle::wait_item;
use vibe_rt::process::Command;
use vibe_rt::time::Instant;

use crate::term::{In, Wake};

pub struct Captured {
    /// Exit status (`None`: killed by us).
    pub status: Option<i64>,
    /// Output (head and tail when it was too long).
    pub output: Vec<u8>,
    /// Bytes left out of `output`.
    pub omitted: u64,
    pub timed_out: bool,
    pub interrupted: bool,
}

/// Splits a command line into words: spaces separate, `"..."` and `'...'` group, `\` escapes
/// the next character.
pub fn split_words(line: &str) -> Result<Vec<String>, &'static str> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') | (None, '\\') => {
                cur.push(chars.next().ok_or("trailing backslash")?);
                in_word = true;
            }
            (Some(_), c) => cur.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                in_word = true;
            }
            (None, c) if c.is_whitespace() => {
                if in_word {
                    words.push(core::mem::take(&mut cur));
                    in_word = false;
                }
            }
            (None, c) => {
                cur.push(c);
                in_word = true;
            }
        }
    }
    if quote.is_some() {
        return Err("unterminated quote");
    }
    if in_word {
        words.push(cur);
    }
    Ok(words)
}

/// The program a command's first word names: `/bin/<name>`, or an absolute path.
pub fn program_path(word: &str) -> Result<String, String> {
    if word.starts_with('/') {
        return Ok(String::from(word));
    }
    if word.contains('/') || word.is_empty() {
        return Err(format!(
            "'{word}': give a program name from /bin or an absolute path"
        ));
    }
    Ok(format!("/bin/{word}"))
}

/// Runs `words` (program + arguments) to completion within `deadline`, keeping at most
/// `max` bytes of output.
pub fn capture(
    words: &[String],
    deadline: Instant,
    max: usize,
    input: &mut In,
) -> Result<Captured, String> {
    let path = program_path(&words[0])?;
    let (out_r, out_w) = Channel::create().map_err(|e| format!("channel: {e}"))?;
    // An input whose writer is gone: the program reads end-of-file at once.
    let (in_r, in_w) = Channel::create().map_err(|e| format!("channel: {e}"))?;
    drop(in_w);
    let p = Command::new(&path)
        .args(words[1..].iter().map(String::as_str))
        .handle(in_r.into_handle())
        .handle(out_w.into_handle())
        .spawn()
        .map_err(|e| match e {
            Error::NOT_FOUND => format!("{}: command not found (no {path})", words[0]),
            e => format!("{}: cannot start: {e}", words[0]),
        })?;
    let mut keep = Keep::new(max);
    let mut buf = Vec::new();
    let mut hs = Vec::new();
    let mut closed = false;
    let mut c = Captured {
        status: None,
        output: Vec::new(),
        omitted: 0,
        timed_out: false,
        interrupted: false,
    };
    loop {
        // Drain what is there.
        loop {
            match out_r.read(&mut buf, &mut hs) {
                Ok(()) => keep.push(&buf),
                Err(Error::SHOULD_WAIT) => break,
                Err(_) => {
                    closed = true;
                    break;
                }
            }
        }
        if let Ok(Some(code)) = p.try_wait()
            && closed
        {
            c.status = Some(code);
            break;
        }
        // Output closed and the process gone, or wait for either (plus Ctrl-C).
        let mut items: [WaitItem; 2] = [wait_item(&p, signals::TERMINATED), WaitItem::default()];
        let mut n = 1;
        if !closed {
            items[1] = wait_item(&out_r, signals::READABLE | signals::PEER_CLOSED);
            n = 2;
        }
        match input.wait(&items[..n], Some(deadline)) {
            Wake::Interrupt => {
                c.interrupted = true;
                break;
            }
            Wake::Timeout => {
                c.timed_out = true;
                break;
            }
            Wake::Ready | Wake::Hangup => {}
        }
    }
    if c.status.is_none() {
        let _ = p.kill();
        let _ = p.wait();
        // Whatever it wrote before it died.
        while out_r.read(&mut buf, &mut hs).is_ok() {
            keep.push(&buf);
        }
    }
    let (output, omitted) = keep.finish();
    c.output = output;
    c.omitted = omitted;
    Ok(c)
}

/// The first `max * 2 / 3` bytes and the last `max / 3`; the rest is counted.
struct Keep {
    head: Vec<u8>,
    tail: Vec<u8>,
    head_max: usize,
    tail_max: usize,
    omitted: u64,
}

impl Keep {
    fn new(max: usize) -> Keep {
        Keep {
            head: Vec::new(),
            tail: Vec::new(),
            head_max: max * 2 / 3,
            tail_max: max - max * 2 / 3,
            omitted: 0,
        }
    }

    fn push(&mut self, mut b: &[u8]) {
        if self.head.len() < self.head_max {
            let n = b.len().min(self.head_max - self.head.len());
            self.head.extend_from_slice(&b[..n]);
            b = &b[n..];
        }
        self.tail.extend_from_slice(b);
        if self.tail.len() > self.tail_max * 2 {
            let cut = self.tail.len() - self.tail_max;
            self.omitted += cut as u64;
            self.tail.drain(..cut);
        }
    }

    fn finish(mut self) -> (Vec<u8>, u64) {
        if self.tail.len() > self.tail_max {
            let cut = self.tail.len() - self.tail_max;
            self.omitted += cut as u64;
            self.tail.drain(..cut);
        }
        if self.omitted > 0 {
            self.head.extend_from_slice(
                format!("\n[... {} bytes omitted ...]\n", self.omitted).as_bytes(),
            );
        }
        self.head.extend_from_slice(&self.tail);
        (self.head, self.omitted)
    }
}
