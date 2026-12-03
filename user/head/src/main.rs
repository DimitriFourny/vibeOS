//! head: the first lines of files or of its input. `head [-n N | -N] [FILE...]` (10 lines by
//! default); with several files each starts with `==> FILE <==`. It stops reading as soon as
//! it has them, so `producer | head` ends the pipeline early.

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

fn main() -> i32 {
    let mut io = Io::take();
    let args: Vec<&str> = process::args().skip(1).collect();
    let Some((n, files)) = count_arg(&args) else {
        let _ = io.err().write_str("usage: head [-n N | -N] [FILE...]\n");
        return 2;
    };
    if files.is_empty() {
        return match io.input.take() {
            Some(mut i) => head(&mut i, n, &mut io.out).map_or(1, |_| 0),
            None => 0,
        };
    }
    let mut status = 0;
    for (k, f) in files.iter().enumerate() {
        if files.len() > 1 {
            let _ = writeln!(io.out, "{}==> {f} <==", if k > 0 { "\n" } else { "" });
        }
        let r = File::open(f).and_then(|mut file| head(&mut file, n, &mut io.out));
        if let Err(e) = r {
            let _ = writeln!(io.err(), "head: {f}: {e}");
            status = 1;
        }
    }
    status
}

/// `-n N`, `-nN` or `-N` first (default 10); the rest are files.
fn count_arg<'a>(args: &'a [&'a str]) -> Option<(u64, &'a [&'a str])> {
    match args {
        ["-n", n, rest @ ..] => Some((n.parse().ok()?, rest)),
        [a, rest @ ..] if a.starts_with("-n") => Some((a[2..].parse().ok()?, rest)),
        [a, rest @ ..] if a.len() > 1 && a.starts_with('-') => Some((a[1..].parse().ok()?, rest)),
        rest => Some((10, rest)),
    }
}

fn head(r: &mut dyn Read, mut n: u64, out: &mut Out) -> vibe_rt::Result<()> {
    let mut buf = vec![0u8; 16 * 1024];
    while n > 0 {
        let k = r.read(&mut buf)?;
        if k == 0 {
            break;
        }
        let mut end = k;
        for (i, &b) in buf[..k].iter().enumerate() {
            if b == b'\n' {
                n -= 1;
                if n == 0 {
                    end = i + 1;
                    break;
                }
            }
        }
        out.write_bytes(&buf[..end]);
    }
    out.flush();
    Ok(())
}
