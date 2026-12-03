//! Regular expressions that run in time linear in the haystack.
//!
//! **Engine**: a Pike VM (all threads in lock step): a search costs at most
//! O(haystack length x program size) steps for any pattern — no backtracking, so patterns
//! such as `(a*)*b` or `(a|aa)+$` are as cheap as any other. Memory is bounded by the
//! compiled program, which is itself bounded: at most [`MAX_INSTS`] instructions (counted
//! repetitions are expanded, so `(a{1000}){1000}` is refused as too large), counts up to
//! [`MAX_REPEAT`], groups nested at most [`MAX_DEPTH`] deep. Patterns come from scripts and
//! from a language model: every limit is an error, never a crash.
//!
//! **Semantics**: leftmost-longest, as POSIX tools do: the match starting first wins, and
//! among those starting there, the longest (`a|ab` on `abc` matches `ab`). Capture groups
//! report the path a backtracking matcher would try first among those giving that longest
//! match (greedy quantifiers, alternatives left to right; a `*` iteration that matches the
//! empty string ends the loop).
//!
//! **Text**: bytes in, read as UTF-8: `.`, classes and case folding work on characters; an
//! invalid byte is a unit of its own that matches itself, `.` and negated classes, never a
//! named class. `.` does not match `\n`. `^` and `$` are the start and end of the haystack
//! (no multi-line mode). Haystacks of 4 GiB or more never match.
//!
//! **Syntax** ([`Options::basic`] off: POSIX ERE): `|`, `( )`, `* + ? {m} {m,} {m,n} {,n}`,
//! `.`, `[...]` with ranges, `^` negation and `[:alpha:]`-style classes (alpha digit alnum
//! upper lower space blank punct print graph cntrl xdigit; also `[.c.]` and `[=c=]` for a
//! single character), `^ $`, and the escapes `\d \D \w \W \s \S` (also inside brackets),
//! `\b \B \< \>`, `\n \t`, `\` before any punctuation for the literal. A quantifier with
//! nothing to repeat and a `{` that does not start an interval are literals; `\` before
//! another letter or digit is an error (back-references `\1` cannot run in linear time).
//! Basic syntax (sed without `-E`): `\( \) \| \{ \} \+ \?` are the operators and the bare
//! characters are literals; `*` at the start, `^` not at the start and `$` not at the end are
//! literals. Case-insensitive matching ([`Options::icase`]) uses simple case mappings.

mod compile;
mod parse;
mod vm;

use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::fmt;
use core::ops::Range;

use compile::Prog;
use vm::{Cache, Mode, UNSET};

/// Largest program, in instructions.
pub const MAX_INSTS: usize = 10_000;
/// Largest count in `{m,n}`.
pub const MAX_REPEAT: u32 = 1000;
/// Deepest nesting of groups.
pub const MAX_DEPTH: u32 = 100;
/// Most capture groups.
pub const MAX_GROUPS: u32 = 1000;

#[derive(Clone, Copy, Default, Debug)]
pub struct Options {
    /// Ignore case.
    pub icase: bool,
    /// POSIX basic syntax (BRE, with the GNU `\| \+ \?`) instead of extended.
    pub basic: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ErrorKind {
    UnmatchedOpen,
    UnmatchedClose,
    UnterminatedBracket,
    BadRange,
    UnknownClass,
    BadInterval,
    RepeatTooLarge,
    TooLarge,
    TooDeep,
    TooManyGroups,
    Backreference,
    UnknownEscape(u8),
    TrailingBackslash,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Error {
    pub kind: ErrorKind,
    /// Byte offset in the pattern.
    pub offset: usize,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let m = match self.kind {
            ErrorKind::UnmatchedOpen => "unmatched ( or \\(",
            ErrorKind::UnmatchedClose => "unmatched ) or \\)",
            ErrorKind::UnterminatedBracket => "unterminated [",
            ErrorKind::BadRange => "invalid range end",
            ErrorKind::UnknownClass => "invalid character class",
            ErrorKind::BadInterval => "invalid {m,n} interval",
            ErrorKind::RepeatTooLarge => "repetition count above 1000",
            ErrorKind::TooLarge => "pattern too large (repetitions expand to too many steps)",
            ErrorKind::TooDeep => "groups nested too deeply",
            ErrorKind::TooManyGroups => "too many groups",
            ErrorKind::Backreference => "back-references (\\1) are not supported",
            ErrorKind::UnknownEscape(c) => {
                return write!(
                    f,
                    "unknown escape \\{} at offset {}",
                    c as char, self.offset
                );
            }
            ErrorKind::TrailingBackslash => "trailing backslash",
        };
        write!(f, "{m} at offset {}", self.offset)
    }
}

pub struct Regex {
    prog: Prog,
    cache: RefCell<Cache>,
}

/// Capture positions: group 0 is the whole match.
#[derive(Clone, Debug)]
pub struct Captures {
    slots: Vec<u32>,
}

impl Captures {
    /// Room for the whole match and groups `1..=groups`.
    pub fn new(groups: usize) -> Captures {
        Captures {
            slots: vec![UNSET; 2 * (groups + 1)],
        }
    }

    /// Group `i` (`None` if it did not take part in the match or is out of range).
    pub fn get(&self, i: usize) -> Option<Range<usize>> {
        let (s, e) = (*self.slots.get(2 * i)?, *self.slots.get(2 * i + 1)?);
        (s != UNSET && e != UNSET).then_some(s as usize..e as usize)
    }

    /// Groups held, counting group 0.
    pub fn len(&self) -> usize {
        self.slots.len() / 2
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }
}

impl Regex {
    /// An extended (ERE) pattern.
    pub fn new(pattern: &str) -> Result<Regex, Error> {
        Regex::with_options(pattern.as_bytes(), Options::default())
    }

    pub fn with_options(pattern: &[u8], o: Options) -> Result<Regex, Error> {
        let parsed = parse::parse(pattern, o.basic)?;
        let prog = compile::compile(parsed, o.icase)?;
        let cache = RefCell::new(Cache::new(&prog));
        Ok(Regex { prog, cache })
    }

    /// Number of capture groups (not counting the whole match).
    pub fn groups(&self) -> usize {
        self.prog.groups as usize
    }

    /// Program size in instructions.
    pub fn program_len(&self) -> usize {
        self.prog.insts.len()
    }

    /// VM steps taken by the last search (for tests and limits).
    pub fn last_steps(&self) -> u64 {
        self.cache.borrow().steps
    }

    pub fn is_match(&self, hay: &[u8]) -> bool {
        let mut c = self.cache.borrow_mut();
        vm::search(&self.prog, &mut c, hay, 0, Mode::Exists, &mut [])
    }

    /// The leftmost-longest match starting at or after `start` (assertions see the bytes
    /// before `start`).
    pub fn find_at(&self, hay: &[u8], start: usize) -> Option<Range<usize>> {
        let mut out = [UNSET; 2];
        let mut c = self.cache.borrow_mut();
        vm::search(&self.prog, &mut c, hay, start, Mode::Longest, &mut out)
            .then_some(out[0] as usize..out[1] as usize)
    }

    pub fn find(&self, hay: &[u8]) -> Option<Range<usize>> {
        self.find_at(hay, 0)
    }

    /// Like [`Regex::find_at`], filling `caps` (groups beyond its size are not recorded).
    pub fn captures_at(&self, hay: &[u8], start: usize, caps: &mut Captures) -> bool {
        caps.slots.fill(UNSET);
        if caps.slots.len() < 2 {
            caps.slots.resize(2, UNSET);
        }
        let mut c = self.cache.borrow_mut();
        vm::search(
            &self.prog,
            &mut c,
            hay,
            start,
            Mode::Longest,
            &mut caps.slots,
        )
    }

    /// Successive non-overlapping matches. An empty match right where the previous match
    /// ended is skipped (`a*` on `baaac` matches at 0, 1..4 and 5).
    pub fn find_iter<'r, 'h>(&'r self, hay: &'h [u8]) -> FindIter<'r, 'h> {
        FindIter {
            re: self,
            hay,
            pos: 0,
            last_end: None,
        }
    }
}

pub struct FindIter<'r, 'h> {
    re: &'r Regex,
    hay: &'h [u8],
    pos: usize,
    last_end: Option<usize>,
}

impl Iterator for FindIter<'_, '_> {
    type Item = Range<usize>;

    fn next(&mut self) -> Option<Range<usize>> {
        loop {
            if self.pos > self.hay.len() {
                return None;
            }
            let m = self.re.find_at(self.hay, self.pos)?;
            let step = crate::utf8::len_at(self.hay, m.start);
            if m.is_empty() && self.last_end == Some(m.start) {
                self.pos = m.start + step;
                continue;
            }
            self.pos = if m.is_empty() { m.end + step } else { m.end };
            self.last_end = Some(m.end);
            return Some(m);
        }
    }
}

/// A pattern matching `lit` literally (in the extended syntax, or the basic one).
pub fn escape(lit: &[u8], basic: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(lit.len() * 2);
    for &b in lit {
        let special = if basic {
            matches!(b, b'.' | b'[' | b']' | b'\\' | b'*' | b'^' | b'$')
        } else {
            matches!(
                b,
                b'.' | b'['
                    | b']'
                    | b'\\'
                    | b'*'
                    | b'^'
                    | b'$'
                    | b'('
                    | b')'
                    | b'|'
                    | b'+'
                    | b'?'
                    | b'{'
                    | b'}'
            )
        };
        if special {
            out.push(b'\\');
        }
        out.push(b);
    }
    out
}

#[cfg(test)]
mod tests;
