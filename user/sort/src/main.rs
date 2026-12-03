//! sort: sorts lines of files (or of its input), stably.
//!
//! `sort [-r] [-n] [-f] [-b] [-u] [-s] [-t SEP] [-k N[.C][bfnr][,M[.C][bfnr]]]... [FILE...]`:
//! `-r` reverse, `-n` numeric, `-f` fold case, `-b` ignore leading blanks in keys, `-u` one
//! line per run of equal keys, `-t SEP` field separator (one character; `\t` for a tab;
//! default: runs of blanks, which belong to the field after them), `-k` keys (repeatable;
//! letters after a key apply to it alone). Equal lines keep their input order (`-s` is
//! accepted and changes nothing). Comparison is by bytes (the C locale). `-` is the input.
//! Inputs are read whole: at most 64 MiB in all. Status: 0, or 2 on any trouble.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use core::cmp::Ordering;
use core::fmt::Write;

use vibe_rt::cli::Io;
use vibe_rt::fs::File;
use vibe_rt::io::Read;
use vibe_rt::process;
use vibe_text::fields::{Key, SortSpec};

vibe_rt::entry!(main);

const USAGE: &str = "usage: sort [-rnfbus] [-t SEP] [-k N[.C][bfnr][,M[.C][bfnr]]]... [FILE...]\n";
const MAX_INPUT: usize = 64 << 20;

enum Trouble {
    TooBig,
    NoMemory,
    Io(vibe_rt::Error),
}

/// Appends all of `r` to `buf`, keeping the total under `MAX_INPUT`.
fn read_into(r: &mut dyn Read, buf: &mut Vec<u8>) -> Result<(), Trouble> {
    loop {
        if buf.len() >= MAX_INPUT {
            return Err(Trouble::TooBig);
        }
        if buf.capacity() - buf.len() < 64 * 1024 {
            buf.try_reserve(buf.len().clamp(64 * 1024, 16 << 20))
                .map_err(|_| Trouble::NoMemory)?;
        }
        let len = buf.len();
        let room = (buf.capacity() - len)
            .min(256 * 1024)
            .min(MAX_INPUT + 1 - len);
        buf.resize(len + room, 0);
        match r.read(&mut buf[len..]) {
            Ok(0) => {
                buf.truncate(len);
                return Ok(());
            }
            Ok(n) => buf.truncate(len + n),
            Err(e) => {
                buf.truncate(len);
                return Err(Trouble::Io(e));
            }
        }
    }
}

fn main() -> i32 {
    let mut io = Io::take();
    let mut spec = SortSpec::default();
    let mut unique = false;
    let mut files: Vec<&str> = Vec::new();
    let mut args = process::args().skip(1);
    let mut opts_done = false;
    while let Some(a) = args.next() {
        if opts_done || a == "-" || !a.starts_with('-') {
            files.push(a);
            continue;
        }
        if a == "--" {
            opts_done = true;
            continue;
        }
        for (i, c) in a.char_indices().skip(1) {
            match c {
                'r' | 'n' | 'f' | 'b' => {
                    spec.global.set(c);
                }
                's' => {}
                'u' => unique = true,
                'k' | 't' => {
                    let rest = &a[i + 1..];
                    let Some(v) = (if rest.is_empty() {
                        args.next()
                    } else {
                        Some(rest)
                    }) else {
                        let _ = write!(io.err(), "sort: option -{c} needs a value\n{USAGE}");
                        return 2;
                    };
                    if c == 'k' {
                        match Key::parse(v) {
                            Ok(k) => spec.keys.push(k),
                            Err(e) => {
                                let _ = writeln!(io.err(), "sort: {v}: {e}");
                                return 2;
                            }
                        }
                    } else {
                        let sep = if v == "\\t" { "\t" } else { v };
                        if sep.chars().count() != 1 {
                            let _ = writeln!(io.err(), "sort: the separator must be one character");
                            return 2;
                        }
                        spec.sep = Some(Vec::from(sep.as_bytes()));
                    }
                    break;
                }
                _ => {
                    let _ = write!(io.err(), "sort: unknown option -{c}\n{USAGE}");
                    return 2;
                }
            }
        }
    }
    if files.is_empty() {
        files.push("-");
    }
    let mut data: Vec<u8> = Vec::new();
    for f in &files {
        let r = if *f == "-" {
            match io.input.as_mut() {
                Some(i) => read_into(i, &mut data),
                None => Ok(()),
            }
        } else {
            match File::open(f) {
                Ok(mut file) => read_into(&mut file, &mut data),
                Err(e) => Err(Trouble::Io(e)),
            }
        };
        if let Err(t) = r {
            let _ = match t {
                Trouble::TooBig => writeln!(io.err(), "sort: input larger than 64 MiB: refused"),
                Trouble::NoMemory => writeln!(io.err(), "sort: out of memory reading {f}"),
                Trouble::Io(e) => writeln!(io.err(), "sort: {f}: {e}"),
            };
            return 2;
        }
        if data.last().is_some_and(|&b| b != b'\n') {
            if data.try_reserve(1).is_err() {
                let _ = writeln!(io.err(), "sort: out of memory");
                return 2;
            }
            data.push(b'\n');
        }
    }
    // Line i is data[starts[i]..starts[i+1] - 1] (without its newline).
    let count = data.iter().filter(|&&b| b == b'\n').count();
    let mut starts: Vec<u32> = Vec::new();
    // The stable sort needs half as much again as scratch space: check it is there.
    if starts.try_reserve_exact(count + 1).is_err()
        || Vec::<u32>::new().try_reserve_exact(count).is_err()
    {
        let _ = writeln!(io.err(), "sort: out of memory ({count} lines)");
        return 2;
    }
    starts.push(0);
    for (i, &b) in data.iter().enumerate() {
        if b == b'\n' {
            starts.push(i as u32 + 1);
        }
    }
    let line = |k: u32| -> &[u8] {
        let k = k as usize;
        &data[starts[k] as usize..starts[k + 1] as usize - 1]
    };
    let mut order: Vec<u32> = Vec::new();
    if order.try_reserve_exact(count).is_err() {
        let _ = writeln!(io.err(), "sort: out of memory ({count} lines)");
        return 2;
    }
    order.extend(0..count as u32);
    order.sort_by(|&a, &b| spec.compare(line(a), line(b)));
    let mut prev: Option<u32> = None;
    for &k in &order {
        if unique
            && let Some(p) = prev
            && spec.compare(line(p), line(k)) == Ordering::Equal
        {
            continue;
        }
        prev = Some(k);
        let s = starts[k as usize] as usize;
        let e = starts[k as usize + 1] as usize;
        io.out.write_bytes(&data[s..e]);
    }
    0
}
