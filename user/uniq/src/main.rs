//! uniq: collapses runs of equal adjacent lines (sort first to collapse all duplicates).
//!
//! `uniq [-c] [-d] [-u] [-i] [FILE]`: `-c` prefixes each line with its run's length, `-d`
//! prints only lines that were repeated, `-u` only lines that were not, `-i` ignores ASCII
//! case. Reads FILE or the input; streams (memory: two lines). Status: 0, 1 on an error.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use core::fmt::Write;

use vibe_rt::cli::{Io, Out};
use vibe_rt::fs::File;
use vibe_rt::io::Read;
use vibe_rt::process;
use vibe_text::lines::{LineReader, push_u64_width};

vibe_rt::entry!(main);

const USAGE: &str = "usage: uniq [-c] [-d] [-u] [-i] [FILE]\n";

#[derive(Default)]
struct Opts {
    count: bool,
    dups: bool,
    singles: bool,
    icase: bool,
}

fn main() -> i32 {
    let mut io = Io::take();
    let mut o = Opts::default();
    let mut files: Vec<&str> = Vec::new();
    for a in process::args().skip(1) {
        if a.len() > 1 && a.starts_with('-') && files.is_empty() {
            for c in a[1..].chars() {
                match c {
                    'c' => o.count = true,
                    'd' => o.dups = true,
                    'u' => o.singles = true,
                    'i' => o.icase = true,
                    _ => {
                        let _ = write!(io.err(), "uniq: unknown option -{c}\n{USAGE}");
                        return 1;
                    }
                }
            }
        } else {
            files.push(a);
        }
    }
    if files.len() > 1 {
        let _ = io.err().write_str(USAGE);
        return 1;
    }
    let r = match files.first() {
        Some(f) if *f != "-" => match File::open(f) {
            Ok(mut file) => uniq(&mut file, &o, &mut io.out),
            Err(e) => Err(e),
        },
        _ => match io.input.take() {
            Some(mut i) => uniq(&mut i, &o, &mut io.out),
            None => Ok(()),
        },
    };
    match r {
        Ok(()) => 0,
        Err(e) => {
            let _ = writeln!(
                io.err(),
                "uniq: {}: {e}",
                files.first().unwrap_or(&"(input)")
            );
            1
        }
    }
}

fn same(a: &[u8], b: &[u8], icase: bool) -> bool {
    if icase {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn uniq(r: &mut dyn Read, o: &Opts, out: &mut Out) -> vibe_rt::Result<()> {
    let mut lr = LineReader::new();
    let mut prev: Vec<u8> = Vec::new();
    let mut n: u64 = 0;
    let mut line = Vec::new();
    let mut emit = |l: &[u8], n: u64, out: &mut Out| {
        if (o.dups && n < 2) || (o.singles && n > 1) {
            return;
        }
        line.clear();
        if o.count {
            push_u64_width(&mut line, n, 7);
            line.push(b' ');
        }
        line.extend_from_slice(l);
        line.push(b'\n');
        out.write_bytes(&line);
    };
    while let Some((l, _)) = lr.next_line(&mut |b| r.read(b))? {
        if n > 0 && same(&prev, l, o.icase) {
            n += 1;
            continue;
        }
        if n > 0 {
            emit(&prev, n, out);
        }
        prev.clear();
        prev.extend_from_slice(l);
        n = 1;
    }
    if n > 0 {
        emit(&prev, n, out);
    }
    Ok(())
}
