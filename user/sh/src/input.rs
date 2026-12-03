//! Input of the commands that run in the shell (`read`, `cat` without files): the shell's own
//! input, or a redirection (`< file`, a here-document, a pipe) pushed for one command.
//!
//! Reads are buffered. A program started afterwards on the same input gets what the shell has
//! not consumed: for a file the shell seeks back over its buffer first; a channel cannot be
//! rewound, so bytes of a message the shell already took stay with the shell (as with any
//! shell reading a pipe in blocks).
//!
//! Every blocking read also watches for Ctrl-C.

use alloc::string::String;
use alloc::vec::Vec;

use sh::read;
use vibe_rt::abi::{fs as vfs, obj, rights, signals};
use vibe_rt::channel::Channel;
use vibe_rt::fs::File;
use vibe_rt::io::Stream;
use vibe_rt::lineedit::Editor;
use vibe_rt::{Error, Handle, sys};

use crate::Shell;
use crate::shell::Mode;
use crate::term::Got;

/// Longest line `read` takes (the rest stays for the next one).
pub const LINE_MAX: usize = 1 << 20;

pub struct In {
    pub s: Stream,
    pub buf: Vec<u8>,
    pub file: bool,
}

impl In {
    pub fn new(s: Stream) -> In {
        let file = s.handle().info().is_ok_and(|i| i.obj_type == obj::FILE);
        In {
            s,
            buf: Vec::new(),
            file,
        }
    }
}

/// Gives a file back the bytes read ahead (for a program that reads it next).
fn unread(s: &Stream, buf: &mut Vec<u8>, file: bool) {
    if file && !buf.is_empty() {
        let _ = sys::file_seek(s.handle().raw(), -(buf.len() as i64), vfs::SEEK_CUR);
        buf.clear();
    }
}

impl Shell {
    fn own_input_is_file(&self) -> bool {
        self.input
            .handle()
            .info()
            .is_ok_and(|i| i.obj_type == obj::FILE)
    }

    /// The input a program started now gets (a duplicate).
    pub fn child_input(&mut self, background: bool) -> Result<Handle, Error> {
        if let Some(top) = self.inputs.last_mut() {
            unread(&top.s, &mut top.buf, top.file);
            return top.s.handle().duplicate(rights::SAME);
        }
        if !background && self.shares_input() {
            if self.mode != Mode::Interactive && self.own_input_is_file() {
                unread(&self.input, &mut self.pending, true);
            }
            return self.input.handle().duplicate(rights::SAME);
        }
        // End of input at once.
        Channel::create().map(|(a, _)| a.into_handle())
    }

    /// The first command of a job with no `<` reads the shell's own input (the terminal's
    /// queue, or a script's input) when it runs in the foreground in a terminal or a script;
    /// otherwise it gets an empty input.
    pub fn shares_input(&self) -> bool {
        match self.mode {
            Mode::Interactive => self.term.ctl.is_some(),
            Mode::Script | Mode::Stage => true,
        }
    }

    /// The person types the input (lines are edited, echoed).
    pub fn typed_input(&self) -> bool {
        self.inputs.is_empty() && (self.mode == Mode::Interactive || self.term.ctl.is_some())
    }

    /// Takes up to `max` buffered bytes of the current input.
    fn take_buffered(&mut self, max: usize) -> Vec<u8> {
        let buf = match self.inputs.last_mut() {
            Some(i) => &mut i.buf,
            None => &mut self.pending,
        };
        let n = buf.len().min(max);
        buf.drain(..n).collect()
    }

    /// Reads more of the current input into its buffer: the count, `Some(0)` at the end,
    /// `None` on Ctrl-C.
    fn fill(&mut self) -> Option<usize> {
        let mut b = [0u8; 4096];
        loop {
            let r = match self.inputs.last_mut() {
                Some(i) => i.s.try_read(&mut b),
                None => self.input.try_read(&mut b),
            };
            match r {
                Ok(0) => return Some(0),
                Ok(n) => {
                    match self.inputs.last_mut() {
                        Some(i) => i.buf.extend_from_slice(&b[..n]),
                        None => self.pending.extend_from_slice(&b[..n]),
                    }
                    return Some(n);
                }
                Err(Error::SHOULD_WAIT) => {
                    let raw = match self.inputs.last() {
                        Some(i) => i.s.handle().raw(),
                        None => self.input.handle().raw(),
                    };
                    self.flush_out();
                    if !self.block_on(raw, signals::READABLE | signals::PEER_CLOSED) {
                        return None;
                    }
                }
                Err(_) => return Some(0),
            }
        }
    }

    /// One line of input without its newline, and whether the input ended (then the line may
    /// be partial or empty). `None` on Ctrl-C.
    fn input_line(&mut self) -> Option<(String, bool)> {
        if self.typed_input() {
            let mut ed = Editor::new(self.term.cols());
            ed.set_auto_history(false);
            return match self.edit(&mut ed, "", false) {
                Got::Line(l) => Some((l, false)),
                Got::Eof => Some((String::new(), true)),
                Got::Cancel => {
                    self.interrupted = true;
                    self.status = 130;
                    None
                }
            };
        }
        let mut line = Vec::new();
        loop {
            let buf = match self.inputs.last_mut() {
                Some(i) => &mut i.buf,
                None => &mut self.pending,
            };
            if let Some(i) = buf.iter().position(|&b| b == b'\n') {
                line.extend_from_slice(&buf[..i]);
                buf.drain(..=i);
                return Some((lossy(line), false));
            }
            line.append(buf);
            if line.len() >= LINE_MAX {
                return Some((lossy(line), false));
            }
            if self.fill()? == 0 {
                return Some((lossy(line), true));
            }
        }
    }

    /// `read`'s line: without `raw`, a `\` ending a line joins the next one, up to
    /// [`LINE_MAX`] bytes in all (the rest is the next line).
    pub fn read_line(&mut self, raw: bool) -> Option<(String, bool)> {
        let mut acc = String::new();
        loop {
            let (l, end) = self.input_line()?;
            if !raw && !end && read::continues(&l) && acc.len() + l.len() < LINE_MAX {
                acc.push_str(&l[..l.len() - 1]);
                continue;
            }
            acc.push_str(&l);
            return Some((acc, end));
        }
    }

    /// `cat` without files: copies the input to the output until it ends (or Ctrl-C, or the
    /// output is gone).
    pub fn copy_input(&mut self) {
        self.copy_input_to(&[]);
    }

    /// [`Self::copy_input`], each piece also written to `files` (`tee`).
    pub fn copy_input_to(&mut self, files: &[File]) {
        loop {
            let chunk = self.take_buffered(64 * 1024);
            if !chunk.is_empty() {
                for f in files {
                    if f.write_all(&chunk).is_err() {
                        self.failed = true;
                    }
                }
                // Passed on as it comes (the input may be a person typing).
                if self.write_out(&chunk).is_err() || !self.flush_out() {
                    self.failed = true;
                    return;
                }
                continue;
            }
            match self.fill() {
                Some(0) => return,
                Some(_) => {}
                None => return,
            }
        }
    }
}

fn lossy(v: Vec<u8>) -> String {
    String::from_utf8(v).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}
