//! find: lists the files under directories. `find [PATH...] [-name PATTERN] [-type f|d]`
//! (the working directory without PATHs). `PATTERN` matches the last component with `*` and
//! `?` (the shell's patterns; quote it so the shell does not expand it first). Depth first,
//! in name order.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use vibe_rt::cli::Io;
use vibe_rt::fs::{self, path};
use vibe_rt::process;

vibe_rt::entry!(main);

const USAGE: &str = "usage: find [PATH...] [-name PATTERN] [-type f|d]\n";

fn main() -> i32 {
    let mut io = Io::take();
    let args: Vec<&str> = process::args().skip(1).collect();
    let mut roots: Vec<String> = Vec::new();
    let mut name: Option<&str> = None;
    let mut kind: Option<bool> = None; // Some(true): directories only
    let mut i = 0;
    while i < args.len() {
        match (args[i], args.get(i + 1)) {
            ("-name", Some(p)) => {
                name = Some(p);
                i += 1;
            }
            ("-type", Some(&"f")) => {
                kind = Some(false);
                i += 1;
            }
            ("-type", Some(&"d")) => {
                kind = Some(true);
                i += 1;
            }
            (a, _) if a.starts_with('-') => {
                let _ = io.err().write_str(USAGE);
                return 2;
            }
            (a, _) => roots.push(String::from(a)),
        }
        i += 1;
    }
    if roots.is_empty() {
        roots.push(String::from("."));
    }
    let mut status = 0;
    // (path, is_dir) still to visit, the next one last.
    let mut todo: Vec<(String, Option<bool>)> =
        roots.into_iter().rev().map(|r| (r, None)).collect();
    while let Some((p, dir)) = todo.pop() {
        let dir = match dir {
            Some(d) => d,
            None => match fs::metadata(&p) {
                Ok(m) => m.is_dir(),
                Err(e) => {
                    let _ = writeln!(io.err(), "find: {p}: {e}");
                    status = 1;
                    continue;
                }
            },
        };
        let base = path::file_name(&p);
        let base = if base.is_empty() { p.as_str() } else { base };
        if kind.is_none_or(|k| k == dir) && name.is_none_or(|n| sh::glob::matches_name(n, base)) {
            let _ = writeln!(io.out, "{p}");
        }
        if !dir {
            continue;
        }
        match fs::read_dir(&p) {
            Ok(rd) => {
                let mut ents: Vec<(String, bool)> =
                    rd.flatten().map(|e| (e.name.clone(), e.is_dir())).collect();
                ents.sort_unstable();
                for (n, d) in ents.into_iter().rev() {
                    todo.push((path::join(&p, &n), Some(d)));
                }
            }
            Err(e) => {
                let _ = writeln!(io.err(), "find: {p}: {e}");
                status = 1;
            }
        }
    }
    status
}
