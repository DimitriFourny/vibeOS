//! Pattern text -> syntax tree, for the extended (ERE) and basic (BRE) syntaxes.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use super::{Error, ErrorKind, MAX_DEPTH, MAX_GROUPS, MAX_REPEAT};
use crate::classes::Named;
use crate::utf8::{self, INVALID};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Look {
    /// `^`: the start of the haystack.
    Start,
    /// `$`: the end of the haystack.
    End,
    /// `\b`
    Word,
    /// `\B`
    NotWord,
    /// `\<`
    WordStart,
    /// `\>`
    WordEnd,
}

#[derive(Debug)]
pub enum Node {
    Empty,
    Unit(u32),
    /// `.`: any unit but a newline.
    Any,
    /// An index into the parser's sets.
    Set(u32),
    Look(Look),
    /// A capturing group and its index (1-based).
    Group(Box<Node>, u32),
    Concat(Vec<Node>),
    Alt(Vec<Node>),
    Repeat(Box<Node>, u32, Option<u32>),
}

/// A bracket expression or a class escape.
#[derive(Clone, Debug, Default)]
pub struct Set {
    /// Sorted, disjoint, inclusive.
    pub ranges: Vec<(u32, u32)>,
    /// Members: units in one of these classes...
    pub named: u16,
    /// ... or outside one of these (`[\D]`).
    pub not_named: u16,
    pub negate: bool,
}

impl Set {
    fn class(n: Named, negate: bool) -> Set {
        Set {
            named: n.bit(),
            negate,
            ..Set::default()
        }
    }

    #[inline]
    fn hit(&self, u: u32) -> bool {
        if self.named != 0 && Named::from_bits(self.named).any(|n| n.matches(u, true)) {
            return true;
        }
        if self.not_named != 0 && Named::from_bits(self.not_named).any(|n| !n.matches(u, true)) {
            return true;
        }
        // Few ranges in practice: a binary search over the sorted list.
        let i = self.ranges.partition_point(|&(_, hi)| hi < u);
        i < self.ranges.len() && self.ranges[i].0 <= u
    }

    #[inline]
    pub fn contains(&self, u: u32, icase: bool) -> bool {
        let mut h = self.hit(u);
        if !h && icase {
            let (l, up) = (utf8::lower(u), utf8::upper(u));
            h = (l != u && self.hit(l)) || (up != u && self.hit(up));
        }
        h != self.negate
    }

    fn normalize(&mut self) {
        self.ranges.sort_unstable();
        let mut out: Vec<(u32, u32)> = Vec::with_capacity(self.ranges.len());
        for &(lo, hi) in &self.ranges {
            match out.last_mut() {
                Some(last) if lo <= last.1.saturating_add(1) => last.1 = last.1.max(hi),
                _ => out.push((lo, hi)),
            }
        }
        self.ranges = out;
    }
}

pub struct Parsed {
    pub root: Node,
    pub sets: Vec<Set>,
    pub groups: u32,
}

struct Parser<'a> {
    p: &'a [u8],
    i: usize,
    basic: bool,
    groups: u32,
    sets: Vec<Set>,
}

pub fn parse(p: &[u8], basic: bool) -> Result<Parsed, Error> {
    let mut ps = Parser {
        p,
        i: 0,
        basic,
        groups: 0,
        sets: Vec::new(),
    };
    let root = ps.alt(0)?;
    if ps.i < p.len() {
        // Only a group close stops the top level early.
        return Err(ps.err(ErrorKind::UnmatchedClose));
    }
    Ok(Parsed {
        root,
        sets: ps.sets,
        groups: ps.groups,
    })
}

impl Parser<'_> {
    fn err(&self, kind: ErrorKind) -> Error {
        Error {
            kind,
            offset: self.i,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.p.get(self.i).copied()
    }

    fn peek2(&self) -> Option<u8> {
        self.p.get(self.i + 1).copied()
    }

    fn at_alt(&self) -> bool {
        if self.basic {
            self.peek() == Some(b'\\') && self.peek2() == Some(b'|')
        } else {
            self.peek() == Some(b'|')
        }
    }

    fn at_close(&self) -> bool {
        if self.basic {
            self.peek() == Some(b'\\') && self.peek2() == Some(b')')
        } else {
            self.peek() == Some(b')')
        }
    }

    fn alt(&mut self, depth: u32) -> Result<Node, Error> {
        if depth > MAX_DEPTH {
            return Err(self.err(ErrorKind::TooDeep));
        }
        let mut alts = vec![self.concat(depth)?];
        while self.at_alt() {
            self.i += if self.basic { 2 } else { 1 };
            alts.push(self.concat(depth)?);
        }
        Ok(if alts.len() == 1 {
            alts.pop().unwrap_or(Node::Empty)
        } else {
            Node::Alt(alts)
        })
    }

    fn concat(&mut self, depth: u32) -> Result<Node, Error> {
        let mut items: Vec<Node> = Vec::new();
        while self.i < self.p.len() && !self.at_alt() && !self.at_close() {
            // A quantifier with nothing (or an anchor) before it is a literal.
            let repeatable = matches!(items.last(), Some(n) if !matches!(n, Node::Look(_)));
            if repeatable && let Some((min, max)) = self.quantifier()? {
                let Some(last) = items.pop() else {
                    unreachable!()
                };
                items.push(Node::Repeat(Box::new(last), min, max));
                continue;
            }
            let at_start = items.is_empty();
            let node = self.atom(depth, at_start)?;
            items.push(node);
        }
        Ok(match items.len() {
            0 => Node::Empty,
            1 => items.pop().unwrap_or(Node::Empty),
            _ => Node::Concat(items),
        })
    }

    /// A quantifier at the cursor (consumed), if there is one.
    fn quantifier(&mut self) -> Result<Option<(u32, Option<u32>)>, Error> {
        let Some(c) = self.peek() else {
            return Ok(None);
        };
        if c == b'*' {
            self.i += 1;
            return Ok(Some((0, None)));
        }
        if self.basic {
            if c != b'\\' {
                return Ok(None);
            }
            match self.peek2() {
                Some(b'+') => {
                    self.i += 2;
                    Ok(Some((1, None)))
                }
                Some(b'?') => {
                    self.i += 2;
                    Ok(Some((0, Some(1))))
                }
                Some(b'{') => {
                    let save = self.i;
                    self.i += 2;
                    match self.interval()? {
                        Some(q) => Ok(Some(q)),
                        None => {
                            self.i = save;
                            Err(self.err(ErrorKind::BadInterval))
                        }
                    }
                }
                _ => Ok(None),
            }
        } else {
            match c {
                b'+' => {
                    self.i += 1;
                    Ok(Some((1, None)))
                }
                b'?' => {
                    self.i += 1;
                    Ok(Some((0, Some(1))))
                }
                b'{' => {
                    let save = self.i;
                    self.i += 1;
                    match self.interval()? {
                        Some(q) => Ok(Some(q)),
                        // Not an interval: a literal `{`, as GNU grep -E does.
                        None => {
                            self.i = save;
                            Ok(None)
                        }
                    }
                }
                _ => Ok(None),
            }
        }
    }

    /// `m}`, `m,}`, `m,n}`, `,n}` (after the opening brace); `None` if malformed.
    fn interval(&mut self) -> Result<Option<(u32, Option<u32>)>, Error> {
        let min = self.number()?;
        let comma = self.peek() == Some(b',');
        let max = if comma {
            self.i += 1;
            self.number()?
        } else {
            min
        };
        let close = if self.basic {
            self.peek() == Some(b'\\') && self.peek2() == Some(b'}')
        } else {
            self.peek() == Some(b'}')
        };
        // `{}`, `{,}` and anything unclosed are not intervals.
        if !close || (min.is_none() && max.is_none()) {
            return Ok(None);
        }
        self.i += if self.basic { 2 } else { 1 };
        let min = min.unwrap_or(0);
        if let Some(max) = max
            && max < min
        {
            return Err(self.err(ErrorKind::BadInterval));
        }
        Ok(Some((min, max)))
    }

    fn number(&mut self) -> Result<Option<u32>, Error> {
        let mut v: Option<u32> = None;
        while let Some(d) = self.peek().filter(u8::is_ascii_digit) {
            let n = v.unwrap_or(0) * 10 + (d - b'0') as u32;
            if n > MAX_REPEAT {
                return Err(self.err(ErrorKind::RepeatTooLarge));
            }
            v = Some(n);
            self.i += 1;
        }
        Ok(v)
    }

    fn unit(&mut self) -> u32 {
        let (u, n) = utf8::decode(self.p, self.i);
        self.i += n;
        u
    }

    fn set(&mut self, s: Set) -> Node {
        self.sets.push(s);
        Node::Set(self.sets.len() as u32 - 1)
    }

    fn atom(&mut self, depth: u32, at_start: bool) -> Result<Node, Error> {
        let c = self.p[self.i];
        match c {
            b'(' if !self.basic => {
                self.i += 1;
                self.group(depth)
            }
            b')' if !self.basic => Err(self.err(ErrorKind::UnmatchedClose)),
            b'.' => {
                self.i += 1;
                Ok(Node::Any)
            }
            b'[' => {
                self.i += 1;
                let s = self.bracket()?;
                Ok(self.set(s))
            }
            b'^' if !self.basic || at_start => {
                self.i += 1;
                Ok(Node::Look(Look::Start))
            }
            b'$' if !self.basic || self.dollar_ends() => {
                self.i += 1;
                Ok(Node::Look(Look::End))
            }
            b'*' if self.basic && at_start => {
                self.i += 1;
                Ok(Node::Unit('*' as u32))
            }
            b'\\' => self.escape(depth),
            _ => Ok(Node::Unit(self.unit())),
        }
    }

    /// In BRE, `$` is an anchor only at the end of the pattern or of a group / alternative.
    fn dollar_ends(&self) -> bool {
        match self.p.get(self.i + 1) {
            None => true,
            Some(b'\\') => matches!(self.p.get(self.i + 2), Some(b')' | b'|')),
            _ => false,
        }
    }

    fn group(&mut self, depth: u32) -> Result<Node, Error> {
        if self.groups >= MAX_GROUPS {
            return Err(self.err(ErrorKind::TooManyGroups));
        }
        self.groups += 1;
        let g = self.groups;
        // Errors point at the opening `(` / `\(`, which the caller has consumed.
        let open = self.i - if self.basic { 2 } else { 1 };
        let inner = self.alt(depth + 1)?;
        if !self.at_close() {
            return Err(Error {
                kind: ErrorKind::UnmatchedOpen,
                offset: open,
            });
        }
        self.i += if self.basic { 2 } else { 1 };
        Ok(Node::Group(Box::new(inner), g))
    }

    fn escape(&mut self, depth: u32) -> Result<Node, Error> {
        let Some(c) = self.peek2() else {
            return Err(self.err(ErrorKind::TrailingBackslash));
        };
        if self.basic && c == b'(' {
            self.i += 2;
            return self.group(depth);
        }
        if self.basic && c == b')' {
            return Err(self.err(ErrorKind::UnmatchedClose));
        }
        let node = match c {
            b'd' => Some(Set::class(Named::Digit, false)),
            b'D' => Some(Set::class(Named::Digit, true)),
            b'w' => Some(Set::class(Named::Word, false)),
            b'W' => Some(Set::class(Named::Word, true)),
            b's' => Some(Set::class(Named::Space, false)),
            b'S' => Some(Set::class(Named::Space, true)),
            _ => None,
        };
        if let Some(s) = node {
            self.i += 2;
            return Ok(self.set(s));
        }
        let look = match c {
            b'b' => Some(Look::Word),
            b'B' => Some(Look::NotWord),
            b'<' => Some(Look::WordStart),
            b'>' => Some(Look::WordEnd),
            _ => None,
        };
        if let Some(l) = look {
            self.i += 2;
            return Ok(Node::Look(l));
        }
        match c {
            b'n' => {
                self.i += 2;
                Ok(Node::Unit('\n' as u32))
            }
            b't' => {
                self.i += 2;
                Ok(Node::Unit('\t' as u32))
            }
            b'1'..=b'9' => Err(self.err(ErrorKind::Backreference)),
            c if c.is_ascii_alphanumeric() => Err(self.err(ErrorKind::UnknownEscape(c))),
            _ => {
                self.i += 1;
                Ok(Node::Unit(self.unit()))
            }
        }
    }

    /// After `[`: up to and including the closing `]`.
    fn bracket(&mut self) -> Result<Set, Error> {
        let open = self.i - 1;
        let unterminated = Error {
            kind: ErrorKind::UnterminatedBracket,
            offset: open,
        };
        let mut s = Set::default();
        if self.peek() == Some(b'^') {
            s.negate = true;
            self.i += 1;
        }
        let mut first = true;
        loop {
            let Some(c) = self.peek() else {
                return Err(unterminated);
            };
            if c == b']' && !first {
                self.i += 1;
                break;
            }
            first = false;
            let lo = match self.bracket_item(&mut s)? {
                Some(u) => u,
                None => continue,
            };
            if self.peek() == Some(b'-') && self.peek2().is_some_and(|c| c != b']') {
                self.i += 1;
                let mut dummy = Set::default();
                let Some(hi) = self.bracket_item(&mut dummy)? else {
                    return Err(self.err(ErrorKind::BadRange));
                };
                if hi < lo {
                    return Err(self.err(ErrorKind::BadRange));
                }
                s.ranges.push((lo, hi));
            } else {
                s.ranges.push((lo, lo));
            }
        }
        s.normalize();
        Ok(s)
    }

    /// One bracket element: a unit (returned) or a class (added to `s`, `None`).
    fn bracket_item(&mut self, s: &mut Set) -> Result<Option<u32>, Error> {
        let Some(c) = self.peek() else {
            return Err(self.err(ErrorKind::UnterminatedBracket));
        };
        if c == b'[' && matches!(self.peek2(), Some(b':' | b'.' | b'=')) {
            let kind = self.p[self.i + 1];
            let body = self.i + 2;
            let Some(len) = self.p[body..]
                .windows(2)
                .position(|w| w[0] == kind && w[1] == b']')
            else {
                return Err(self.err(ErrorKind::UnterminatedBracket));
            };
            let name = &self.p[body..body + len];
            self.i = body + len + 2;
            if kind == b':' {
                let Some(n) = Named::parse(name) else {
                    return Err(self.err(ErrorKind::UnknownClass));
                };
                s.named |= n.bit();
                return Ok(None);
            }
            // `[.x.]` and `[=x=]`: a single character only.
            if name.is_empty() {
                return Err(self.err(ErrorKind::UnknownClass));
            }
            let (u, n) = utf8::decode(name, 0);
            if n != name.len() {
                return Err(self.err(ErrorKind::UnknownClass));
            }
            return Ok(Some(u));
        }
        if c == b'\\' {
            // An extension: escapes inside brackets (`[\]\-]`, `[\d_]`, `[\n]`).
            let Some(e) = self.peek2() else {
                return Err(self.err(ErrorKind::UnterminatedBracket));
            };
            let class = match e {
                b'd' => Some((Named::Digit, false)),
                b'D' => Some((Named::Digit, true)),
                b'w' => Some((Named::Word, false)),
                b'W' => Some((Named::Word, true)),
                b's' => Some((Named::Space, false)),
                b'S' => Some((Named::Space, true)),
                _ => None,
            };
            if let Some((n, neg)) = class {
                self.i += 2;
                if neg {
                    s.not_named |= n.bit();
                } else {
                    s.named |= n.bit();
                }
                return Ok(None);
            }
            self.i += 1;
            return Ok(Some(match e {
                b'n' => {
                    self.i += 1;
                    '\n' as u32
                }
                b't' => {
                    self.i += 1;
                    '\t' as u32
                }
                _ => self.unit(),
            }));
        }
        let u = self.unit();
        debug_assert!(u <= INVALID + 0xFF);
        Ok(Some(u))
    }
}
