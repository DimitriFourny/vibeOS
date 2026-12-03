use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use std::format;
use std::vec;

use super::*;
use crate::utf8;

fn ere(p: &str) -> Regex {
    Regex::new(p).unwrap_or_else(|e| panic!("{p}: {e}"))
}

fn bre(p: &str) -> Regex {
    Regex::with_options(
        p.as_bytes(),
        Options {
            basic: true,
            icase: false,
        },
    )
    .unwrap_or_else(|e| panic!("{p}: {e}"))
}

fn icase(p: &str) -> Regex {
    Regex::with_options(
        p.as_bytes(),
        Options {
            basic: false,
            icase: true,
        },
    )
    .unwrap()
}

fn found(re: &Regex, h: &str) -> Option<String> {
    re.find(h.as_bytes()).map(|r| String::from(&h[r]))
}

#[test]
fn table() {
    // (pattern, haystack, leftmost-longest match)
    let cases: &[(&str, &str, Option<&str>)] = &[
        ("abc", "xxabcxx", Some("abc")),
        ("a|ab", "abc", Some("ab")),
        ("ab|a", "abc", Some("ab")),
        ("(a|ab)(c|bcd)", "abcd", Some("abcd")),
        ("a*", "baaa", Some("")),
        ("a+", "baaa", Some("aaa")),
        ("x*", "", Some("")),
        ("a?b", "ab", Some("ab")),
        ("a{2}", "aaaa", Some("aa")),
        ("a{2,}", "aaaa", Some("aaaa")),
        ("a{1,2}", "aaaa", Some("aa")),
        ("a{,2}b", "aaab", Some("aab")),
        ("a{0}b", "ab", Some("b")),
        ("^ab", "ab", Some("ab")),
        ("^ab", "cab", None),
        ("ab$", "cab", Some("ab")),
        ("ab$", "abc", None),
        ("^$", "", Some("")),
        ("^$", "x", None),
        ("a.c", "abc", Some("abc")),
        ("a.c", "a\nc", None),
        ("a.c", "aéc", Some("aéc")),
        ("[abc]+", "xcabz", Some("cab")),
        ("[^abc]+", "abxyzc", Some("xyz")),
        ("[a-c]+", "zzbca", Some("bca")),
        ("[]a]+", "x]a]", Some("]a]")),
        ("[^]a]+", "]]bb", Some("bb")),
        ("[a-]+", "x-a-", Some("-a-")),
        ("[[:digit:]]+", "ab123c", Some("123")),
        ("[[:alpha:]]+", "12héllo3", Some("héllo")),
        ("[[:upper:][:digit:]]+", "abC1Dx", Some("C1D")),
        ("[[:space:]]", "a\tb", Some("\t")),
        ("[[:punct:]]+", "ab.,;c", Some(".,;")),
        ("[[:xdigit:]]+", "xx0aFgz", Some("0aF")),
        ("\\d+", "ab42", Some("42")),
        ("\\D+", "42ab4", Some("ab")),
        ("\\w+", "  foo_1 ", Some("foo_1")),
        ("\\W+", "foo  bar", Some("  ")),
        ("\\s+", "a \t b", Some(" \t ")),
        ("\\S+", "  ab ", Some("ab")),
        ("[\\d_]+", "ab1_2c", Some("1_2")),
        ("\\bfoo\\b", "afoo foo", Some("foo")),
        ("\\Boo", "foo", Some("oo")),
        ("\\<b", "ab b", Some("b")),
        ("a\\>", "ab a", Some("a")),
        ("\\.", "a.b", Some(".")),
        ("a\\|b", "a|b", Some("a|b")),
        ("\\(x\\)", "(x)", Some("(x)")),
        ("a{", "a{", Some("a{")),
        ("a{x}", "a{x}", Some("a{x}")),
        ("*a", "*a", Some("*a")),
        ("+", "a+", Some("+")),
        ("(a|)+b", "aab", Some("aab")),
        ("()", "x", Some("")),
        ("a|", "b", Some("")),
        ("(ab|a)(bc|c)?", "abc", Some("abc")),
        ("é+", "aééb", Some("éé")),
        ("[é-ê]+", "aéêb", Some("éê")),
        ("x\\ty", "x\ty", Some("x\ty")),
        ("[\\n]", "a\nb", Some("\n")),
    ];
    for &(p, h, want) in cases {
        let re = ere(p);
        assert_eq!(found(&re, h).as_deref(), want, "{p:?} on {h:?}");
        assert_eq!(re.is_match(h.as_bytes()), want.is_some(), "{p:?} on {h:?}");
    }
}

#[test]
fn basic_syntax() {
    let cases: &[(&str, &str, Option<&str>)] = &[
        ("a+", "aa+", Some("a+")),
        ("a\\+", "baa", Some("aa")),
        ("a\\?b", "b", Some("b")),
        ("\\(ab\\)*c", "ababc", Some("ababc")),
        ("a\\|b", "xb", Some("b")),
        ("a\\{2\\}", "aaa", Some("aa")),
        ("a{2}", "a{2}", Some("a{2}")),
        ("(a)", "(a)", Some("(a)")),
        ("*a", "x*a", Some("*a")),
        ("\\(*a\\)", "*a", Some("*a")),
        ("a^b", "a^b", Some("a^b")),
        ("a$b", "a$b", Some("a$b")),
        ("^a", "ab", Some("a")),
        ("b$", "ab", Some("b")),
        ("\\(b$\\)", "ab", Some("b")),
        ("x|y", "x|y", Some("x|y")),
        (".*", "abc", Some("abc")),
    ];
    for &(p, h, want) in cases {
        assert_eq!(found(&bre(p), h).as_deref(), want, "BRE {p:?} on {h:?}");
    }
}

#[test]
fn case_insensitive() {
    assert_eq!(
        found(&icase("hello"), "Say HeLLo").as_deref(),
        Some("HeLLo")
    );
    assert_eq!(found(&icase("[a-c]+"), "xABCd").as_deref(), Some("ABC"));
    assert_eq!(found(&icase("[^a]+"), "AAbB").as_deref(), Some("bB"));
    assert_eq!(found(&icase("ÉTÉ"), "un été").as_deref(), Some("été"));
    assert_eq!(found(&icase("[[:lower:]]+"), "ABc").as_deref(), Some("ABc"));
    assert!(!icase("x").is_match(b"y"));
}

#[test]
fn captures() {
    let re = ere("(a+)(b+)?(c)");
    let mut c = Captures::new(re.groups());
    assert!(re.captures_at(b"xaac", 0, &mut c));
    assert_eq!(c.get(0), Some(1..4));
    assert_eq!(c.get(1), Some(1..3));
    assert_eq!(c.get(2), None);
    assert_eq!(c.get(3), Some(3..4));
    assert_eq!(c.get(4), None);
    // Last iteration wins.
    let re = ere("(a|b)*");
    let mut c = Captures::new(1);
    assert!(re.captures_at(b"abab", 0, &mut c));
    assert_eq!(c.get(1), Some(3..4));
    // Fewer slots than groups: no panic.
    let re = ere("(a)(b)(c)");
    let mut c = Captures::new(1);
    assert!(re.captures_at(b"abc", 0, &mut c));
    assert_eq!(
        (c.get(0), c.get(1), c.get(2)),
        (Some(0..3), Some(0..1), None)
    );
    // find_at sees what is before the start.
    let re = ere("^a");
    assert_eq!(re.find_at(b"aa", 1), None);
    let re = ere("\\ba");
    assert_eq!(re.find_at(b"ba a", 1), Some(3..4));
}

#[test]
fn iteration_and_empty_matches() {
    let all = |p: &str, h: &str| -> Vec<(usize, usize)> {
        ere(p)
            .find_iter(h.as_bytes())
            .map(|r| (r.start, r.end))
            .collect()
    };
    assert_eq!(all("a*", "baaac"), [(0, 0), (1, 4), (5, 5)]);
    assert_eq!(all("x*", "abc"), [(0, 0), (1, 1), (2, 2), (3, 3)]);
    assert_eq!(all("[0-9]+", "a1b22c333"), [(1, 2), (3, 5), (6, 9)]);
    assert_eq!(all("é*", "aé"), [(0, 0), (1, 3)]);
    assert_eq!(all("b*", "\u{FF}"), [(0, 0), (2, 2)]);
}

#[test]
fn errors() {
    let bad: &[(&str, ErrorKind)] = &[
        ("(a", ErrorKind::UnmatchedOpen),
        ("a)", ErrorKind::UnmatchedClose),
        ("[a", ErrorKind::UnterminatedBracket),
        ("[z-a]", ErrorKind::BadRange),
        ("[[:nope:]]", ErrorKind::UnknownClass),
        ("a{3,1}", ErrorKind::BadInterval),
        ("a{1001}", ErrorKind::RepeatTooLarge),
        ("(a{1000}){1000}", ErrorKind::TooLarge),
        ("((a{100}){100}){100}", ErrorKind::TooLarge),
        ("(a)\\1", ErrorKind::Backreference),
        ("\\q", ErrorKind::UnknownEscape(b'q')),
        ("a\\", ErrorKind::TrailingBackslash),
    ];
    for &(p, k) in bad {
        match Regex::new(p) {
            Err(e) => assert_eq!(e.kind, k, "{p}"),
            Ok(_) => panic!("{p} compiled"),
        }
    }
    let deep = format!("{}a{}", "(".repeat(500), ")".repeat(500));
    assert_eq!(
        Regex::new(&deep).err().map(|e| e.kind),
        Some(ErrorKind::TooDeep)
    );
    let r = Regex::with_options(
        b"\\(a",
        Options {
            basic: true,
            icase: false,
        },
    );
    assert_eq!(
        r.err().map(|e| (e.kind, e.offset)),
        Some((ErrorKind::UnmatchedOpen, 0))
    );
    // Errors print, pointing at the culprit.
    let e = Regex::new("a(b|(c)").err().unwrap();
    assert_eq!(format!("{e}"), "unmatched ( or \\( at offset 1");
    let e = Regex::new("[a").err().unwrap();
    assert_eq!(format!("{e}"), "unterminated [ at offset 0");
}

#[test]
fn invalid_utf8_never_panics() {
    let pats: &[&[u8]] = &[
        b"\xFF+",
        b"[\xFF-\xFF]",
        b".",
        b"[^a]",
        b"\xC3",
        b"\\w",
        b"\\b",
    ];
    let hays: &[&[u8]] = &[
        b"\xFF\xFE",
        b"\xC3",
        b"a\xC3\xA9\xE2\x82",
        b"\xF0\x9F\x98",
        b"",
    ];
    for p in pats {
        let re = Regex::with_options(p, Options::default()).unwrap();
        for h in hays {
            for s in 0..=h.len() {
                let _ = re.find_at(h, s);
            }
            let _ = re.find_iter(h).count();
        }
    }
    let re = Regex::with_options(b"\xFF+", Options::default()).unwrap();
    assert_eq!(re.find(b"a\xFF\xFFb"), Some(1..3));
    assert_eq!(ere(".").find(b"\xFF"), Some(0..1));
    assert_eq!(ere("\\w").find(b"\xFFa"), Some(1..2));
}

/// Steps per position are bounded by twice the program size, whatever the pattern.
#[test]
fn pathological_patterns_are_linear() {
    let pats = [
        "(a*)*b",
        "(a|aa)+$",
        "(a|a)*c",
        "((a{1,10}){1,10}){1,10}b",
        "(x+x+)+y",
        "(.*)*z",
        "(\\w+\\s?)*$!",
        "(a|b|ab)*bc$",
    ];
    for p in pats {
        let re = ere(p);
        let bound = |n: usize| 2 * re.program_len() as u64 * (n as u64 + 2);
        let mut last = 0;
        for n in [1000usize, 2000, 4000] {
            let h = "a".repeat(n);
            let _ = re.find(h.as_bytes());
            let s = re.last_steps();
            assert!(s <= bound(n), "{p}: {s} steps for {n}");
            if last > 0 {
                assert!(s * 100 <= last * 205, "{p}: {last} -> {s} not linear");
            }
            last = s;
            let _ = re.is_match(h.as_bytes());
            assert!(re.last_steps() <= bound(n));
        }
    }
}

#[test]
fn prefilter_skips() {
    let re = ere("needle");
    let mut h = vec![b'x'; 100_000];
    h.extend_from_slice(b"needle");
    assert_eq!(re.find(&h), Some(100_000..100_006));
    assert!(re.last_steps() < 100, "{}", re.last_steps());
    let re = ere("^x");
    assert_eq!(re.find(b"yxxxxxxxxx"), None);
    assert!(re.last_steps() < 10);
}

// ---- Differential test against an obviously correct backtracking matcher ----

#[derive(Clone, Debug)]
enum O {
    Empty,
    Lit(u32),
    Any,
    Class(usize),
    Start,
    End,
    WordB,
    NotWordB,
    Group(Box<O>, usize),
    Cat(Vec<O>),
    Alt(Vec<O>),
    Rep(Box<O>, u32, Option<u32>),
}

const CLASSES: &[&str] = &["[ab]", "[^a]", "[a-b]", "\\w", "[[:alpha:]]", "\\s", "[^ ]"];

fn class_has(k: usize, u: u32) -> bool {
    let c = char::from_u32(u);
    match k {
        0 => u == 'a' as u32 || u == 'b' as u32,
        1 => u != 'a' as u32,
        2 => u == 'a' as u32 || u == 'b' as u32,
        3 => c.is_some_and(|c| c.is_alphanumeric() || c == '_'),
        4 => c.is_some_and(|c| c.is_alphabetic()),
        5 => c.is_some_and(|c| c.is_ascii_whitespace() || c.is_whitespace()),
        6 => u != ' ' as u32,
        _ => unreachable!(),
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

const LITS: &[u32] = &[
    'a' as u32,
    'b' as u32,
    'é' as u32,
    utf8::INVALID + 0xFF,
    ' ' as u32,
];

fn gen_atom(r: &mut Rng, depth: u32, groups: &mut usize) -> O {
    match r.below(if depth > 2 { 4 } else { 6 }) {
        0 | 1 => O::Lit(LITS[r.below(LITS.len() as u64) as usize]),
        2 => O::Any,
        3 => O::Class(r.below(CLASSES.len() as u64) as usize),
        _ => {
            *groups += 1;
            let g = *groups;
            O::Group(Box::new(gen_alt(r, depth + 1, groups)), g)
        }
    }
}

fn gen_item(r: &mut Rng, depth: u32, groups: &mut usize) -> O {
    match r.below(12) {
        0 => [O::Start, O::End, O::WordB, O::NotWordB][r.below(4) as usize].clone(),
        1..=4 => {
            let a = gen_atom(r, depth, groups);
            let (min, max) = match r.below(6) {
                0 => (0, None),
                1 => (1, None),
                2 => (0, Some(1)),
                3 => {
                    let m = r.below(3) as u32;
                    (m, Some(m + r.below(3) as u32))
                }
                4 => (r.below(3) as u32, None),
                _ => {
                    let m = r.below(3) as u32;
                    (m, Some(m))
                }
            };
            O::Rep(Box::new(a), min, max)
        }
        _ => gen_atom(r, depth, groups),
    }
}

fn gen_alt(r: &mut Rng, depth: u32, groups: &mut usize) -> O {
    let n = if depth > 2 {
        1
    } else {
        1 + r.below(3) as usize
    };
    let mut alts = Vec::new();
    for _ in 0..n {
        let k = r.below(4) as usize;
        let items: Vec<O> = (0..k).map(|_| gen_item(r, depth, groups)).collect();
        alts.push(if items.is_empty() {
            O::Empty
        } else {
            O::Cat(items)
        });
    }
    if alts.len() == 1 {
        alts.pop().unwrap()
    } else {
        O::Alt(alts)
    }
}

fn print(o: &O, out: &mut Vec<u8>) {
    match o {
        O::Empty => {}
        O::Lit(u) => utf8::push(out, *u),
        O::Any => out.push(b'.'),
        O::Class(k) => out.extend_from_slice(CLASSES[*k].as_bytes()),
        O::Start => out.push(b'^'),
        O::End => out.push(b'$'),
        O::WordB => out.extend_from_slice(b"\\b"),
        O::NotWordB => out.extend_from_slice(b"\\B"),
        O::Group(x, _) => {
            out.push(b'(');
            print(x, out);
            out.push(b')');
        }
        O::Cat(v) => v.iter().for_each(|x| print(x, out)),
        O::Alt(v) => {
            for (i, x) in v.iter().enumerate() {
                if i > 0 {
                    out.push(b'|');
                }
                print(x, out);
            }
        }
        O::Rep(x, min, max) => {
            print(x, out);
            let q = match (min, max) {
                (0, None) => String::from("*"),
                (1, None) => String::from("+"),
                (0, Some(1)) => String::from("?"),
                (m, None) => format!("{{{m},}}"),
                (m, Some(n)) if m == n => format!("{{{m}}}"),
                (m, Some(n)) => format!("{{{m},{n}}}"),
            };
            out.extend_from_slice(q.as_bytes());
        }
    }
}

std::thread_local! {
    static BUDGET: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

type Caps = Vec<Option<(usize, usize)>>;
type K<'a> = &'a mut dyn FnMut(usize, &mut Caps) -> bool;

fn is_word_unit(u: u32) -> bool {
    u != utf8::NONE && char::from_u32(u).is_some_and(|c| c.is_alphanumeric() || c == '_')
}

/// Enumerates every way `o` matches at `pos`, in backtracking priority order; `k` returns
/// true to stop.
fn m(o: &O, h: &[u8], pos: usize, caps: &mut Caps, k: K) -> bool {
    // Some generated patterns have exponentially many paths: give up on those.
    if BUDGET.with(|b| {
        let v = b.get();
        b.set(v.saturating_sub(1));
        v == 0
    }) {
        return true;
    }
    let here = || {
        if pos < h.len() {
            utf8::decode(h, pos)
        } else {
            (utf8::NONE, 0)
        }
    };
    match o {
        O::Empty => k(pos, caps),
        O::Lit(u) => {
            let (c, n) = here();
            c == *u && k(pos + n, caps)
        }
        O::Any => {
            let (c, n) = here();
            c != utf8::NONE && c != '\n' as u32 && k(pos + n, caps)
        }
        O::Class(j) => {
            let (c, n) = here();
            c != utf8::NONE && class_has(*j, c) && k(pos + n, caps)
        }
        O::Start => pos == 0 && k(pos, caps),
        O::End => pos == h.len() && k(pos, caps),
        O::WordB | O::NotWordB => {
            let a = is_word_unit(utf8::before(h, pos));
            let b = is_word_unit(here().0);
            ((a != b) == matches!(o, O::WordB)) && k(pos, caps)
        }
        O::Group(x, g) => {
            let g = *g;
            m(x, h, pos, caps, &mut |p, c: &mut Caps| {
                let save = c[g];
                c[g] = Some((pos, p));
                let r = k(p, c);
                c[g] = save;
                r
            })
        }
        O::Cat(v) => cat(v, h, pos, caps, k),
        O::Alt(v) => v.iter().any(|x| m(x, h, pos, caps, &mut *k)),
        O::Rep(x, min, max) => rep(x, 0, *min, *max, h, pos, caps, k),
    }
}

fn cat(v: &[O], h: &[u8], pos: usize, caps: &mut Caps, k: K) -> bool {
    match v.split_first() {
        None => k(pos, caps),
        Some((x, rest)) => m(x, h, pos, caps, &mut |p, c: &mut Caps| {
            cat(rest, h, p, c, &mut *k)
        }),
    }
}

#[allow(clippy::too_many_arguments)]
fn rep(
    x: &O,
    i: u32,
    min: u32,
    max: Option<u32>,
    h: &[u8],
    pos: usize,
    caps: &mut Caps,
    k: K,
) -> bool {
    if i < min {
        return m(x, h, pos, caps, &mut |p, c: &mut Caps| {
            rep(x, i + 1, min, max, h, p, c, &mut *k)
        });
    }
    if max == Some(i) {
        return k(pos, caps);
    }
    let unbounded = max.is_none();
    if m(x, h, pos, caps, &mut |p, c: &mut Caps| {
        // A `*` iteration that matched nothing ends the loop (fails this path).
        !(unbounded && p == pos) && rep(x, i + 1, min, max, h, p, c, &mut *k)
    }) {
        return true;
    }
    k(pos, caps)
}

/// `None` inside: the oracle gave up.
fn oracle(o: &O, groups: usize, h: &[u8], start: usize) -> Option<Option<Caps>> {
    BUDGET.with(|b| b.set(200_000));
    let r = oracle_run(o, groups, h, start);
    BUDGET.with(|b| b.get() > 0).then_some(r)
}

fn oracle_run(o: &O, groups: usize, h: &[u8], start: usize) -> Option<Caps> {
    let mut s = start;
    loop {
        let mut all: Vec<(usize, Caps)> = Vec::new();
        let mut caps: Caps = vec![None; groups + 1];
        m(o, h, s, &mut caps, &mut |p, c: &mut Caps| {
            all.push((p, c.clone()));
            false
        });
        if let Some(best) = all.iter().map(|a| a.0).max() {
            let (end, mut c) = all.into_iter().find(|a| a.0 == best).unwrap();
            c[0] = Some((s, end));
            return Some(c);
        }
        if s >= h.len() {
            return None;
        }
        s += utf8::decode(h, s).1;
    }
}

fn nullable(o: &O) -> bool {
    match o {
        O::Lit(_) | O::Any | O::Class(_) => false,
        O::Empty | O::Start | O::End | O::WordB | O::NotWordB => true,
        O::Group(x, _) => nullable(x),
        O::Cat(v) => v.iter().all(nullable),
        O::Alt(v) => v.iter().any(nullable),
        O::Rep(x, min, _) => *min == 0 || nullable(x),
    }
}

/// A `*`-like loop over a body that can match empty: there the VM's captures may differ
/// from a backtracker's (the match itself may not).
fn nullable_loop(o: &O) -> bool {
    match o {
        O::Group(x, _) => nullable_loop(x),
        O::Cat(v) | O::Alt(v) => v.iter().any(nullable_loop),
        O::Rep(x, _, max) => (max.is_none() && nullable(x)) || nullable_loop(x),
        _ => false,
    }
}

#[test]
fn differential_against_backtracking() {
    let mut r = Rng(0x9E37_79B9_7F4A_7C15);
    let mut checked = 0;
    let mut with_caps = 0;
    let mut skipped = 0;
    for _ in 0..10_000 {
        let mut groups = 0;
        let o = gen_alt(&mut r, 0, &mut groups);
        let mut pat = Vec::new();
        print(&o, &mut pat);
        let re = match Regex::with_options(&pat, Options::default()) {
            Ok(re) => re,
            Err(e) => panic!("{:?}: {e}", String::from_utf8_lossy(&pat)),
        };
        assert_eq!(re.groups(), groups);
        let caps_ok = !nullable_loop(&o);
        for _ in 0..12 {
            let n = r.below(9) as usize;
            let mut h = Vec::new();
            for _ in 0..n {
                utf8::push(&mut h, LITS[r.below(LITS.len() as u64) as usize]);
            }
            let start = if h.is_empty() || r.below(3) > 0 {
                0
            } else {
                let mut s = r.below(h.len() as u64 + 1) as usize;
                while s < h.len() && h[s] & 0xC0 == 0x80 {
                    s += 1;
                }
                s
            };
            let (Some(want), Some(want0)) =
                (oracle(&o, groups, &h, start), oracle(&o, groups, &h, 0))
            else {
                skipped += 1;
                continue;
            };
            let mut c = Captures::new(groups);
            let got = re.captures_at(&h, start, &mut c);
            let ctx = || {
                format!(
                    "pattern {:?} haystack {:?} start {start}",
                    String::from_utf8_lossy(&pat),
                    h
                )
            };
            assert_eq!(got, want.is_some(), "{}", ctx());
            assert!(re.last_steps() <= 2 * re.program_len() as u64 * (h.len() as u64 + 2));
            assert_eq!(re.is_match(&h[..]), want0.is_some(), "{}", ctx());
            let Some(w) = want else { continue };
            assert_eq!(c.get(0), w[0].map(|(s, e)| s..e), "{}", ctx());
            assert_eq!(re.find_at(&h, start), w[0].map(|(s, e)| s..e), "{}", ctx());
            if caps_ok {
                for (g, wg) in w.iter().enumerate().skip(1) {
                    assert_eq!(c.get(g), wg.map(|(s, e)| s..e), "group {g}: {}", ctx());
                }
                with_caps += 1;
            }
            checked += 1;
        }
    }
    assert!(
        checked > 5000 && with_caps > 3000 && skipped < checked / 50,
        "{checked} {with_caps} {skipped}"
    );
    std::eprintln!(
        "differential: {checked} cases, {with_caps} with groups compared, {skipped} skipped"
    );
}
