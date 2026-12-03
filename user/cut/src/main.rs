//! cut: prints selected parts of each line.
//!
//! `cut -b LIST | -c LIST | -f LIST [-d DELIM] [-s] [--complement] [FILE...]`: bytes,
//! characters (UTF-8) or fields separated by DELIM (one character, tab by default; `\t`
//! names a tab). LIST is `N`, `N-M`, `N-`, `-M`, comma-separated, numbered from 1; parts are
//! printed in input order. A line without DELIM is printed whole unless `-s`. Streams (memory:
//! one line). Status: 0, 1 on an error.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use core::fmt::Write;

use vibe_rt::cli::{Io, Out};
use vibe_rt::fs::File;
use vibe_rt::io::Read;
use vibe_rt::process;
use vibe_text::fields::{List, cut_bytes, cut_chars, cut_fields};
use vibe_text::lines::LineReader;

vibe_rt::entry!(main);

const USAGE: &str =
    "usage: cut -b LIST | -c LIST | -f LIST [-d DELIM] [-s] [--complement] [FILE...]\n";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Bytes,
    Chars,
    Fields,
}

struct Opts {
    mode: Mode,
    list: List,
    delim: Vec<u8>,
    only_delimited: bool,
}

fn main() -> i32 {
    let mut io = Io::take();
    let mut mode = None;
    let mut list_text = "";
    let mut delim: Option<&str> = None;
    let mut only = false;
    let mut complement = false;
    let mut files: Vec<&str> = Vec::new();
    let mut args = process::args().skip(1);
    let mut opts_done = false;
    while let Some(a) = args.next() {
        if opts_done || a == "-" || !a.starts_with('-') {
            files.push(a);
            continue;
        }
        match a {
            "--" => {
                opts_done = true;
                continue;
            }
            "--complement" => {
                complement = true;
                continue;
            }
            _ => {}
        }
        let c = a.as_bytes()[1];
        let rest = &a[2..];
        match c {
            b'b' | b'c' | b'f' | b'd' => {
                let Some(v) = (if rest.is_empty() {
                    args.next()
                } else {
                    Some(rest)
                }) else {
                    let _ = io.err().write_str(USAGE);
                    return 1;
                };
                match c {
                    b'd' => delim = Some(v),
                    _ => {
                        if mode.is_some() {
                            let _ = writeln!(io.err(), "cut: only one of -b, -c, -f");
                            return 1;
                        }
                        mode = Some(match c {
                            b'b' => Mode::Bytes,
                            b'c' => Mode::Chars,
                            _ => Mode::Fields,
                        });
                        list_text = v;
                    }
                }
            }
            b's' | b'n' if rest.is_empty() => only |= c == b's',
            _ => {
                let _ = write!(io.err(), "cut: unknown option {a}\n{USAGE}");
                return 1;
            }
        }
    }
    let Some(mode) = mode else {
        let _ = io.err().write_str(USAGE);
        return 1;
    };
    let mut list = match List::parse(list_text) {
        Ok(l) => l,
        Err(e) => {
            let _ = writeln!(io.err(), "cut: {list_text}: {e}");
            return 1;
        }
    };
    list.complement = complement;
    let delim = match delim {
        None | Some("\\t") => "\t",
        Some(d) => d,
    };
    if delim.chars().count() != 1 {
        let _ = writeln!(io.err(), "cut: the delimiter must be one character");
        return 1;
    }
    if mode != Mode::Fields && (only || delim != "\t") {
        let _ = writeln!(io.err(), "cut: -d and -s only go with -f");
        return 1;
    }
    let o = Opts {
        mode,
        list,
        delim: Vec::from(delim.as_bytes()),
        only_delimited: only,
    };
    if files.is_empty() {
        files.push("-");
    }
    let mut status = 0;
    for f in files {
        let r = if f == "-" {
            match io.input.as_mut() {
                Some(i) => cut(i, &o, &mut io.out),
                None => Ok(()),
            }
        } else {
            File::open(f).and_then(|mut file| cut(&mut file, &o, &mut io.out))
        };
        if let Err(e) = r {
            let _ = writeln!(io.err(), "cut: {f}: {e}");
            status = 1;
        }
    }
    status
}

fn cut(r: &mut dyn Read, o: &Opts, out: &mut Out) -> vibe_rt::Result<()> {
    let mut lr = LineReader::new();
    let mut buf = Vec::new();
    while let Some((l, _)) = lr.next_line(&mut |b| r.read(b))? {
        buf.clear();
        let print = match o.mode {
            Mode::Bytes => {
                cut_bytes(l, &o.list, &mut buf);
                true
            }
            Mode::Chars => {
                cut_chars(l, &o.list, &mut buf);
                true
            }
            Mode::Fields => cut_fields(l, &o.delim, &o.list, o.only_delimited, &mut buf),
        };
        if print {
            buf.push(b'\n');
            out.write_bytes(&buf);
        }
    }
    Ok(())
}
