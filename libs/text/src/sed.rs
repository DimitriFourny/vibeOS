//! The stream editor: script parser and executor, one line at a time.
//!
//! **Script**: commands separated by newlines or `;`, `#` comments, `{ }` blocks. Addresses:
//! a line number, `$` (the last line), `/re/` or `\%re%` (`I` after it: ignore case), a range
//! `a1,a2` (`a2` a line number, `$`, `/re/` or `+N`; `0,/re/` lets the regex end the range on
//! line 1), and `!` after the address to negate it. Commands:
//! `s/re/replacement/flags` (flags `g`, `p`, `i`/`I`, a number N: replace the Nth match, with
//! `g` the Nth and later; replacement: `&` or `\0` the match, `\1`..`\9` groups, `\n`
//! newline, `\&` a literal `&`), `d`, `p`, `q [code]`, `Q [code]` (quit without printing),
//! `a text`, `i text`, `c text` (also the `a\` + newline + text form; a `\` at a line's end
//! continues the text), `y/abc/xyz/`, `=`, `n`.
//!
//! **Regular expressions** are [`crate::regex`]'s: basic syntax by default (`\( \) \{ \} \|
//! \+ \?`, as GNU sed), extended with `-E`. An empty regex (`//`) reuses the last one used.
//!
//! **Not supported** (refused when parsing): hold space (`h H g G x`), multi-line commands
//! (`N P D`), branches (`b t T :label`), files (`r w`, the `w` flag), `l`, `e`, `F`, `z`,
//! case conversions in replacements (`\U \L \u \l \E`).
//!
//! The executor reads from an [`Input`] (which answers "is this the last line?" for `$`) and
//! writes through a callback; a last line without a newline is written without one.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use crate::lines::push_u64;
use crate::regex::{Captures, Options, Regex};
use crate::utf8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    /// Byte offset in the script (1-based, as sed reports `char N`).
    pub at: usize,
    pub msg: String,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "char {}: {}", self.at, self.msg)
    }
}

#[derive(Clone, Copy, Debug)]
enum ReRef {
    Own(usize),
    /// The empty regex: the last one used.
    Last,
}

#[derive(Clone, Copy, Debug)]
enum Addr {
    Line(u64),
    Last,
    Re(ReRef),
    /// `0` in `0,/re/`.
    Zero,
    /// `+N` as a range end.
    Rel(u64),
}

#[derive(Debug)]
enum Piece {
    Lit(Vec<u8>),
    Group(usize),
}

#[derive(Debug)]
enum Cmd {
    Block {
        end: usize,
    },
    BlockEnd,
    Subst {
        re: ReRef,
        repl: Vec<Piece>,
        global: bool,
        nth: u64,
        print: bool,
        groups: usize,
    },
    Delete,
    Print,
    Quit(i32),
    QuitSilent(i32),
    Append(Vec<u8>),
    Insert(Vec<u8>),
    Change(Vec<u8>),
    Translate(Vec<(u32, u32)>),
    LineNo,
    Next,
}

#[derive(Debug)]
struct Item {
    a1: Option<Addr>,
    a2: Option<Addr>,
    negate: bool,
    cmd: Cmd,
}

/// A parsed script.
pub struct Script {
    items: Vec<Item>,
    regexes: Vec<Regex>,
}

impl Script {
    /// Parses `src` (several `-e` scripts are joined with newlines); `extended`: ERE syntax.
    pub fn parse(src: &[u8], extended: bool) -> Result<Script, Error> {
        let mut p = Parser {
            s: src,
            i: 0,
            ext: extended,
            items: Vec::new(),
            regexes: Vec::new(),
            open: Vec::new(),
        };
        p.script()?;
        Ok(Script {
            items: p.items,
            regexes: p.regexes,
        })
    }

    /// Whether some address is `$` (the input must then look one line ahead).
    pub fn needs_last(&self) -> bool {
        self.items
            .iter()
            .any(|i| matches!(i.a1, Some(Addr::Last)) || matches!(i.a2, Some(Addr::Last)))
    }
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
    ext: bool,
    items: Vec<Item>,
    regexes: Vec<Regex>,
    open: Vec<usize>,
}

impl Parser<'_> {
    fn err<T>(&self, msg: impl Into<String>) -> Result<T, Error> {
        Err(Error {
            at: self.i.min(self.s.len()).max(1),
            msg: msg.into(),
        })
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn next(&mut self) -> Option<u8> {
        let c = self.peek();
        if c.is_some() {
            self.i += 1;
        }
        c
    }

    fn skip_blanks(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.i += 1;
        }
    }

    fn script(&mut self) -> Result<(), Error> {
        loop {
            while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b';' | b'\r')) {
                self.i += 1;
            }
            let Some(c) = self.peek() else { break };
            if c == b'#' {
                while !matches!(self.next(), None | Some(b'\n')) {}
                continue;
            }
            self.command()?;
        }
        if !self.open.is_empty() {
            return self.err("unmatched `{'");
        }
        Ok(())
    }

    fn command(&mut self) -> Result<(), Error> {
        let a1 = self.address(false)?;
        let mut a2 = None;
        if a1.is_some() {
            self.skip_blanks();
            if self.peek() == Some(b',') {
                self.i += 1;
                self.skip_blanks();
                a2 = Some(match self.address(true)? {
                    Some(a) => a,
                    None => return self.err("unexpected `,'"),
                });
            }
        }
        if matches!(a1, Some(Addr::Zero)) && !matches!(a2, Some(Addr::Re(_))) {
            return self.err("invalid usage of line address 0");
        }
        self.skip_blanks();
        let mut negate = false;
        while self.peek() == Some(b'!') {
            if negate {
                return self.err("multiple `!'s");
            }
            negate = true;
            self.i += 1;
            self.skip_blanks();
        }
        let Some(c) = self.next() else {
            return self.err("missing command");
        };
        let one_addr = |p: &Self| -> Result<(), Error> {
            if a2.is_some() {
                return p.err(format!("command only uses one address: `{}'", c as char));
            }
            Ok(())
        };
        let cmd = match c {
            b'{' => {
                self.open.push(self.items.len());
                Cmd::Block { end: 0 }
            }
            b'}' => {
                if a1.is_some() || negate {
                    return self.err("unexpected `}' with an address");
                }
                let Some(open) = self.open.pop() else {
                    return self.err("unexpected `}'");
                };
                let here = self.items.len();
                if let Cmd::Block { end } = &mut self.items[open].cmd {
                    *end = here;
                }
                Cmd::BlockEnd
            }
            b's' => self.subst()?,
            b'y' => self.translate()?,
            b'd' => Cmd::Delete,
            b'p' => Cmd::Print,
            b'q' | b'Q' => {
                one_addr(self)?;
                self.skip_blanks();
                let mut code: i32 = 0;
                while let Some(d) = self.peek().filter(u8::is_ascii_digit) {
                    code = code.saturating_mul(10).saturating_add((d - b'0') as i32);
                    self.i += 1;
                }
                if c == b'q' {
                    Cmd::Quit(code)
                } else {
                    Cmd::QuitSilent(code)
                }
            }
            b'a' | b'i' | b'c' => {
                if c != b'c' {
                    one_addr(self)?;
                }
                let t = self.text()?;
                match c {
                    b'a' => Cmd::Append(t),
                    b'i' => Cmd::Insert(t),
                    _ => Cmd::Change(t),
                }
            }
            b'=' => Cmd::LineNo,
            b'n' => Cmd::Next,
            b'h' | b'H' | b'g' | b'G' | b'x' | b'N' | b'P' | b'D' | b'b' | b't' | b'T' | b':'
            | b'r' | b'R' | b'w' | b'W' | b'l' | b'e' | b'F' | b'z' | b'v' => {
                self.i -= 1;
                return self.err(format!("command `{}' is not supported", c as char));
            }
            _ => {
                self.i -= 1;
                return self.err(format!("unknown command: `{}'", utf8_char(self.s, self.i)));
            }
        };
        let ends_itself = matches!(cmd, Cmd::Append(_) | Cmd::Insert(_) | Cmd::Change(_));
        let block = matches!(cmd, Cmd::Block { .. });
        self.items.push(Item {
            a1,
            a2,
            negate,
            cmd,
        });
        if !ends_itself && !block {
            self.skip_blanks();
            match self.peek() {
                None | Some(b';' | b'\n' | b'}' | b'#' | b'\r') => {}
                Some(_) => {
                    return self.err(format!("extra characters after command `{}'", c as char));
                }
            }
        }
        Ok(())
    }

    fn number(&mut self) -> u64 {
        let mut n: u64 = 0;
        while let Some(d) = self.peek().filter(u8::is_ascii_digit) {
            n = n.saturating_mul(10).saturating_add((d - b'0') as u64);
            self.i += 1;
        }
        n
    }

    fn address(&mut self, second: bool) -> Result<Option<Addr>, Error> {
        let Some(c) = self.peek() else {
            return Ok(None);
        };
        let a = match c {
            b'0'..=b'9' => {
                let n = self.number();
                if n == 0 {
                    if second {
                        return self.err("invalid usage of line address 0");
                    }
                    Addr::Zero
                } else {
                    Addr::Line(n)
                }
            }
            b'+' if second => {
                self.i += 1;
                if !self.peek().is_some_and(|d| d.is_ascii_digit()) {
                    return self.err("expected a number after `+'");
                }
                Addr::Rel(self.number())
            }
            b'$' => {
                self.i += 1;
                Addr::Last
            }
            b'/' | b'\\' => {
                self.i += 1;
                let delim = if c == b'\\' {
                    match self.next() {
                        Some(d) if d != b'\n' && d != b'\\' => d,
                        _ => return self.err("unexpected end of address regex"),
                    }
                } else {
                    b'/'
                };
                let start = self.i;
                let pat = self.delimited(delim, "unterminated address regex")?;
                let mut icase = false;
                while matches!(self.peek(), Some(b'I')) {
                    icase = true;
                    self.i += 1;
                }
                Addr::Re(self.regex(&pat, icase, start)?)
            }
            _ => return Ok(None),
        };
        Ok(Some(a))
    }

    fn regex(&mut self, pat: &[u8], icase: bool, at: usize) -> Result<ReRef, Error> {
        if pat.is_empty() {
            if self.regexes.is_empty() {
                self.i = at;
                return self.err("no previous regular expression");
            }
            return Ok(ReRef::Last);
        }
        match Regex::with_options(
            pat,
            Options {
                icase,
                basic: !self.ext,
            },
        ) {
            Ok(re) => {
                self.regexes.push(re);
                Ok(ReRef::Own(self.regexes.len() - 1))
            }
            Err(e) => Err(Error {
                at: at + 1,
                msg: format!("bad regex: {e}"),
            }),
        }
    }

    /// A regex up to `delim` (consumed); `\delim` becomes a literal delimiter.
    fn delimited(&mut self, delim: u8, unterminated: &str) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        loop {
            let Some(c) = self.next() else {
                return self.err(unterminated);
            };
            if c == delim {
                return Ok(out);
            }
            match c {
                b'\n' => return self.err(unterminated),
                b'\\' => {
                    let Some(n) = self.next() else {
                        return self.err(unterminated);
                    };
                    if n == delim {
                        self.literal(&mut out, n);
                    } else if n == b'\n' {
                        out.extend_from_slice(b"\\n");
                    } else {
                        out.push(b'\\');
                        out.push(n);
                    }
                }
                b'[' => {
                    out.push(b'[');
                    self.bracket(&mut out, unterminated)?;
                }
                _ => out.push(c),
            }
        }
    }

    /// `c` as a literal in the regex syntax in use.
    fn literal(&self, out: &mut Vec<u8>, c: u8) {
        let bre_operator_when_escaped = matches!(c, b'(' | b')' | b'|' | b'{' | b'}' | b'+' | b'?');
        if c.is_ascii_alphanumeric() || (!self.ext && bre_operator_when_escaped) {
            out.push(c);
        } else if c.is_ascii() {
            out.push(b'\\');
            out.push(c);
        } else {
            out.push(c);
        }
    }

    /// Copies a bracket expression's body (after `[`) through its `]`.
    fn bracket(&mut self, out: &mut Vec<u8>, unterminated: &str) -> Result<(), Error> {
        if self.peek() == Some(b'^') {
            out.push(b'^');
            self.i += 1;
        }
        if self.peek() == Some(b']') {
            out.push(b']');
            self.i += 1;
        }
        loop {
            let Some(c) = self.next() else {
                return self.err(unterminated);
            };
            out.push(c);
            match c {
                b']' => return Ok(()),
                b'\n' => return self.err(unterminated),
                b'\\' => {
                    if let Some(n) = self.next() {
                        out.push(n);
                    }
                }
                b'[' if matches!(self.peek(), Some(b':' | b'.' | b'=')) => {
                    let kind = self.s[self.i];
                    out.push(kind);
                    self.i += 1;
                    loop {
                        let Some(n) = self.next() else {
                            return self.err(unterminated);
                        };
                        out.push(n);
                        if n == kind && self.peek() == Some(b']') {
                            out.push(b']');
                            self.i += 1;
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn subst(&mut self) -> Result<Cmd, Error> {
        const UNTERMINATED: &str = "unterminated `s' command";
        let delim = match self.next() {
            Some(d) if d != b'\n' && d != b'\\' => d,
            _ => return self.err(UNTERMINATED),
        };
        let at = self.i;
        let pat = self.delimited(delim, UNTERMINATED)?;
        let mut repl: Vec<Piece> = Vec::new();
        let mut lit: Vec<u8> = Vec::new();
        let mut max_ref = 0usize;
        let flush = |lit: &mut Vec<u8>, repl: &mut Vec<Piece>| {
            if !lit.is_empty() {
                repl.push(Piece::Lit(core::mem::take(lit)));
            }
        };
        loop {
            let Some(c) = self.next() else {
                return self.err(UNTERMINATED);
            };
            if c == delim {
                break;
            }
            match c {
                b'&' => {
                    flush(&mut lit, &mut repl);
                    repl.push(Piece::Group(0));
                }
                b'\n' => return self.err(UNTERMINATED),
                b'\\' => {
                    let Some(n) = self.next() else {
                        return self.err(UNTERMINATED);
                    };
                    match n {
                        b'0'..=b'9' => {
                            flush(&mut lit, &mut repl);
                            let g = (n - b'0') as usize;
                            max_ref = max_ref.max(g);
                            repl.push(Piece::Group(g));
                        }
                        b'n' | b'\n' => lit.push(b'\n'),
                        b't' => lit.push(b'\t'),
                        b'U' | b'L' | b'u' | b'l' | b'E' => {
                            return self
                                .err("case conversion (\\U \\L \\u \\l \\E) is not supported");
                        }
                        _ => lit.push(n),
                    }
                }
                _ => lit.push(c),
            }
        }
        flush(&mut lit, &mut repl);
        let (mut global, mut print, mut icase, mut nth) = (false, false, false, 0u64);
        loop {
            match self.peek() {
                Some(b'g') => global = true,
                Some(b'p') => print = true,
                Some(b'i' | b'I') => icase = true,
                Some(b'0'..=b'9') => {
                    if nth != 0 {
                        return self.err("multiple number options to `s' command");
                    }
                    nth = self.number();
                    if nth == 0 {
                        return self.err("number option to `s' command may not be zero");
                    }
                    continue;
                }
                Some(b'w' | b'e' | b'm' | b'M') => {
                    return self.err(format!(
                        "option `{}' to `s' is not supported",
                        self.s[self.i] as char
                    ));
                }
                None | Some(b';' | b'\n' | b'}' | b'#' | b' ' | b'\t' | b'\r') => break,
                Some(_) => return self.err("unknown option to `s'"),
            }
            self.i += 1;
        }
        let re = self.regex(&pat, icase, at)?;
        if let ReRef::Own(k) = re
            && max_ref > self.regexes[k].groups()
        {
            return self.err(format!(
                "invalid reference \\{max_ref} on `s' command's RHS"
            ));
        }
        Ok(Cmd::Subst {
            re,
            repl,
            global,
            nth: nth.max(1),
            print,
            groups: max_ref,
        })
    }

    /// `y/src/dst/`.
    fn translate(&mut self) -> Result<Cmd, Error> {
        const UNTERMINATED: &str = "unterminated `y' command";
        let delim = match self.next() {
            Some(d) if d != b'\n' && d != b'\\' => d,
            _ => return self.err(UNTERMINATED),
        };
        let mut part = || -> Result<Vec<u32>, Error> {
            let mut bytes = Vec::new();
            loop {
                let Some(c) = self.next() else {
                    return self.err(UNTERMINATED);
                };
                if c == delim {
                    break;
                }
                if c == b'\\' {
                    match self.next() {
                        Some(b'n') => bytes.push(b'\n'),
                        Some(b'\\') => bytes.push(b'\\'),
                        Some(d) if d == delim => bytes.push(d),
                        _ => return self.err("unknown escape in `y' command"),
                    }
                } else {
                    bytes.push(c);
                }
            }
            let mut units = Vec::new();
            let mut i = 0;
            while i < bytes.len() {
                let (u, n) = utf8::decode(&bytes, i);
                units.push(u);
                i += n;
            }
            Ok(units)
        };
        let from = part()?;
        let to = part()?;
        if from.len() != to.len() {
            return self.err("strings for `y' command are different lengths");
        }
        let mut map: Vec<(u32, u32)> = Vec::new();
        for (f, t) in from.into_iter().zip(to) {
            if !map.iter().any(|m| m.0 == f) {
                map.push((f, t));
            }
        }
        map.sort_unstable();
        Ok(Cmd::Translate(map))
    }

    /// Text of `a`, `i`, `c`: to the end of the line, `\` + newline continuing it.
    fn text(&mut self) -> Result<Vec<u8>, Error> {
        self.skip_blanks();
        if self.peek() == Some(b'\\') {
            self.i += 1;
            self.skip_blanks();
            if self.peek() == Some(b'\n') {
                self.i += 1;
            }
        }
        let mut t = Vec::new();
        while let Some(c) = self.next() {
            match c {
                b'\n' => break,
                b'\\' => match self.next() {
                    Some(n) => t.push(n),
                    None => break,
                },
                _ => t.push(c),
            }
        }
        if t.is_empty() {
            return self.err("expected text after `a', `i' or `c'");
        }
        Ok(t)
    }
}

fn utf8_char(s: &[u8], i: usize) -> char {
    let (u, _) = utf8::decode(s, i);
    char::from_u32(u).unwrap_or('?')
}

/// Where the executor reads lines.
pub trait Input {
    /// The next line, without its newline, into `buf`; `Some(had a newline)`, `None` at the
    /// end.
    fn next_line(&mut self, buf: &mut Vec<u8>) -> Option<bool>;
    /// No line follows the one last returned.
    fn is_last(&mut self) -> bool;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    /// The input ended.
    Done,
    /// `q` or `Q` with this exit code.
    Quit(i32),
}

enum Flow {
    Continue,
    Quit(i32),
    End,
}

/// Runs a script over an input.
pub struct Exec<'s> {
    script: &'s Script,
    quiet: bool,
    line: u64,
    /// Per item: inside its range, and the line a `+N` range ends at.
    active: Vec<(bool, u64)>,
    last_re: Option<usize>,
    ps: Vec<u8>,
    nl: bool,
    missing_nl: bool,
    append: Vec<u8>,
    caps: Vec<Captures>,
    tmp: Vec<u8>,
}

type Out<'a> = &'a mut dyn FnMut(&[u8]);

impl<'s> Exec<'s> {
    /// `quiet`: `-n` (no automatic printing).
    pub fn new(script: &'s Script, quiet: bool) -> Exec<'s> {
        let active = script
            .items
            .iter()
            .map(|i| (matches!(i.a1, Some(Addr::Zero)), 0))
            .collect();
        let caps = script
            .items
            .iter()
            .map(|i| match i.cmd {
                Cmd::Subst { groups, .. } => Captures::new(groups),
                _ => Captures::new(0),
            })
            .collect();
        Exec {
            script,
            quiet,
            line: 0,
            active,
            last_re: None,
            ps: Vec::new(),
            nl: true,
            missing_nl: false,
            append: Vec::new(),
            caps,
            tmp: Vec::new(),
        }
    }

    /// Processes the whole input (or until `q`).
    pub fn run(&mut self, input: &mut dyn Input, out: Out) -> Status {
        loop {
            let Some(nl) = input.next_line(&mut self.ps) else {
                return Status::Done;
            };
            self.nl = nl;
            self.line += 1;
            match self.cycle(input, out) {
                Flow::Continue => {}
                Flow::Quit(c) => return Status::Quit(c),
                Flow::End => return Status::Done,
            }
        }
    }

    fn fix_nl(&mut self, out: Out) {
        if self.missing_nl {
            out(b"\n");
            self.missing_nl = false;
        }
    }

    fn emit_ps(&mut self, out: Out) {
        self.fix_nl(out);
        out(&self.ps);
        if self.nl {
            out(b"\n");
        } else {
            self.missing_nl = true;
        }
    }

    fn emit_text(&mut self, t: &[u8], out: Out) {
        self.fix_nl(out);
        out(t);
        out(b"\n");
    }

    fn flush_append(&mut self, out: Out) {
        if !self.append.is_empty() {
            self.fix_nl(out);
            out(&self.append);
            self.append.clear();
        }
    }

    fn regex(&mut self, r: ReRef) -> Option<&'s Regex> {
        let k = match r {
            ReRef::Own(k) => k,
            ReRef::Last => self.last_re?,
        };
        self.last_re = Some(k);
        self.script.regexes.get(k)
    }

    fn matches(&mut self, a: Addr, input: &mut dyn Input) -> bool {
        match a {
            Addr::Line(n) => self.line == n,
            Addr::Last => input.is_last(),
            Addr::Re(r) => self.regex(r).is_some_and(|re| re.is_match(&self.ps)),
            Addr::Zero | Addr::Rel(_) => false,
        }
    }

    fn selected(&mut self, k: usize, input: &mut dyn Input) -> bool {
        let script: &'s Script = self.script;
        let item = &script.items[k];
        let hit = match (item.a1, item.a2) {
            (None, _) => true,
            (Some(a1), None) => self.matches(a1, input),
            (Some(a1), Some(a2)) => {
                if self.active[k].0 {
                    let end = match a2 {
                        Addr::Line(n) => self.line >= n,
                        Addr::Rel(_) => self.line >= self.active[k].1,
                        Addr::Last => input.is_last(),
                        Addr::Re(_) => self.matches(a2, input),
                        Addr::Zero => true,
                    };
                    if end {
                        self.active[k].0 = false;
                    }
                    true
                } else if self.matches(a1, input) {
                    let stays = match a2 {
                        Addr::Line(n) => n > self.line,
                        Addr::Rel(n) => n > 0,
                        Addr::Last => !input.is_last(),
                        Addr::Re(_) => true,
                        Addr::Zero => false,
                    };
                    if stays {
                        self.active[k] = (
                            true,
                            self.line.saturating_add(match a2 {
                                Addr::Rel(n) => n,
                                _ => 0,
                            }),
                        );
                    }
                    true
                } else {
                    false
                }
            }
        };
        hit != item.negate
    }

    fn cycle(&mut self, input: &mut dyn Input, out: Out) -> Flow {
        let script: &'s Script = self.script;
        let items = &script.items;
        let mut autoprint = !self.quiet;
        let mut quit = None;
        let mut pc = 0;
        while pc < items.len() {
            let item = &items[pc];
            if !self.selected(pc, input) {
                pc = match item.cmd {
                    Cmd::Block { end } => end + 1,
                    _ => pc + 1,
                };
                continue;
            }
            match &item.cmd {
                Cmd::Block { .. } | Cmd::BlockEnd => {}
                Cmd::Subst {
                    re,
                    repl,
                    global,
                    nth,
                    print,
                    ..
                } => {
                    if self.subst(pc, *re, repl, *global, *nth) && *print {
                        self.emit_ps(out);
                    }
                }
                Cmd::Delete => {
                    autoprint = false;
                    break;
                }
                Cmd::Print => self.emit_ps(out),
                Cmd::Quit(c) => {
                    quit = Some(*c);
                    break;
                }
                Cmd::QuitSilent(c) => return Flow::Quit(*c),
                Cmd::Append(t) => {
                    self.append.extend_from_slice(t);
                    self.append.push(b'\n');
                }
                Cmd::Insert(t) => self.emit_text(t, out),
                Cmd::Change(t) => {
                    let mid_range = item.a2.is_some() && !item.negate && self.active[pc].0;
                    if !mid_range {
                        self.emit_text(t, out);
                    }
                    autoprint = false;
                    break;
                }
                Cmd::Translate(map) => {
                    let mut t = core::mem::take(&mut self.tmp);
                    t.clear();
                    let mut i = 0;
                    while i < self.ps.len() {
                        let (u, n) = utf8::decode(&self.ps, i);
                        match map.binary_search_by_key(&u, |m| m.0) {
                            Ok(k) => utf8::push(&mut t, map[k].1),
                            Err(_) => t.extend_from_slice(&self.ps[i..i + n]),
                        }
                        i += n;
                    }
                    self.tmp = core::mem::replace(&mut self.ps, t);
                }
                Cmd::LineNo => {
                    let mut v = Vec::new();
                    push_u64(&mut v, self.line);
                    self.emit_text(&v, out);
                }
                Cmd::Next => {
                    if input.is_last() {
                        // No next line: end of script, then quit.
                        if autoprint {
                            self.emit_ps(out);
                        }
                        self.flush_append(out);
                        return Flow::End;
                    }
                    if autoprint {
                        self.emit_ps(out);
                    }
                    self.flush_append(out);
                    match input.next_line(&mut self.ps) {
                        Some(nl) => {
                            self.nl = nl;
                            self.line += 1;
                        }
                        None => return Flow::End,
                    }
                }
            }
            pc += 1;
        }
        if autoprint {
            self.emit_ps(out);
        }
        self.flush_append(out);
        match quit {
            Some(c) => Flow::Quit(c),
            None => Flow::Continue,
        }
    }

    fn subst(&mut self, k: usize, r: ReRef, repl: &[Piece], global: bool, nth: u64) -> bool {
        let Some(re) = self.regex(r) else {
            return false;
        };
        let caps = &mut self.caps[k];
        let ps = &self.ps;
        let mut out = core::mem::take(&mut self.tmp);
        out.clear();
        let (mut pos, mut copied, mut count) = (0usize, 0usize, 0u64);
        let mut last_end: Option<usize> = None;
        let mut replaced = false;
        while pos <= ps.len() && re.captures_at(ps, pos, caps) {
            let Some(m) = caps.get(0) else { break };
            let step = utf8::len_at(ps, m.start);
            if m.is_empty() && last_end == Some(m.start) {
                pos = m.start + step;
                continue;
            }
            count += 1;
            if count >= nth {
                out.extend_from_slice(&ps[copied..m.start]);
                for p in repl {
                    match p {
                        Piece::Lit(l) => out.extend_from_slice(l),
                        Piece::Group(g) => {
                            if let Some(r) = caps.get(*g) {
                                out.extend_from_slice(&ps[r]);
                            }
                        }
                    }
                }
                copied = m.end;
                replaced = true;
                if !global {
                    break;
                }
            }
            last_end = Some(m.end);
            pos = if m.is_empty() { m.end + step } else { m.end };
        }
        if replaced {
            out.extend_from_slice(&ps[copied..]);
            self.tmp = core::mem::replace(&mut self.ps, out);
        } else {
            self.tmp = out;
        }
        replaced
    }
}

#[cfg(test)]
mod tests;
