//! diff: compares two files (or directories) line by line, in the unified format.
//!
//! `diff [-u] [-U N] [-q] [-r] A B`: unified output (`-u` is the default and accepted), N
//! lines of context (3), `-q` only says whether the files differ, `-r` compares directories
//! recursively (without it, subdirectories are only named). A file against a directory
//! compares with the file of the same name in it; `-` is the input. A file holding a NUL byte
//! is binary: only "Binary files A and B differ". Each file is read whole, at most 32 MiB;
//! past a work bound (very different large files) the diff stays correct but not minimal.
//! Status: 0 same, 1 different, 2 trouble.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use vibe_rt::cli::Io;
use vibe_rt::fs::{self, File, path};
use vibe_rt::io::Read;
use vibe_rt::process;
use vibe_text::diff::{self, MAX_WORK};

vibe_rt::entry!(main);

const USAGE: &str = "usage: diff [-u] [-U N] [-q] [-r] A B\n";
const MAX_FILE: usize = 32 << 20;

struct Opts {
    context: usize,
    brief: bool,
    recursive: bool,
}

#[derive(Default)]
struct St {
    differ: bool,
    trouble: bool,
}

fn main() -> i32 {
    let mut io = Io::take();
    let mut o = Opts {
        context: 3,
        brief: false,
        recursive: false,
    };
    let mut ops: Vec<&str> = Vec::new();
    let mut args = process::args().skip(1);
    let mut opts_done = false;
    while let Some(a) = args.next() {
        if opts_done || a == "-" || !a.starts_with('-') {
            ops.push(a);
            continue;
        }
        if a == "--" {
            opts_done = true;
            continue;
        }
        if a == "--brief" {
            o.brief = true;
            continue;
        }
        for (i, c) in a.char_indices().skip(1) {
            match c {
                'u' => {}
                'q' => o.brief = true,
                'r' => o.recursive = true,
                'U' => {
                    let rest = &a[i + 1..];
                    let v = if rest.is_empty() {
                        args.next()
                    } else {
                        Some(rest)
                    };
                    match v.and_then(|v| v.parse().ok()) {
                        Some(n) => o.context = n,
                        None => {
                            let _ = io.err().write_str(USAGE);
                            return 2;
                        }
                    }
                    break;
                }
                _ => {
                    let _ = write!(io.err(), "diff: unknown option -{c}\n{USAGE}");
                    return 2;
                }
            }
        }
    }
    let [a, b] = ops[..] else {
        let _ = io.err().write_str(USAGE);
        return 2;
    };
    let mut st = St::default();
    let is_dir = |p: &str| p != "-" && fs::metadata(p).is_ok_and(|m| m.is_dir());
    match (is_dir(a), is_dir(b)) {
        (true, true) => dirs(a, b, &o, &mut io, &mut st),
        (true, false) => files(
            &path::join(a, path::file_name(b)),
            b,
            &o,
            &mut io,
            &mut st,
            false,
        ),
        (false, true) => files(
            a,
            &path::join(b, path::file_name(a)),
            &o,
            &mut io,
            &mut st,
            false,
        ),
        (false, false) => files(a, b, &o, &mut io, &mut st, false),
    }
    if st.trouble { 2 } else { st.differ as i32 }
}

enum Trouble {
    TooBig,
    NoMemory,
    Io(vibe_rt::Error),
}

fn read_all(name: &str, io: &mut Io) -> Result<Vec<u8>, Trouble> {
    let mut buf = Vec::new();
    let mut f;
    let r: &mut dyn Read = if name == "-" {
        match io.input.as_mut() {
            Some(i) => i,
            None => return Ok(buf),
        }
    } else {
        f = File::open(name).map_err(Trouble::Io)?;
        &mut f
    };
    loop {
        if buf.len() > MAX_FILE {
            return Err(Trouble::TooBig);
        }
        if buf.capacity() - buf.len() < 64 * 1024 {
            buf.try_reserve(buf.len().clamp(64 * 1024, 8 << 20))
                .map_err(|_| Trouble::NoMemory)?;
        }
        let len = buf.len();
        let room = (buf.capacity() - len).min(256 * 1024);
        buf.resize(len + room, 0);
        match r.read(&mut buf[len..]) {
            Ok(0) => {
                buf.truncate(len);
                return Ok(buf);
            }
            Ok(n) => buf.truncate(len + n),
            Err(e) => return Err(Trouble::Io(e)),
        }
    }
}

/// Compares two files; `header`: a `diff` line names them first (directory comparisons).
fn files(a: &str, b: &str, o: &Opts, io: &mut Io, st: &mut St, header: bool) {
    let mut load = |n: &str, io: &mut Io| match read_all(n, io) {
        Ok(v) => Some(v),
        Err(t) => {
            let _ = match t {
                Trouble::TooBig => writeln!(io.err(), "diff: {n}: larger than 32 MiB: refused"),
                Trouble::NoMemory => writeln!(io.err(), "diff: {n}: out of memory"),
                Trouble::Io(e) => writeln!(io.err(), "diff: {n}: {e}"),
            };
            st.trouble = true;
            None
        }
    };
    let (Some(x), Some(y)) = (load(a, io), load(b, io)) else {
        return;
    };
    if x == y {
        return;
    }
    st.differ = true;
    if o.brief || x.contains(&0) || y.contains(&0) {
        let kind = if o.brief { "Files" } else { "Binary files" };
        let _ = writeln!(io.out, "{kind} {a} and {b} differ");
        return;
    }
    let mut out = Vec::new();
    if header {
        out.extend_from_slice(b"diff -u ");
        out.extend_from_slice(a.as_bytes());
        out.push(b' ');
        out.extend_from_slice(b.as_bytes());
        out.push(b'\n');
    }
    match diff::unified(
        a.as_bytes(),
        b.as_bytes(),
        &x,
        &y,
        o.context,
        MAX_WORK,
        &mut out,
    ) {
        Ok(_) => io.out.write_bytes(&out),
        Err(_) => {
            let _ = writeln!(io.err(), "diff: out of memory comparing {a} and {b}");
            st.trouble = true;
        }
    }
}

fn names(d: &str, io: &mut Io, st: &mut St) -> Vec<(String, bool)> {
    match fs::read_dir(d) {
        Ok(rd) => {
            let mut v: Vec<(String, bool)> = rd
                .flatten()
                .map(|e| {
                    let dir = e.is_dir();
                    (e.name, dir)
                })
                .collect();
            v.sort_unstable();
            v
        }
        Err(e) => {
            let _ = writeln!(io.err(), "diff: {d}: {e}");
            st.trouble = true;
            Vec::new()
        }
    }
}

fn dirs(a: &str, b: &str, o: &Opts, io: &mut Io, st: &mut St) {
    let na = names(a, io, st);
    let nb = names(b, io, st);
    let (mut i, mut j) = (0, 0);
    while i < na.len() || j < nb.len() {
        let ord = match (na.get(i), nb.get(j)) {
            (Some(x), Some(y)) => x.0.cmp(&y.0),
            (Some(_), None) => core::cmp::Ordering::Less,
            _ => core::cmp::Ordering::Greater,
        };
        match ord {
            core::cmp::Ordering::Less => {
                let _ = writeln!(io.out, "Only in {a}: {}", na[i].0);
                st.differ = true;
                i += 1;
            }
            core::cmp::Ordering::Greater => {
                let _ = writeln!(io.out, "Only in {b}: {}", nb[j].0);
                st.differ = true;
                j += 1;
            }
            core::cmp::Ordering::Equal => {
                let (name, da) = &na[i];
                let db = nb[j].1;
                let (pa, pb) = (path::join(a, name), path::join(b, name));
                match (da, db) {
                    (true, true) if o.recursive => dirs(&pa, &pb, o, io, st),
                    (true, true) => {
                        let _ = writeln!(io.out, "Common subdirectories: {pa} and {pb}");
                    }
                    (false, false) => files(&pa, &pb, o, io, st, true),
                    (da, _) => {
                        let (kd, kf) = if *da { (&pa, &pb) } else { (&pb, &pa) };
                        let _ = writeln!(
                            io.out,
                            "File {kd} is a directory while file {kf} is a regular file"
                        );
                        st.differ = true;
                    }
                }
                i += 1;
                j += 1;
            }
        }
    }
}
