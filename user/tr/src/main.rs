//! tr: translates, deletes or squeezes characters of its input.
//!
//! `tr [-c] [-d] [-s] SET1 [SET2]`: `tr SET1 SET2` maps each character of SET1 to the one at
//! the same place in SET2; `-d` deletes SET1's characters; `-s` squeezes runs of one
//! character of the last set given into one; `-c` uses every character *not* in SET1. Sets:
//! characters (UTF-8), ranges `a-z`, `\n \t \\ \NNN` (octal), classes `[:alpha:]` `[:digit:]`
//! `[:space:]` ... (ASCII members), and in SET2 `[c*]` / `[c*N]`. Reads only its input;
//! streams. Status: 0, 1 on an error.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write;

use vibe_rt::cli::Io;
use vibe_rt::process;
use vibe_text::tr::{Options, Tr};

vibe_rt::entry!(main);

const USAGE: &str = "usage: tr [-c] [-d] [-s] SET1 [SET2]\n";

fn main() -> i32 {
    let mut io = Io::take();
    let mut o = Options {
        complement: false,
        delete: false,
        squeeze: false,
    };
    let mut sets: Vec<&str> = Vec::new();
    let mut opts_done = false;
    for a in process::args().skip(1) {
        if !opts_done && sets.is_empty() && a == "--" {
            opts_done = true;
        } else if !opts_done && sets.is_empty() && a.len() > 1 && a.starts_with('-') {
            for c in a[1..].chars() {
                match c {
                    'c' | 'C' => o.complement = true,
                    'd' => o.delete = true,
                    's' => o.squeeze = true,
                    _ => {
                        let _ = write!(io.err(), "tr: unknown option -{c}\n{USAGE}");
                        return 1;
                    }
                }
            }
        } else {
            sets.push(a);
        }
    }
    if sets.is_empty() || sets.len() > 2 {
        let _ = io.err().write_str(USAGE);
        return 1;
    }
    let mut tr = match Tr::new(sets[0].as_bytes(), sets.get(1).map(|s| s.as_bytes()), o) {
        Ok(t) => t,
        Err(e) => {
            let _ = writeln!(io.err(), "tr: {e}");
            return 1;
        }
    };
    let Some(mut input) = io.input.take() else {
        return 0;
    };
    let mut buf = vec![0u8; 64 * 1024];
    let mut out = Vec::new();
    loop {
        let n = match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                let _ = writeln!(io.err(), "tr: {e}");
                return 1;
            }
        };
        out.clear();
        tr.feed(&buf[..n], &mut out);
        io.out.write_bytes(&out);
    }
    out.clear();
    tr.finish(&mut out);
    io.out.write_bytes(&out);
    0
}
