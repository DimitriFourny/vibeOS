//! Patterns: `*` (any run of characters), `?` (one character), `[...]` (one character of a
//! class: `[abc]`, `[a-z]`, `[!x]` or `[^x]` for "not", `[[:digit:]]` and the other POSIX
//! names), `\c` (`c` itself). A `[` without its `]` is an ordinary character. No `**`.
//!
//! Filename expansion ([`expand`]): a pattern component never matches across `/`, and a
//! leading `.` must be matched literally (`*` does not list hidden files). The same patterns
//! serve `case` ([`matches_name`]) and the `${NAME#pattern}` family ([`prefix`], [`suffix`]),
//! which have no such rule.
//!
//! Pure: the directory listing is a callback, so it is tested on the host. Matching is linear
//! in practice ([`matches_name`]: one backtrack point) or `O(text × pattern)` at worst
//! ([`prefix`], [`suffix`], [`Pattern::find`]: a set of pattern positions advanced one character
//! at a time), never exponential.

use alloc::string::String;
use alloc::vec::Vec;

/// Lists an absolute directory: `(name, is_dir)` of each entry, `None` if unreadable.
pub type ListDir<'a> = dyn FnMut(&str) -> Option<Vec<(String, bool)>> + 'a;

/// Most names one pattern expands to (more would not fit a command line anyway).
pub const MATCHES_MAX: usize = 4096;

#[derive(Clone, Debug)]
enum Tok {
    Star,
    Any,
    Char(char),
    Class { not: bool, items: Vec<Item> },
}

#[derive(Clone, Copy, Debug)]
enum Item {
    One(char),
    Range(char, char),
    Named(fn(char) -> bool),
}

impl Tok {
    /// Whether this one-character token takes `c`.
    fn takes(&self, c: char) -> bool {
        match self {
            Tok::Star => true,
            Tok::Any => true,
            Tok::Char(x) => *x == c,
            Tok::Class { not, items } => {
                let hit = items.iter().any(|i| match *i {
                    Item::One(x) => x == c,
                    Item::Range(a, b) => a <= c && c <= b,
                    Item::Named(f) => f(c),
                });
                hit != *not
            }
        }
    }
}

fn named(name: &str) -> Option<fn(char) -> bool> {
    Some(match name {
        "alpha" => |c: char| c.is_ascii_alphabetic(),
        "digit" => |c: char| c.is_ascii_digit(),
        "alnum" => |c: char| c.is_ascii_alphanumeric(),
        "upper" => |c: char| c.is_ascii_uppercase(),
        "lower" => |c: char| c.is_ascii_lowercase(),
        "space" => |c: char| c.is_ascii_whitespace() || c == '\x0b',
        "blank" => |c: char| c == ' ' || c == '\t',
        "punct" => |c: char| c.is_ascii_punctuation(),
        "xdigit" => |c: char| c.is_ascii_hexdigit(),
        "cntrl" => |c: char| c.is_ascii_control(),
        "print" => |c: char| (' '..='~').contains(&c),
        "graph" => |c: char| c.is_ascii_graphic(),
        _ => return None,
    })
}

/// A bracket expression starting at `p[i]` (the `[`): the class and the index after its `]`,
/// or `None` when it is not one (no closing `]`: the `[` is an ordinary character).
fn class(p: &[char], i: usize) -> Option<(Tok, usize)> {
    let mut j = i + 1;
    let not = matches!(p.get(j), Some('!' | '^'));
    if not {
        j += 1;
    }
    let mut items = Vec::new();
    let start = j;
    loop {
        let c = *p.get(j)?;
        if c == ']' && j > start {
            return Some((Tok::Class { not, items }, j + 1));
        }
        if c == '[' && p.get(j + 1) == Some(&':') {
            // `[:name:]`
            let rest = &p[j + 2..];
            if let Some(k) = rest.windows(2).position(|w| w == [':', ']']) {
                let name: String = rest[..k].iter().collect();
                if let Some(f) = named(&name) {
                    items.push(Item::Named(f));
                    j += 2 + k + 2;
                    continue;
                }
            }
        }
        let lo = if c == '\\' {
            j += 1;
            *p.get(j)?
        } else {
            c
        };
        j += 1;
        if p.get(j) == Some(&'-') && p.get(j + 1).is_some_and(|&c| c != ']') {
            let mut hi = p[j + 1];
            j += 2;
            if hi == '\\' {
                hi = *p.get(j)?;
                j += 1;
            }
            items.push(Item::Range(lo, hi));
        } else {
            items.push(Item::One(lo));
        }
    }
}

fn compile(pat: &str) -> Vec<Tok> {
    let p: Vec<char> = pat.chars().collect();
    let mut out = Vec::with_capacity(p.len());
    let mut i = 0;
    while i < p.len() {
        match p[i] {
            '*' => {
                if !matches!(out.last(), Some(Tok::Star)) {
                    out.push(Tok::Star);
                }
                i += 1;
            }
            '?' => {
                out.push(Tok::Any);
                i += 1;
            }
            '[' => match class(&p, i) {
                Some((t, next)) => {
                    out.push(t);
                    i = next;
                }
                None => {
                    out.push(Tok::Char('['));
                    i += 1;
                }
            },
            '\\' => {
                match p.get(i + 1) {
                    Some(&c) => out.push(Tok::Char(c)),
                    // A dangling escape matches nothing.
                    None => out.push(Tok::Class {
                        not: false,
                        items: Vec::new(),
                    }),
                }
                i += 2;
            }
            c => {
                out.push(Tok::Char(c));
                i += 1;
            }
        }
    }
    out
}

/// True if `name` matches `pat`, a leading `.` of `name` only matched by a literal `.`
/// (filename expansion's rule: `*` does not list hidden files).
pub fn matches(pat: &str, name: &str) -> bool {
    if name.starts_with('.') && !pat.starts_with('.') && !pat.starts_with("\\.") {
        return false;
    }
    matches_name(pat, name)
}

/// True if `name` matches `pat`, with no special case for a leading `.` (what `find -name`
/// and `case` do). Iterative, linear in practice: one backtrack point.
pub fn matches_name(pat: &str, name: &str) -> bool {
    matches_toks(&compile(pat), name)
}

fn matches_toks(p: &[Tok], name: &str) -> bool {
    let n: Vec<char> = name.chars().collect();
    let (mut pi, mut ni) = (0, 0);
    // Where the last `*` was, and the name position it currently covers up to.
    let mut star: Option<(usize, usize)> = None;
    while ni < n.len() {
        match p.get(pi) {
            Some(Tok::Star) => {
                star = Some((pi, ni));
                pi += 1;
                continue;
            }
            Some(t) if t.takes(n[ni]) => {
                pi += 1;
                ni += 1;
                continue;
            }
            _ => {}
        }
        match star {
            Some((sp, sn)) => {
                pi = sp + 1;
                ni = sn + 1;
                star = Some((sp, sn + 1));
            }
            None => return false,
        }
    }
    while matches!(p.get(pi), Some(Tok::Star)) {
        pi += 1;
    }
    pi == p.len()
}

/// The positions of `p` reachable from `set` through `*` (which may match nothing).
fn close(p: &[Tok], set: &mut [bool]) {
    for i in 0..p.len() {
        if set[i] && matches!(p[i], Tok::Star) {
            set[i + 1] = true;
        }
    }
}

/// Feeds `chars` to the pattern `p` and calls `hit(k)` after every `k` characters (from 0)
/// at which the pattern matches them all; stops when `hit` returns `true` or nothing can
/// match any more.
fn scan(p: &[Tok], chars: impl Iterator<Item = char>, hit: &mut dyn FnMut(usize) -> bool) {
    let m = p.len();
    let mut set = alloc::vec![false; m + 1];
    let mut next = alloc::vec![false; m + 1];
    set[0] = true;
    close(p, &mut set);
    if set[m] && hit(0) {
        return;
    }
    for (k, c) in chars.enumerate() {
        next.iter_mut().for_each(|b| *b = false);
        let mut any = false;
        for i in 0..m {
            if !set[i] {
                continue;
            }
            match &p[i] {
                Tok::Star => {
                    next[i] = true;
                    any = true;
                }
                t if t.takes(c) => {
                    next[i + 1] = true;
                    any = true;
                }
                _ => {}
            }
        }
        core::mem::swap(&mut set, &mut next);
        if !any {
            return;
        }
        close(p, &mut set);
        if set[m] && hit(k + 1) {
            return;
        }
    }
}

/// The byte length of the shortest (or longest) prefix of `s` that `pat` matches.
pub fn prefix(pat: &str, s: &str, longest: bool) -> Option<usize> {
    let p = compile(pat);
    let mut found = None;
    scan(&p, s.chars(), &mut |k| {
        found = Some(k);
        !longest
    });
    // Characters to bytes.
    found.map(|k| s.char_indices().nth(k).map_or(s.len(), |(i, _)| i))
}

/// The byte offset where the shortest (or longest) suffix of `s` that `pat` matches starts.
pub fn suffix(pat: &str, s: &str, longest: bool) -> Option<usize> {
    let mut p = compile(pat);
    p.reverse();
    let mut found = None;
    scan(&p, s.chars().rev(), &mut |k| {
        found = Some(k);
        !longest
    });
    found.map(|k| {
        if k == 0 {
            s.len()
        } else {
            s.char_indices().rev().nth(k - 1).map_or(0, |(i, _)| i)
        }
    })
}

/// A pattern compiled once for repeated searches (`${NAME//pattern/text}`).
pub struct Pattern(Vec<Tok>);

impl Pattern {
    pub fn new(pat: &str) -> Pattern {
        Pattern(compile(pat))
    }

    /// The leftmost non-empty match in `s` at or after byte `from`, the longest there: its
    /// byte range. One pass over `s` with a set of pattern positions, each holding the
    /// earliest start that reaches it (two threads meeting there have the same future, so
    /// the earlier one wins): `O(text × pattern)`, never backtracking.
    pub fn find(&self, s: &str, from: usize) -> Option<(usize, usize)> {
        const NONE: usize = usize::MAX;
        let p = &self.0;
        let m = p.len();
        let mut set = alloc::vec![NONE; m + 1];
        let mut next = alloc::vec![NONE; m + 1];
        let mut best: Option<(usize, usize)> = None;
        let mut chars = s[from..].char_indices();
        let mut pos = from;
        loop {
            if best.is_none() {
                set[0] = set[0].min(pos);
            }
            for i in 0..m {
                if set[i] != NONE && matches!(p[i], Tok::Star) {
                    set[i + 1] = set[i + 1].min(set[i]);
                }
            }
            let start = set[m];
            if start < pos && best.is_none_or(|(a, b)| start < a || start == a && pos > b) {
                best = Some((start, pos));
            }
            if let Some((a, _)) = best {
                // Only a start as far left can still win.
                set.iter_mut().filter(|x| **x > a).for_each(|x| *x = NONE);
            }
            let Some((_, c)) = chars.next() else { break };
            next.iter_mut().for_each(|x| *x = NONE);
            let mut any = false;
            for i in 0..m {
                let st = set[i];
                if st == NONE {
                    continue;
                }
                let to = match &p[i] {
                    Tok::Star => i,
                    t if t.takes(c) => i + 1,
                    _ => continue,
                };
                next[to] = next[to].min(st);
                any = true;
            }
            core::mem::swap(&mut set, &mut next);
            pos += c.len_utf8();
            if !any && best.is_some() {
                break;
            }
        }
        best
    }
}

/// The pattern has wildcards: an unescaped `*` or `?`, or a `[` that opens a class.
pub fn has_wildcards(pat: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let mut i = 0;
    while i < p.len() {
        match p[i] {
            '\\' => i += 2,
            '*' | '?' => return true,
            '[' if class(&p, i).is_some() => return true,
            _ => i += 1,
        }
    }
    false
}

/// The pattern with its escapes removed (the word as typed, for when nothing matches).
pub fn unescape(pat: &str) -> String {
    let mut s = String::new();
    let mut esc = false;
    for c in pat.chars() {
        if !esc && c == '\\' {
            esc = true;
            continue;
        }
        esc = false;
        s.push(c);
    }
    s
}

/// Expands `pat` (relative to the directory `cwd`, or absolute) into the matching paths,
/// sorted, written as the pattern was (relative stays relative). `list(dir)` returns the
/// entries of the absolute directory `dir` as `(name, is_dir)`, or `None` if it cannot be
/// read. An empty result means nothing matched (the caller keeps the word).
pub fn expand(pat: &str, cwd: &str, list: &mut ListDir) -> Vec<String> {
    let absolute = pat.starts_with('/');
    let comps: Vec<&str> = pat.split('/').filter(|c| !c.is_empty()).collect();
    let trailing_slash = pat.ends_with('/') && !comps.is_empty();
    // (shown prefix, absolute directory) of each partial match.
    let mut cur: Vec<(String, String)> = Vec::new();
    cur.push(if absolute {
        (String::from("/"), String::from("/"))
    } else {
        (String::new(), String::from(cwd))
    });
    let mut wild = false;
    for (k, comp) in comps.iter().enumerate() {
        let last = k + 1 == comps.len();
        let want_dir = !last || trailing_slash;
        let literal = !has_wildcards(comp);
        wild |= !literal;
        let toks = compile(comp);
        let hidden_ok = comp.starts_with('.') || comp.starts_with("\\.");
        let mut next = Vec::new();
        for (shown, dir) in &cur {
            // Before the first wildcard nothing needs listing; after it, a literal name
            // must exist.
            if literal && (!wild || matches!(*comp, "." | "..")) {
                let lit = unescape(comp);
                let real = match lit.as_str() {
                    "." => dir.clone(),
                    ".." => String::from(
                        dir.rsplit_once('/')
                            .map_or("/", |(p, _)| if p.is_empty() { "/" } else { p }),
                    ),
                    _ => join(dir, &lit),
                };
                next.push((join(shown, &lit), real));
                continue;
            }
            let Some(mut ents) = list(dir) else { continue };
            ents.sort_unstable();
            let lit = literal.then(|| unescape(comp));
            for (name, is_dir) in ents {
                let hit = match &lit {
                    Some(l) => *l == name,
                    None => (hidden_ok || !name.starts_with('.')) && matches_toks(&toks, &name),
                };
                if hit && (is_dir || !want_dir) {
                    if next.len() >= MATCHES_MAX {
                        break;
                    }
                    next.push((join(shown, &name), join(dir, &name)));
                }
            }
        }
        cur = next;
        if cur.is_empty() {
            break;
        }
    }
    let mut out: Vec<String> = cur
        .into_iter()
        .map(|(mut s, _)| {
            if trailing_slash {
                s.push('/');
            }
            s
        })
        .collect();
    out.sort_unstable();
    out
}

fn join(dir: &str, name: &str) -> String {
    let mut s = String::from(dir);
    if !s.is_empty() && !s.ends_with('/') {
        s.push('/');
    }
    s.push_str(name);
    s
}
