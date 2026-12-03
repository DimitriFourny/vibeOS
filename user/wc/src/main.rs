//! wc: counts lines, words and bytes of files or of its input.
//! `wc [-l] [-w] [-c] [FILE...]` (all three by default; a total after several files).

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write;

use vibe_rt::cli::{Io, Out};
use vibe_rt::fs::File;
use vibe_rt::io::Read;
use vibe_rt::process;

vibe_rt::entry!(main);

#[derive(Clone, Copy, Default)]
struct Counts {
    lines: u64,
    words: u64,
    bytes: u64,
}

fn main() -> i32 {
    let mut io = Io::take();
    let (mut l, mut w, mut c) = (false, false, false);
    let mut files: Vec<&str> = Vec::new();
    for a in process::args().skip(1) {
        if a.len() > 1 && a.starts_with('-') && files.is_empty() {
            for ch in a[1..].chars() {
                match ch {
                    'l' => l = true,
                    'w' => w = true,
                    'c' => c = true,
                    _ => {
                        let _ = io.err().write_str("usage: wc [-l] [-w] [-c] [FILE...]\n");
                        return 2;
                    }
                }
            }
        } else {
            files.push(a);
        }
    }
    if !(l || w || c) {
        (l, w, c) = (true, true, true);
    }
    let show = |out: &mut Out, k: Counts, name: &str| {
        let mut first = true;
        for (on, v) in [(l, k.lines), (w, k.words), (c, k.bytes)] {
            if on {
                let _ = write!(out, "{}{:>7}", if first { "" } else { " " }, v);
                first = false;
            }
        }
        let _ = if name.is_empty() {
            writeln!(out)
        } else {
            writeln!(out, " {name}")
        };
    };
    if files.is_empty() {
        let k = match io.input.take() {
            Some(mut i) => count(&mut i),
            None => Ok(Counts::default()),
        };
        return match k {
            Ok(k) => {
                show(&mut io.out, k, "");
                0
            }
            Err(e) => {
                let _ = writeln!(io.err(), "wc: {e}");
                1
            }
        };
    }
    let mut total = Counts::default();
    let mut status = 0;
    for f in &files {
        match File::open(f).and_then(|mut file| count(&mut file)) {
            Ok(k) => {
                total.lines += k.lines;
                total.words += k.words;
                total.bytes += k.bytes;
                show(&mut io.out, k, f);
            }
            Err(e) => {
                let _ = writeln!(io.err(), "wc: {f}: {e}");
                status = 1;
            }
        }
    }
    if files.len() > 1 {
        show(&mut io.out, total, "total");
    }
    status
}

fn count(r: &mut dyn Read) -> vibe_rt::Result<Counts> {
    let mut k = Counts::default();
    let mut buf = vec![0u8; 64 * 1024];
    let mut in_word = false;
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            return Ok(k);
        }
        k.bytes += n as u64;
        for &b in &buf[..n] {
            if b == b'\n' {
                k.lines += 1;
            }
            let space = matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c);
            if !space && !in_word {
                k.words += 1;
            }
            in_word = !space;
        }
    }
}
