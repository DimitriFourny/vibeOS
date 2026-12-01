//! grep: prints the lines that contain a fixed string (no regular expressions).
//!
//! `grep [-i] [-n] [-v] [-r] [-l] TEXT [FILE...]`: `-i` ignores ASCII case, `-n` numbers the
//! lines, `-v` prints the lines that do not match, `-r` searches directories recursively
//! (the working directory without FILEs), `-l` prints only the names of matching files.
//! Without FILEs (and without `-r`) it reads its input. With several files, or `-r`, each
//! line starts with `FILE:`. Status: 0 a line was selected, 1 none, 2 an error.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write;

use vibe_rt::cli::{Io, Out};
use vibe_rt::fs::{self, File, path};
use vibe_rt::io::Read;
use vibe_rt::process;

vibe_rt::entry!(main);

const USAGE: &str = "usage: grep [-i] [-n] [-v] [-r] [-l] TEXT [FILE...]\n";

#[derive(Default)]
struct Opts {
    icase: bool,
    number: bool,
    invert: bool,
    recursive: bool,
    list: bool,
    /// Prefix lines with the file name.
    names: bool,
}

fn main() -> i32 {
    let mut io = Io::take();
    let mut o = Opts::default();
    let mut ops: Vec<&str> = Vec::new();
    let mut flags_done = false;
    for a in process::args().skip(1) {
        if !flags_done && a == "--" {
            flags_done = true;
        } else if !flags_done && ops.is_empty() && a.len() > 1 && a.starts_with('-') {
            for c in a[1..].chars() {
                match c {
                    'i' => o.icase = true,
                    'n' => o.number = true,
                    'v' => o.invert = true,
                    'r' | 'R' => o.recursive = true,
                    'l' => o.list = true,
                    _ => {
                        let _ = write!(io.out, "grep: unknown option -{c}\n{USAGE}");
                        return 2;
                    }
                }
            }
        } else {
            ops.push(a);
        }
    }
    let Some((pat, files)) = ops.split_first() else {
        let _ = io.out.write_str(USAGE);
        return 2;
    };
    let pat: Vec<u8> = if o.icase {
        pat.bytes().map(|b| b.to_ascii_lowercase()).collect()
    } else {
        Vec::from(pat.as_bytes())
    };
    let mut files: Vec<String> = files.iter().map(|f| String::from(*f)).collect();
    o.names = files.len() > 1 || o.recursive;
    let mut st = Status::default();
    // `grep -r TEXT` names files `a/b`; `grep -r TEXT .` names them `./a/b`.
    let implicit = files.is_empty();
    if files.is_empty() {
        if o.recursive {
            files.push(String::from("."));
        } else {
            if let Some(mut input) = io.input.take() {
                search(&mut input, "(input)", &o, &pat, &mut io.out, &mut st);
            }
            return st.code();
        }
    }
    // Depth-first, in name order, without recursion.
    files.reverse();
    while let Some(f) = files.pop() {
        match fs::metadata(&f) {
            Ok(m) if m.is_dir() => {
                if !o.recursive {
                    let _ = writeln!(io.out, "grep: {f}: is a directory");
                    st.error = true;
                    continue;
                }
                match fs::read_dir(&f) {
                    Ok(rd) => {
                        let mut names: Vec<String> = rd.flatten().map(|e| e.name).collect();
                        names.sort_unstable();
                        for n in names.into_iter().rev() {
                            files.push(if implicit && f == "." {
                                n
                            } else {
                                path::join(&f, &n)
                            });
                        }
                    }
                    Err(e) => {
                        let _ = writeln!(io.out, "grep: {f}: {e}");
                        st.error = true;
                    }
                }
            }
            Ok(_) => match File::open(&f) {
                Ok(mut file) => search(&mut file, &f, &o, &pat, &mut io.out, &mut st),
                Err(e) => {
                    let _ = writeln!(io.out, "grep: {f}: {e}");
                    st.error = true;
                }
            },
            Err(e) => {
                let _ = writeln!(io.out, "grep: {f}: {e}");
                st.error = true;
            }
        }
    }
    st.code()
}

#[derive(Default)]
struct Status {
    selected: bool,
    error: bool,
}

impl Status {
    fn code(&self) -> i32 {
        if self.error {
            2
        } else if self.selected {
            0
        } else {
            1
        }
    }
}

fn contains(line: &[u8], pat: &[u8], icase: bool) -> bool {
    if pat.is_empty() {
        return true;
    }
    line.windows(pat.len()).any(|w| {
        if icase {
            w.iter().zip(pat).all(|(a, b)| a.to_ascii_lowercase() == *b)
        } else {
            w == pat
        }
    })
}

fn search(r: &mut dyn Read, name: &str, o: &Opts, pat: &[u8], out: &mut Out, st: &mut Status) {
    let mut buf = vec![0u8; 64 * 1024];
    let mut line: Vec<u8> = Vec::new();
    let mut n = 0u64;
    let mut emit = |l: &[u8], out: &mut Out| -> bool {
        n += 1;
        if contains(l, pat, o.icase) == o.invert {
            return true;
        }
        st.selected = true;
        if o.list {
            let _ = writeln!(out, "{name}");
            return false;
        }
        if o.names {
            let _ = write!(out, "{name}:");
        }
        if o.number {
            let _ = write!(out, "{n}:");
        }
        out.write_bytes(l);
        out.write_bytes(b"\n");
        true
    };
    loop {
        let k = match r.read(&mut buf) {
            Ok(0) => break,
            Ok(k) => k,
            Err(e) => {
                let _ = writeln!(out, "grep: {name}: {e}");
                st.error = true;
                return;
            }
        };
        let mut rest = &buf[..k];
        while let Some(i) = rest.iter().position(|&b| b == b'\n') {
            let go = if line.is_empty() {
                emit(&rest[..i], out)
            } else {
                line.extend_from_slice(&rest[..i]);
                let l = core::mem::take(&mut line);
                emit(&l, out)
            };
            if !go {
                return;
            }
            rest = &rest[i + 1..];
        }
        line.extend_from_slice(rest);
    }
    if !line.is_empty() {
        emit(&line, out);
    }
}
