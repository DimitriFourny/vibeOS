//! tail: the last lines of files or of its input. `tail [-n N | -N] [FILE...]` (10 lines by
//! default); with several files each starts with `==> FILE <==`. Memory: the last N lines.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::collections::VecDeque;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write;

use vibe_rt::cli::{Io, Out};
use vibe_rt::fs::File;
use vibe_rt::io::Read;
use vibe_rt::process;

vibe_rt::entry!(main);

fn main() -> i32 {
    let mut io = Io::take();
    let args: Vec<&str> = process::args().skip(1).collect();
    let Some((n, files)) = count_arg(&args) else {
        let _ = io.err().write_str("usage: tail [-n N | -N] [FILE...]\n");
        return 2;
    };
    if files.is_empty() {
        return match io.input.take() {
            Some(mut i) => tail(&mut i, n, &mut io.out).map_or(1, |_| 0),
            None => 0,
        };
    }
    let mut status = 0;
    for (k, f) in files.iter().enumerate() {
        if files.len() > 1 {
            let _ = writeln!(io.out, "{}==> {f} <==", if k > 0 { "\n" } else { "" });
        }
        let r = File::open(f).and_then(|mut file| tail(&mut file, n, &mut io.out));
        if let Err(e) = r {
            let _ = writeln!(io.err(), "tail: {f}: {e}");
            status = 1;
        }
    }
    status
}

/// `-n N`, `-nN` or `-N` first (default 10); the rest are files.
fn count_arg<'a>(args: &'a [&'a str]) -> Option<(usize, &'a [&'a str])> {
    match args {
        ["-n", n, rest @ ..] => Some((n.parse().ok()?, rest)),
        [a, rest @ ..] if a.starts_with("-n") => Some((a[2..].parse().ok()?, rest)),
        [a, rest @ ..] if a.len() > 1 && a.starts_with('-') => Some((a[1..].parse().ok()?, rest)),
        rest => Some((10, rest)),
    }
}

fn tail(r: &mut dyn Read, n: usize, out: &mut Out) -> vibe_rt::Result<()> {
    let mut lines: VecDeque<Vec<u8>> = VecDeque::new();
    let mut cur: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let k = r.read(&mut buf)?;
        if k == 0 {
            break;
        }
        for &b in &buf[..k] {
            cur.push(b);
            if b == b'\n' {
                if n == 0 {
                    cur.clear();
                    continue;
                }
                if lines.len() == n {
                    // Reuse the oldest line's buffer.
                    let mut old = lines.pop_front().unwrap_or_default();
                    old.clear();
                    lines.push_back(core::mem::replace(&mut cur, old));
                } else {
                    lines.push_back(core::mem::take(&mut cur));
                }
            }
        }
    }
    if !cur.is_empty() && n > 0 {
        if lines.len() == n {
            lines.pop_front();
        }
        lines.push_back(cur);
    }
    for l in &lines {
        out.write_bytes(l);
    }
    out.flush();
    Ok(())
}
