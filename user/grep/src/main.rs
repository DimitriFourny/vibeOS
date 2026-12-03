//! grep: prints the lines that match a fixed string (default) or a regular expression.
//!
//! `grep [-E|-G|-F] [-i] [-n] [-v] [-r] [-l] [-c] [-q] [-o] [-w] [-x] [-e PATTERN]...
//! [PATTERN] [FILE...]`: without `-E`/`-G` the pattern is a fixed string (`-F` says so);
//! `-E` an extended regular expression (`a|b`, `x+`, `(..)`, `\d`, `\b`...), `-G` a basic one
//! (`\(..\)`, `\|`). `-e` gives a pattern (repeatable: a line matching any is selected; then
//! no PATTERN operand). `-i` ignores case, `-n` numbers the lines, `-v` selects the lines that
//! do not match, `-r` searches directories recursively (the working directory without
//! FILEs), `-l` prints only the names of files with a selected line, `-c` only the number of
//! selected lines per file, `-q` prints nothing and stops at the first selected line, `-o`
//! prints each match on its own line, `-w` matches whole words only, `-x` whole lines only.
//! Without FILEs (and without `-r`) it reads its input. With several files, or `-r`, each
//! line starts with `FILE:`. Regular expressions run in linear time (`vibe_text::regex`).
//! Status: 0 a line was selected, 1 none, 2 an error (with `-q`, 0 if a line was selected).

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
use vibe_text::lines::{LineReader, push_u64};
use vibe_text::regex::{self, Captures, Regex};

vibe_rt::entry!(main);

const USAGE: &str = "usage: grep [-EFGinvrlcqowx] [-e PATTERN]... [PATTERN] [FILE...]\n";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Syntax {
    Fixed,
    Basic,
    Extended,
}

#[derive(Default)]
struct Opts {
    icase: bool,
    number: bool,
    invert: bool,
    recursive: bool,
    list: bool,
    count: bool,
    quiet: bool,
    only: bool,
    word: bool,
    line: bool,
    /// Prefix lines with the file name.
    names: bool,
}

enum Matcher {
    /// Fixed strings (already lower-cased with `-i`).
    Fixed(Vec<Vec<u8>>),
    /// A regex; `group` is the group holding the match proper (`-w`/`-x` wrap it).
    Re(alloc::boxed::Box<Regex>, usize),
}

fn main() -> i32 {
    let mut io = Io::take();
    let mut o = Opts::default();
    let mut syntax = Syntax::Fixed;
    let mut pats: Vec<&str> = Vec::new();
    let mut ops: Vec<&str> = Vec::new();
    let mut flags_done = false;
    let mut args = process::args().skip(1);
    while let Some(a) = args.next() {
        if !flags_done && a == "--" {
            flags_done = true;
        } else if !flags_done && a.len() > 1 && a.starts_with('-') {
            for (i, c) in a.char_indices().skip(1) {
                match c {
                    'i' => o.icase = true,
                    'n' => o.number = true,
                    'v' => o.invert = true,
                    'r' | 'R' => o.recursive = true,
                    'l' => o.list = true,
                    'c' => o.count = true,
                    'q' => o.quiet = true,
                    'o' => o.only = true,
                    'w' => o.word = true,
                    'x' => o.line = true,
                    'E' => syntax = Syntax::Extended,
                    'G' => syntax = Syntax::Basic,
                    'F' => syntax = Syntax::Fixed,
                    'e' => {
                        let rest = &a[i + 1..];
                        match if rest.is_empty() {
                            args.next()
                        } else {
                            Some(rest)
                        } {
                            Some(p) => pats.push(p),
                            None => {
                                let _ = io.err().write_str(USAGE);
                                return 2;
                            }
                        }
                        break;
                    }
                    _ => {
                        let _ = write!(io.err(), "grep: unknown option -{c}\n{USAGE}");
                        return 2;
                    }
                }
            }
        } else {
            ops.push(a);
        }
    }
    if pats.is_empty() {
        if ops.is_empty() {
            let _ = io.err().write_str(USAGE);
            return 2;
        }
        pats.push(ops.remove(0));
    }
    let m = match matcher(&pats, syntax, &o) {
        Ok(m) => m,
        Err(e) => {
            let _ = writeln!(io.err(), "grep: {e}");
            return 2;
        }
    };
    let mut files: Vec<String> = ops.iter().map(|f| String::from(*f)).collect();
    o.names = files.len() > 1 || o.recursive;
    let mut st = Status::default();
    let mut s = Searcher {
        o: &o,
        m: &m,
        caps: Captures::new(2),
        line: Vec::new(),
    };
    // `grep -r TEXT` names files `a/b`; `grep -r TEXT .` names them `./a/b`.
    let implicit = files.is_empty();
    if files.is_empty() {
        if o.recursive {
            files.push(String::from("."));
        } else {
            if let Some(mut input) = io.input.take() {
                s.search(&mut input, "(input)", &mut io.out, &mut st);
            }
            return st.code(&o);
        }
    }
    // Depth-first, in name order, without recursion.
    files.reverse();
    while let Some(f) = files.pop() {
        if st.done(&o) {
            break;
        }
        match fs::metadata(&f) {
            Ok(m) if m.is_dir() => {
                if !o.recursive {
                    let _ = writeln!(io.err(), "grep: {f}: is a directory");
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
                        let _ = writeln!(io.err(), "grep: {f}: {e}");
                        st.error = true;
                    }
                }
            }
            Ok(_) => match File::open(&f) {
                Ok(mut file) => s.search(&mut file, &f, &mut io.out, &mut st),
                Err(e) => {
                    let _ = writeln!(io.err(), "grep: {f}: {e}");
                    st.error = true;
                }
            },
            Err(e) => {
                let _ = writeln!(io.err(), "grep: {f}: {e}");
                st.error = true;
            }
        }
    }
    st.code(&o)
}

fn matcher(pats: &[&str], syntax: Syntax, o: &Opts) -> Result<Matcher, String> {
    if syntax == Syntax::Fixed && !(o.only || o.word || o.line) {
        let v = pats
            .iter()
            .map(|p| {
                if o.icase {
                    p.bytes().map(|b| b.to_ascii_lowercase()).collect()
                } else {
                    Vec::from(p.as_bytes())
                }
            })
            .collect();
        return Ok(Matcher::Fixed(v));
    }
    let basic = syntax == Syntax::Basic;
    let (open, close, or) = if basic {
        ("\\(", "\\)", "\\|")
    } else {
        ("(", ")", "|")
    };
    // Each pattern in a group, alternatives joined: `(p1)|(p2)`.
    let mut all: Vec<u8> = Vec::new();
    for (k, p) in pats.iter().enumerate() {
        if k > 0 {
            all.extend_from_slice(or.as_bytes());
        }
        let body = if syntax == Syntax::Fixed {
            regex::escape(p.as_bytes(), false)
        } else {
            Vec::from(p.as_bytes())
        };
        if pats.len() > 1 {
            all.extend_from_slice(open.as_bytes());
            all.extend_from_slice(&body);
            all.extend_from_slice(close.as_bytes());
        } else {
            all.extend_from_slice(&body);
        }
    }
    let mut text: Vec<u8> = Vec::new();
    let group = if o.line || o.word {
        // `(^|\W)(PAT)(\W|$)` keeps the match proper in group 2.
        let (pre, post) = if o.line {
            ("^", "$")
        } else if basic {
            ("\\(^\\|\\W\\)", "\\(\\W\\|$\\)")
        } else {
            ("(^|\\W)", "(\\W|$)")
        };
        text.extend_from_slice(pre.as_bytes());
        text.extend_from_slice(open.as_bytes());
        text.extend_from_slice(&all);
        text.extend_from_slice(close.as_bytes());
        text.extend_from_slice(post.as_bytes());
        if o.line { 1 } else { 2 }
    } else {
        text = all;
        0
    };
    // Fixed strings were escaped for the extended syntax (`basic` is false for them).
    let opts = regex::Options {
        icase: o.icase,
        basic,
    };
    Regex::with_options(&text, opts)
        .map(|r| Matcher::Re(alloc::boxed::Box::new(r), group))
        .map_err(|e| alloc::format!("bad pattern: {e}"))
}

#[derive(Default)]
struct Status {
    selected: bool,
    error: bool,
}

impl Status {
    fn code(&self, o: &Opts) -> i32 {
        if self.selected && o.quiet {
            0
        } else if self.error {
            2
        } else if self.selected {
            0
        } else {
            1
        }
    }

    fn done(&self, o: &Opts) -> bool {
        o.quiet && self.selected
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

struct Searcher<'a> {
    o: &'a Opts,
    m: &'a Matcher,
    caps: Captures,
    line: Vec<u8>,
}

impl Searcher<'_> {
    fn is_match(&mut self, l: &[u8]) -> bool {
        match self.m {
            Matcher::Fixed(pats) => pats.iter().any(|p| contains(l, p, self.o.icase)),
            Matcher::Re(re, _) => re.is_match(l),
        }
    }

    /// Writes each match of `l` (for `-o`).
    fn each_match(&mut self, l: &[u8], prefix: &[u8], out: &mut Out) {
        let Matcher::Re(re, g) = self.m else { return };
        let mut pos = 0;
        while pos <= l.len() && re.captures_at(l, pos, &mut self.caps) {
            let (Some(whole), Some(m)) = (self.caps.get(0), self.caps.get(*g)) else {
                break;
            };
            if !m.is_empty() {
                self.line.clear();
                self.line.extend_from_slice(prefix);
                self.line.extend_from_slice(&l[m.clone()]);
                self.line.push(b'\n');
                out.write_bytes(&self.line);
            }
            // Resume after the match proper: a `-w` match's trailing separator may start
            // the next one. Always move forward.
            let next = if *g == 0 { whole.end } else { m.end };
            pos = if next > pos {
                next
            } else {
                pos + vibe_text::utf8::len_at(l, pos)
            };
        }
    }

    fn search(&mut self, r: &mut dyn Read, name: &str, out: &mut Out, st: &mut Status) {
        let o = self.o;
        let mut lr = LineReader::new();
        let mut n = 0u64;
        let mut count = 0u64;
        let mut prefix: Vec<u8> = vec![];
        loop {
            let l = match lr.next_line(&mut |b| r.read(b)) {
                Ok(Some((l, _))) => l,
                Ok(None) => break,
                Err(e) => {
                    let _ = writeln!(out.err(), "grep: {name}: {e}");
                    st.error = true;
                    return;
                }
            };
            n += 1;
            if self.is_match(l) == o.invert {
                continue;
            }
            st.selected = true;
            count += 1;
            if o.quiet {
                return;
            }
            if o.list {
                let _ = writeln!(out, "{name}");
                return;
            }
            if o.count {
                continue;
            }
            prefix.clear();
            if o.names {
                prefix.extend_from_slice(name.as_bytes());
                prefix.push(b':');
            }
            if o.number {
                push_u64(&mut prefix, n);
                prefix.push(b':');
            }
            if o.only {
                if !o.invert {
                    self.each_match(l, &prefix, out);
                }
                continue;
            }
            out.write_bytes(&prefix);
            out.write_bytes(l);
            out.write_bytes(b"\n");
        }
        if o.count && !o.list {
            if o.names {
                let _ = write!(out, "{name}:");
            }
            let _ = writeln!(out, "{count}");
        }
    }
}
