//! Hostile input: a deterministic generator of malformed markup and targeted pathological
//! pages. Nothing may panic; output, memory and work stay within their budgets. Work is
//! asserted on a counter ([`vibe_html::Stats::steps`]), never on wall time.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use vibe_html::{Extractor, Kind, Mode, Options, Page};

// ---- per-thread allocation accounting -----------------------------------------------------

struct Counting;

thread_local! {
    static LIVE: Cell<usize> = const { Cell::new(0) };
    static PEAK: Cell<usize> = const { Cell::new(0) };
}

fn note(delta: isize) {
    let _ = LIVE.try_with(|l| {
        let v = (l.get() as isize + delta).max(0) as usize;
        l.set(v);
        let _ = PEAK.try_with(|p| p.set(p.get().max(v)));
    });
}

// SAFETY: forwards to the system allocator unchanged; only counts.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        note(l.size() as isize);
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        note(-(l.size() as isize));
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        note(n as isize - l.size() as isize);
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(p, l, n) }
    }
}

#[global_allocator]
static A: Counting = Counting;

/// Peak bytes allocated by this thread while `f` runs (above what was live before).
fn peak<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let base = LIVE.with(|l| l.get());
    PEAK.with(|p| p.set(base));
    let r = f();
    (r, PEAK.with(|p| p.get()) - base)
}

// ---- the generator ------------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

const NAMES: &[&str] = &[
    "p",
    "div",
    "a",
    "b",
    "i",
    "span",
    "li",
    "ul",
    "ol",
    "table",
    "tr",
    "td",
    "th",
    "pre",
    "code",
    "h1",
    "h3",
    "br",
    "hr",
    "img",
    "script",
    "style",
    "title",
    "svg",
    "math",
    "main",
    "article",
    "nav",
    "aside",
    "form",
    "blockquote",
    "dl",
    "dt",
    "dd",
    "select",
    "option",
    "textarea",
    "plaintext",
    "xmp",
    "head",
    "body",
    "html",
    "base",
    "meta",
    "template",
    "x-y",
    "caption",
    "tbody",
    "noscript",
    "iframe",
    "dialog",
];

const BITS: &[&str] = &[
    "<",
    ">",
    "</",
    "<!",
    "<!--",
    "-->",
    "--!>",
    "<?",
    "&",
    "&amp",
    "&amp;",
    "&#",
    "&#x",
    "&#x1F600;",
    "&#99999999;",
    "&notin",
    "&copy",
    "=",
    "\"",
    "'",
    "/",
    " ",
    "\n",
    "\r\n",
    "\t",
    "é",
    "€",
    "😀",
    "\u{0}",
    "\u{1b}[31m",
    "\u{202e}",
    "]]>",
    "<![CDATA[",
    "text ",
    "hidden",
    "aria-hidden=true",
    "style=display:none",
    "href=",
    "alt=",
];

fn generate(rng: &mut Rng, len: usize) -> Vec<u8> {
    let mut s = String::new();
    while s.len() < len {
        match rng.below(10) {
            0..=3 => {
                let n = NAMES[rng.below(NAMES.len())];
                let end = rng.below(3) == 0;
                s.push('<');
                if end {
                    s.push('/');
                }
                s.push_str(n);
                for _ in 0..rng.below(4) {
                    s.push(' ');
                    s.push_str(
                        [
                            "href", "alt", "class", "hidden", "start", "role", "style", "x",
                        ][rng.below(8)],
                    );
                    match rng.below(4) {
                        0 => {}
                        1 => s.push_str("=v"),
                        2 => s.push_str("=\"q u>o&amp;\""),
                        _ => s.push_str("='http://h.test/p?a=1&b'"),
                    }
                }
                if rng.below(5) > 0 {
                    s.push('>');
                }
            }
            4..=6 => s.push_str(BITS[rng.below(BITS.len())]),
            _ => {
                for _ in 0..rng.below(12) {
                    s.push(char::from(b'a' + rng.below(26) as u8));
                }
                s.push(' ');
            }
        }
    }
    s.into_bytes()
}

fn run(doc: &[u8], piece: usize, o: Options) -> Page {
    let mut x = Extractor::new(Kind::Html, o, None);
    for c in doc.chunks(piece.max(1)) {
        x.push(c);
    }
    x.finish()
}

fn opts(max: usize) -> Options {
    Options {
        max,
        base: vibe_html::url::request("http://h.test/dir/").ok(),
        ..Options::default()
    }
}

fn check_bounds(doc: &[u8], p: &Page, max: usize) {
    let bytes = doc.len() as u64;
    assert!(p.text.chars().count() <= max);
    assert!(
        p.total as u64 <= 8 * bytes + 100,
        "total {} for {bytes} bytes",
        p.total
    );
    assert!(
        p.stats.steps <= 40 * bytes + 100,
        "steps {} for {bytes} bytes",
        p.stats.steps
    );
    assert!(p.stats.deepest <= vibe_html::extract::MAX_DEPTH);
    assert!(p.links.len() <= vibe_html::extract::MAX_LINKS);
    assert!(
        p.title
            .as_ref()
            .is_none_or(|t| t.chars().count() <= vibe_html::extract::MAX_TITLE)
    );
    assert!(
        !p.text
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
    );
}

#[test]
fn generated_soup_never_panics_and_ignores_cuts() {
    for seed in 1..=300u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let len = 3000 + rng.below(6000);
        let doc = generate(&mut rng, len);
        let whole = run(&doc, doc.len(), opts(usize::MAX));
        check_bounds(&doc, &whole, usize::MAX);
        let piece = 1 + rng.below(700);
        let cut = run(&doc, piece, opts(usize::MAX));
        assert_eq!(cut, whole, "seed {seed}: pieces of {piece} differ");
        // A window of the same rendering is a slice of it.
        let off = rng.below(whole.total.max(1));
        let w = run(
            &doc,
            piece,
            Options {
                offset: off,
                max: 500,
                ..opts(500)
            },
        );
        let expect: String = whole.text.chars().skip(off).take(500).collect();
        assert_eq!(w.text, expect, "seed {seed}");
        assert_eq!(w.total, whole.total);
        // The other mode, and the source view, do not panic either.
        let a = run(
            &doc,
            piece,
            Options {
                mode: Mode::All,
                ..opts(2000)
            },
        );
        check_bounds(&doc, &a, 2000);
    }
}

#[test]
fn random_bytes_never_panic() {
    let mut rng = Rng(0x1234_5678_9abc_def1);
    for _ in 0..200 {
        let n = rng.below(5000);
        let doc: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
        for kind in [Kind::Html, Kind::Text, Kind::Source] {
            let mut x = Extractor::new(
                kind,
                opts(1000),
                ["utf-16", "utf-8", "latin1", "x"][rng.below(4)].into(),
            );
            for c in doc.chunks(1 + rng.below(50)) {
                x.push(c);
            }
            let p = x.finish();
            assert!(p.text.chars().count() <= 1000);
        }
    }
}

/// Steps and peak memory for a page made of `unit` repeated `n` times, fed in 4 KiB pieces
/// with a 50,000-character window.
fn cost(unit: &str, n: usize) -> (u64, usize, Page) {
    let doc = unit.repeat(n).into_bytes();
    let (p, mem) = peak(|| run(&doc, 4096, opts(50_000)));
    check_bounds(&doc, &p, 50_000);
    (p.stats.steps, mem, p)
}

#[test]
fn pathological_pages_stay_linear_and_bounded() {
    let cases: &[(&str, &str)] = &[
        ("nested anchors", "<a href=x>"),
        ("unclosed divs", "<div>"),
        ("unclosed spans", "<span>x"),
        ("stray end tags", "</b>"),
        (
            "stray end of open b behind a cell",
            "<b><td><span><span><span><span></b>",
        ),
        ("formatting soup", "<b><i><u><s>"),
        ("list items", "<ul><li>"),
        ("tables", "<table><tr><td>"),
        ("headings", "<h1><h2>"),
        ("quotes", "<blockquote>x<br>"),
        ("paragraph closers", "<p><div>"),
        ("svg breakouts", "<svg><p>"),
        ("comments unclosed", "<!-- -- -!"),
        ("references", "&amp&#x41&notit;&"),
        ("attributes", "<x a=1 b c='d' e=\"f\" g>"),
        ("links", "<a href=/l>t</a>"),
        ("pre", "<pre>\n  x\n"),
        ("end of li", "<ol><li>y</li></ol></li>"),
    ];
    for (what, unit) in cases {
        let (s1, m1, _) = cost(unit, 20_000);
        let (s2, m2, p2) = cost(unit, 40_000);
        // Twice the input: about twice the work (linear), not four times.
        assert!(s2 <= s1 * 2 + s1 / 5 + 1000, "{what}: steps {s1} -> {s2}");
        // Memory does not grow with the input beyond the window and the fixed tables.
        assert!(
            m2 <= 3 << 20,
            "{what}: peak {m2} bytes ({m1} at half the size)"
        );
        assert!(p2.text.chars().count() <= 50_000, "{what}");
    }
}

/// The review's amplifiers: deep quotes and lists around `<pre>` lines (each 2-byte line got
/// a 26-character prefix: 13x), and lists numbered from a huge negative `start`.
#[test]
fn rendering_stays_within_a_few_times_the_input() {
    let mut doc = String::from("<main>");
    doc.push_str(&"<blockquote>".repeat(4));
    doc.push_str(&"<ul><li>".repeat(9));
    doc.push_str("<pre>");
    doc.push_str(&"\nx".repeat(1 << 20));
    let p = run(doc.as_bytes(), 4096, opts(usize::MAX));
    let r = p.total as f64 / doc.len() as f64;
    assert!(r <= 8.0, "pre: {r:.1}x");
    let mut doc = String::from("<main>");
    doc.push_str(&"<blockquote>".repeat(4));
    doc.push_str(&"<ol start=-999999>".repeat(8));
    doc.push_str(&"<li>x".repeat(1 << 19));
    let p = run(doc.as_bytes(), 4096, opts(usize::MAX));
    let r = p.total as f64 / doc.len() as f64;
    assert!(r <= 4.0, "ol: {r:.1}x");
    assert!(p.text.starts_with("> > > -999. x\n"), "{:?}", &p.text[..40]);
}

#[test]
fn every_limit() {
    use vibe_html::extract::{MAX_DEPTH, MAX_LINKS, MAX_TITLE};
    // Nesting beyond the stack: flattened, said in the notes, text kept.
    let doc = format!(
        "{}deep text{}",
        "<div><span>".repeat(MAX_DEPTH),
        "</span></div>".repeat(MAX_DEPTH)
    );
    let p = run(doc.as_bytes(), 4096, opts(usize::MAX));
    assert_eq!(p.stats.deepest, MAX_DEPTH);
    assert_eq!(p.text, "deep text");
    assert!(
        p.notes.iter().any(|n| n.contains("flattened")),
        "{:?}",
        p.notes
    );
    // Links beyond the table: text kept, not numbered, said in the notes.
    let doc: String = (0..MAX_LINKS + 50)
        .map(|i| format!("<a href=/p{i}>l{i}</a> "))
        .collect();
    let p = run(doc.as_bytes(), 4096, opts(usize::MAX));
    assert_eq!(p.links.len(), MAX_LINKS);
    assert!(p.text.contains("l999 [1000]") && p.text.contains("l1000 l1001"));
    assert!(p.notes.iter().any(|n| n.contains("first 1000 links")));
    // A link URL longer than its limit is not numbered; a cut attribute value is not a URL.
    let long = "x".repeat(3000);
    let p = run(
        format!("<a href=/{long}>long</a>").as_bytes(),
        4096,
        opts(usize::MAX),
    );
    assert_eq!((p.text.as_str(), p.links.len()), ("long", 0));
    // Title capped.
    let p = run(
        format!("<title>{}</title>", "t".repeat(5000)).as_bytes(),
        4096,
        opts(usize::MAX),
    );
    assert_eq!(p.title.unwrap().chars().count(), MAX_TITLE);
    // A huge attribute is consumed without being kept whole.
    let doc = format!("<p title=\"{}\">after", "v".repeat(1 << 20));
    let (p, mem) = peak(|| run(doc.as_bytes(), 4096, opts(usize::MAX)));
    assert_eq!(p.text, "after");
    assert!(mem < 1 << 20, "{mem}");
}
