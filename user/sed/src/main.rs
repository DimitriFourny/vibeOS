//! sed: the stream editor (the script language is documented in `vibe_text::sed`).
//!
//! `sed [-n] [-E|-r] [-i[SUFFIX]] [-e SCRIPT]... [-f FILE]... [SCRIPT] [FILE...]`: `-n` no
//! automatic printing, `-E`/`-r` extended regular expressions (default: basic, `\(..\)`),
//! `-e`/`-f` add script text (joined by newlines; without them the first operand is the
//! script), `-i` edits each FILE in place (written to a temporary file, then renamed over
//! it; with SUFFIX the original is kept as FILE+SUFFIX; line numbers and `$` are per file).
//! Without `-i`, the FILEs (or the input) form one stream. Streams (memory: a few lines).
//! Status: 0; `q`/`Q`'s code; 1 a bad script or usage; 2 an input could not be read; 4 an
//! output could not be written.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write;

use vibe_rt::cli::Io;
use vibe_rt::fs::{self, File};
use vibe_rt::io::{Read, Stream};
use vibe_rt::process;
use vibe_text::lines::LineReader;
use vibe_text::sed::{Exec, Input, Script, Status};

vibe_rt::entry!(main);

const USAGE: &str =
    "usage: sed [-n] [-E] [-i[SUFFIX]] [-e SCRIPT]... [-f FILE]... [SCRIPT] [FILE...]\n";

enum Src {
    File(File),
    Stdin(Stream),
}

impl Src {
    fn read(&mut self, b: &mut [u8]) -> vibe_rt::Result<usize> {
        match self {
            Src::File(f) => f.read(b),
            Src::Stdin(s) => s.read(b),
        }
    }
}

/// The input files as one stream of lines, with one line of look-ahead.
struct Lines {
    srcs: Vec<(String, Src)>,
    cur: usize,
    reader: LineReader,
    peeked: Option<(Vec<u8>, bool)>,
    spare: Vec<u8>,
    errors: Vec<String>,
}

impl Lines {
    fn new(srcs: Vec<(String, Src)>) -> Lines {
        Lines {
            srcs,
            cur: 0,
            reader: LineReader::new(),
            peeked: None,
            spare: Vec::new(),
            errors: Vec::new(),
        }
    }

    fn read_raw(&mut self, buf: &mut Vec<u8>) -> Option<bool> {
        while self.cur < self.srcs.len() {
            let (name, src) = &mut self.srcs[self.cur];
            match self.reader.next_line(&mut |b| src.read(b)) {
                Ok(Some((l, nl))) => {
                    buf.clear();
                    buf.extend_from_slice(l);
                    return Some(nl);
                }
                Ok(None) => {}
                Err(e) => self.errors.push(format!("sed: {name}: {e}")),
            }
            self.cur += 1;
            self.reader = LineReader::new();
        }
        None
    }
}

impl Input for Lines {
    fn next_line(&mut self, buf: &mut Vec<u8>) -> Option<bool> {
        if let Some((l, nl)) = self.peeked.take() {
            self.spare = core::mem::replace(buf, l);
            return Some(nl);
        }
        self.read_raw(buf)
    }

    fn is_last(&mut self) -> bool {
        if self.peeked.is_some() {
            return false;
        }
        let mut b = core::mem::take(&mut self.spare);
        match self.read_raw(&mut b) {
            Some(nl) => {
                self.peeked = Some((b, nl));
                false
            }
            None => true,
        }
    }
}

/// Buffered writes to a file, remembering the first error.
struct FileOut {
    f: File,
    buf: Vec<u8>,
    err: Option<vibe_rt::Error>,
}

impl FileOut {
    fn write(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
        if self.buf.len() >= 64 * 1024 {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if self.err.is_none()
            && let Err(e) = self.f.write_all(&self.buf)
        {
            self.err = Some(e);
        }
        self.buf.clear();
    }
}

fn main() -> i32 {
    let mut io = Io::take();
    let mut quiet = false;
    let mut extended = false;
    let mut in_place: Option<&str> = None;
    let mut script: Option<Vec<u8>> = None;
    let mut operands: Vec<&str> = Vec::new();
    let mut args = process::args().skip(1);
    let mut opts_done = false;
    let add = |script: &mut Option<Vec<u8>>, text: &[u8]| {
        let s = script.get_or_insert_with(Vec::new);
        if !s.is_empty() {
            s.push(b'\n');
        }
        s.extend_from_slice(text);
    };
    while let Some(a) = args.next() {
        if opts_done || a == "-" || !a.starts_with('-') {
            operands.push(a);
            continue;
        }
        if a == "--" {
            opts_done = true;
            continue;
        }
        if a == "--quiet" || a == "--silent" {
            quiet = true;
            continue;
        }
        if a == "--regexp-extended" {
            extended = true;
            continue;
        }
        for (i, c) in a.char_indices().skip(1) {
            match c {
                'n' => quiet = true,
                'E' | 'r' => extended = true,
                's' => {}
                'i' => {
                    in_place = Some(&a[i + 1..]);
                    break;
                }
                'e' | 'f' => {
                    let rest = &a[i + 1..];
                    let Some(v) = (if rest.is_empty() {
                        args.next()
                    } else {
                        Some(rest)
                    }) else {
                        let _ = write!(io.err(), "sed: option -{c} needs a value\n{USAGE}");
                        return 1;
                    };
                    if c == 'e' {
                        add(&mut script, v.as_bytes());
                    } else {
                        match fs::read(v) {
                            Ok(mut t) => {
                                if t.last() == Some(&b'\n') {
                                    t.pop();
                                }
                                add(&mut script, &t);
                            }
                            Err(e) => {
                                let _ = writeln!(io.err(), "sed: {v}: {e}");
                                return 1;
                            }
                        }
                    }
                    break;
                }
                _ => {
                    let _ = write!(io.err(), "sed: unknown option -{c}\n{USAGE}");
                    return 1;
                }
            }
        }
    }
    let script = match script {
        Some(s) => s,
        None => {
            if operands.is_empty() {
                let _ = io.err().write_str(USAGE);
                return 1;
            }
            Vec::from(operands.remove(0).as_bytes())
        }
    };
    let script = match Script::parse(&script, extended) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(io.err(), "sed: -e expression, {e}");
            return 1;
        }
    };
    if let Some(suffix) = in_place {
        if operands.is_empty() {
            let _ = writeln!(io.err(), "sed: -i needs files to edit");
            return 1;
        }
        return edit_in_place(&script, quiet, suffix, &operands, &mut io);
    }
    // One stream over every input.
    let mut srcs = Vec::new();
    let mut status = 0;
    if operands.is_empty() {
        operands.push("-");
    }
    for f in operands {
        if f == "-" {
            if let Some(i) = io.input.take() {
                srcs.push((String::from("(input)"), Src::Stdin(i)));
            }
            continue;
        }
        match File::open(f) {
            Ok(file) if file.metadata().is_ok_and(|m| m.is_dir()) => {
                let _ = writeln!(io.err(), "sed: couldn't edit {f}: not a regular file");
                status = 2;
            }
            Ok(file) => srcs.push((String::from(f), Src::File(file))),
            Err(e) => {
                let _ = writeln!(io.err(), "sed: can't read {f}: {e}");
                status = 2;
            }
        }
    }
    let mut lines = Lines::new(srcs);
    let mut ex = Exec::new(&script, quiet);
    let out = &mut io.out;
    let st = ex.run(&mut lines, &mut |b: &[u8]| out.write_bytes(b));
    for e in &lines.errors {
        let _ = writeln!(io.err(), "{e}");
        status = 2;
    }
    match st {
        Status::Quit(c) if status == 0 => c,
        _ => status,
    }
}

fn edit_in_place(script: &Script, quiet: bool, suffix: &str, files: &[&str], io: &mut Io) -> i32 {
    let mut status = 0;
    for f in files {
        let file = match File::open(f) {
            Ok(file) if file.metadata().is_ok_and(|m| m.is_dir()) => {
                let _ = writeln!(io.err(), "sed: couldn't edit {f}: not a regular file");
                status = 4;
                continue;
            }
            Ok(file) => file,
            Err(e) => {
                let _ = writeln!(io.err(), "sed: can't read {f}: {e}");
                status = 2;
                continue;
            }
        };
        let Some((tmp, out)) = temp_beside(f) else {
            let _ = writeln!(
                io.err(),
                "sed: {f}: cannot create a temporary file beside it"
            );
            status = 4;
            continue;
        };
        let mut w = FileOut {
            f: out,
            buf: Vec::new(),
            err: None,
        };
        let mut lines = Lines::new(vec![(String::from(*f), Src::File(file))]);
        let mut ex = Exec::new(script, quiet);
        let st = ex.run(&mut lines, &mut |b: &[u8]| w.write(b));
        w.flush();
        let read_failed = !lines.errors.is_empty();
        for e in &lines.errors {
            let _ = writeln!(io.err(), "{e}");
        }
        let synced = w.err.is_none() && w.f.sync_all().is_ok();
        drop(lines);
        let FileOut { f: out, err, .. } = w;
        drop(out);
        // Never replace a file with output from a partial read or a failed write.
        if read_failed || !synced {
            let _ = fs::remove_file(&tmp);
            if !read_failed {
                let _ = writeln!(
                    io.err(),
                    "sed: {f}: writing failed: {}",
                    err.unwrap_or(vibe_rt::Error::IO)
                );
            }
            status = if read_failed { 2 } else { 4 };
            continue;
        }
        if !suffix.is_empty() {
            let backup = format!("{f}{suffix}");
            if let Err(e) = fs::copy(f, &backup) {
                let _ = writeln!(io.err(), "sed: {backup}: {e}");
                let _ = fs::remove_file(&tmp);
                status = 4;
                continue;
            }
        }
        if let Err(e) = fs::rename(&tmp, f) {
            let _ = writeln!(io.err(), "sed: {f}: {e}");
            let _ = fs::remove_file(&tmp);
            status = 4;
            continue;
        }
        if let Status::Quit(c) = st {
            return if status == 0 { c } else { status };
        }
    }
    status
}

/// A new file next to `path` (same directory, so a rename replaces `path` atomically).
fn temp_beside(path: &str) -> Option<(String, File)> {
    for n in 0..100 {
        let t = format!("{path}.sed{n}~");
        match File::create_new(&t) {
            Ok(f) => return Some((t, f)),
            Err(vibe_rt::Error::ALREADY_EXISTS) => continue,
            Err(_) => return None,
        }
    }
    None
}
