//! Readable text from HTML: a tag-stack walk over the tokens, rendered to plain text.
//!
//! **The walk.** Not a WHATWG tree builder, but the rules that matter for text: `html`,
//! `head` and `body` tags are ignored (their contents flow); `p` is closed by a block that
//! starts inside it, `li` by the next `li` of its list, `dt`/`dd`, `tr`, `td`/`th`,
//! `tbody`/`thead`/`tfoot` and `option` by their siblings, a heading by a heading, an `a` by
//! an `a`; an end tag closes the nearest open element of its name, implicitly closing what is
//! above it, unless a scope boundary (a table cell, a table...) or, for inline elements, a
//! block comes first; a stray end tag is ignored (`</p>` alone still breaks the line, `</br>`
//! is a `<br>`); HTML elements break out of `svg`/`math`. Searches look at most
//! [`MAX_SEARCH`] elements down the stack, the stack holds at most [`MAX_DEPTH`] (deeper
//! elements are flattened: their text stays, their structure goes), and a per-name count
//! rejects end tags of elements that are not open without any search: the work stays linear
//! in the input whatever the tag soup ([`Stats::steps`] counts it).
//!
//! **Dropped**: `script`, `style`, `noscript`, `template`, `svg`, `iframe`, `object`,
//! `canvas`, `audio`, `video`, `select`, `button`, `textarea`, `datalist`, `noembed`,
//! `noframes`, `frameset`, `map`, a `dialog` without `open`, the head's contents (but the
//! first `title` and `base href` are read), and every element with `hidden`,
//! `aria-hidden="true"` or an inline style with `display:none` or `visibility:hidden`.
//!
//! **Rendering**: whitespace collapsed as browsers do (outside `pre`); blocks on their own
//! lines, paragraphs, headings (`# `..`###### `), `pre`/`xmp`/`listing` blocks fenced with
//! `` ``` `` and kept verbatim, inline `code`/`kbd`/`samp`/`tt` in backticks, lists (`- `, or
//! `1. ` honouring `start`, nested lists indented two spaces a level, at most
//! [`MAX_INDENT`] levels), definition lists, `blockquote` as `> ` (at most [`MAX_QUOTE`]
//! levels; quote marks, indentation and marker together at most [`MAX_PREFIX`] characters,
//! so the rendering stays within a few times the input), table rows one per line with cells separated by ` | `, `hr` as `---`, `br`,
//! images as their `alt` text. Links: `text [n]`, numbered in order of appearance (one number
//! per distinct URL), their absolute URLs listed apart ([`Page::links`]) — inline URLs would
//! double the size of a link-heavy page and bury the text; numbers keep both readable and let
//! a reader (or a model) pick a link. Only `http(s)` links that have visible text are
//! numbered, at most [`MAX_LINKS`] (URLs up to [`MAX_LINK_URL`] bytes, [`MAX_LINK_BYTES`] in
//! all). Control characters, soft hyphens, zero-width and bidirectional-override characters
//! are removed (a terminal shows the text as it is).
//!
//! **Main content** ([`Mode::Main`]): the page is rendered twice in the same pass, whole and
//! "main" (only what is inside `main`, `article` or `role="main"`, without `nav`, `aside`,
//! `footer` and `role` navigation/complementary/contentinfo anywhere, nor forms inside the main
//! region). The main rendering is used when a main region exists and it holds at least
//! [`MIN_MAIN`] characters or a third of the whole page; otherwise the whole page.
//!
//! **Paging**: the rendering is counted in characters; [`Options::offset`] and
//! [`Options::max`] select the window kept ([`Page::next`] is where the next one starts).

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::encoding::{self, Choice, Decoder, PRESCAN};
use crate::tokenizer::{Sink, Tag, Tokenizer};
use crate::url::{self, Url};

pub const MAX_DEPTH: usize = 256;
pub const MAX_SEARCH: usize = 64;
pub const MAX_LINKS: usize = 1000;
pub const MAX_LINK_URL: usize = 2048;
pub const MAX_LINK_BYTES: usize = 256 * 1024;
pub const MAX_TITLE: usize = 512;
pub const MAX_INDENT: usize = 8;
pub const MAX_QUOTE: u8 = 4;
/// The longest line prefix (quote marks, indentation, list marker), in characters.
pub const MAX_PREFIX: usize = 12;
pub const MIN_MAIN: usize = 200;
/// Nested tables whose cell counts are tracked.
const MAX_TABLES: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The main content when the page has one (see the module docs), else the whole page.
    Main,
    /// The whole page.
    All,
}

/// What the input is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// HTML, rendered to text.
    Html,
    /// Text shown as it is (decoded, control characters removed): `text/plain`, JSON, XML.
    Text,
    /// HTML source shown as text (encoding found as for HTML, nothing interpreted).
    Source,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub mode: Mode,
    /// First character of the rendering kept.
    pub offset: usize,
    /// Characters kept from `offset`.
    pub max: usize,
    /// The document's URL (links are resolved against it, or against its `<base href>`).
    pub base: Option<Url>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            mode: Mode::Main,
            offset: 0,
            max: usize::MAX,
            base: None,
        }
    }
}

/// Work done, for tests that bound it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Stack elements visited by searches and pops, plus tags handled.
    pub steps: u64,
    pub deepest: usize,
    /// Characters decoded.
    pub chars: u64,
}

/// The result.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Page {
    pub title: Option<String>,
    /// The window of the rendering.
    pub text: String,
    /// The links numbered in the window: `(number, absolute URL)`, by number.
    pub links: Vec<(u32, String)>,
    pub offset: usize,
    /// Characters in the whole rendering.
    pub total: usize,
    /// Where the next window starts, if the rendering goes on.
    pub next: Option<usize>,
    /// The main-content rendering was used.
    pub main: bool,
    pub charset: &'static str,
    /// Things the reader should know (unsupported charset, links not numbered, flattened
    /// nesting).
    pub notes: Vec<String>,
    pub stats: Stats,
}

// ---- the text window ------------------------------------------------------------------------

struct Window {
    offset: usize,
    max: usize,
    total: usize,
    buf: String,
}

impl Window {
    fn new(offset: usize, max: usize) -> Window {
        Window {
            offset,
            max,
            total: 0,
            buf: String::new(),
        }
    }

    fn here(&self) -> bool {
        self.total >= self.offset && self.total - self.offset < self.max
    }

    fn push(&mut self, c: char) {
        if self.here() {
            self.buf.push(c);
        }
        self.total += 1;
    }

    fn push_str(&mut self, s: &str) {
        for c in s.chars() {
            self.push(c);
        }
    }
}

/// Removed from text: controls (but tab and line feed), soft hyphen, zero-width and
/// bidirectional formatting characters, byte-order marks.
fn kept(c: char) -> bool {
    let u = c as u32;
    !((c.is_control() && c != '\t' && c != '\n')
        || u == 0xAD
        || (0x200B..=0x200F).contains(&u)
        || (0x202A..=0x202E).contains(&u)
        || (0x2060..=0x2069).contains(&u)
        || u == 0xFEFF)
}

// ---- links ------------------------------------------------------------------------------------

#[derive(Default)]
struct Links {
    map: BTreeMap<String, u32>,
    bytes: usize,
    full: bool,
}

impl Links {
    fn add(&mut self, url: &str) -> Option<u32> {
        if let Some(&n) = self.map.get(url) {
            return Some(n);
        }
        if url.len() > MAX_LINK_URL
            || self.map.len() >= MAX_LINKS
            || self.bytes + url.len() > MAX_LINK_BYTES
        {
            self.full = true;
            return None;
        }
        let n = self.map.len() as u32 + 1;
        self.bytes += url.len();
        self.map.insert(String::from(url), n);
        Some(n)
    }
}

// ---- elements ----------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum K {
    Inline,
    Block1,
    Block2,
    P,
    H(u8),
    List(bool),
    Li,
    Dl,
    Dt,
    Dd,
    Pre,
    Code,
    Quote,
    Table,
    Section,
    Tr,
    Cell,
    Caption,
    A,
    Br,
    Hr,
    Img,
    /// Other void elements (no content, nothing shown).
    Void,
    /// `html`, `head`, `body`: ignored.
    Ignored,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Region {
    None,
    Main,
    /// Left out of the main content (nav, aside, footer).
    Skip,
    /// Left out of the main content inside a main region (forms).
    SkipInMain,
}

// Entry flags.
const SPECIAL: u16 = 1;
const BOUNDARY: u16 = 2;
const DROP: u16 = 4;
const CLOSES_P: u16 = 8;
const FOREIGN: u16 = 16;
// Counters an entry incremented (undone when it is popped).
const C_SUPPRESS: u16 = 32;
const C_MAIN: u16 = 64;
const C_SKIP: u16 = 128;
const C_FOREIGN: u16 = 256;
const C_TITLE: u16 = 512;

const TO_ALL: u8 = 1;
const TO_MAIN: u8 = 2;

struct El {
    k: K,
    f: u16,
    region: Region,
}

fn classify(name: &str) -> El {
    let el = |k, f| El {
        k,
        f,
        region: Region::None,
    };
    let sp = SPECIAL;
    let cp = SPECIAL | CLOSES_P;
    match name {
        "p" => el(K::P, cp),
        "div" | "section" | "header" | "hgroup" | "summary" | "figcaption" | "center"
        | "search" | "menu" | "dir" | "legend" => el(K::Block1, cp),
        "main" | "article" => El {
            k: K::Block1,
            f: cp,
            region: Region::Main,
        },
        "nav" | "aside" | "footer" => El {
            k: K::Block1,
            f: cp,
            region: Region::Skip,
        },
        "form" => El {
            k: K::Block1,
            f: cp,
            region: Region::SkipInMain,
        },
        "address" | "figure" | "details" | "fieldset" => el(K::Block2, cp),
        "h1" => el(K::H(1), cp),
        "h2" => el(K::H(2), cp),
        "h3" => el(K::H(3), cp),
        "h4" => el(K::H(4), cp),
        "h5" => el(K::H(5), cp),
        "h6" => el(K::H(6), cp),
        "ul" => el(K::List(false), cp),
        "ol" => el(K::List(true), cp),
        "li" => el(K::Li, cp),
        "dl" => el(K::Dl, cp),
        "dt" => el(K::Dt, cp),
        "dd" => el(K::Dd, cp),
        "pre" | "xmp" | "listing" | "plaintext" => el(K::Pre, cp),
        "blockquote" => el(K::Quote, cp),
        "table" => el(K::Table, cp | BOUNDARY),
        "tbody" | "thead" | "tfoot" => el(K::Section, sp),
        "tr" => el(K::Tr, sp),
        "td" | "th" => el(K::Cell, sp | BOUNDARY),
        "caption" => el(K::Caption, sp | BOUNDARY),
        "a" => el(K::A, 0),
        "code" | "kbd" | "samp" | "tt" => el(K::Code, 0),
        "br" => el(K::Br, sp),
        "hr" => el(K::Hr, cp),
        "img" => el(K::Img, sp),
        "area" | "base" | "basefont" | "bgsound" | "col" | "embed" | "input" | "keygen"
        | "link" | "meta" | "param" | "source" | "track" | "wbr" | "image" => el(K::Void, sp),
        "html" | "head" | "body" => el(K::Ignored, sp),
        "script" | "style" | "noscript" | "template" | "iframe" | "object" | "select"
        | "button" | "textarea" | "noembed" | "noframes" | "frameset" | "title" | "applet"
        | "marquee" => el(
            K::Inline,
            sp | DROP
                | if matches!(name, "template" | "object" | "applet" | "marquee") {
                    BOUNDARY
                } else {
                    0
                },
        ),
        "canvas" | "audio" | "video" | "datalist" | "map" | "dialog" => el(K::Inline, DROP),
        "svg" => el(K::Inline, DROP | FOREIGN | BOUNDARY),
        "math" => el(K::Inline, FOREIGN | BOUNDARY),
        "option" | "optgroup" => el(K::Inline, DROP),
        _ => el(K::Inline, 0),
    }
}

/// HTML elements that end foreign (`svg`, `math`) content.
fn breaks_out(name: &str) -> bool {
    matches!(
        name,
        "b" | "big"
            | "blockquote"
            | "body"
            | "br"
            | "center"
            | "code"
            | "dd"
            | "div"
            | "dl"
            | "dt"
            | "em"
            | "embed"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "head"
            | "hr"
            | "i"
            | "img"
            | "li"
            | "listing"
            | "menu"
            | "meta"
            | "nobr"
            | "ol"
            | "p"
            | "pre"
            | "ruby"
            | "s"
            | "small"
            | "span"
            | "strong"
            | "strike"
            | "sub"
            | "sup"
            | "table"
            | "tt"
            | "u"
            | "ul"
            | "var"
    )
}

fn fnv(s: &str) -> u32 {
    let mut h: u32 = 0x811C_9DC5;
    for b in s.bytes() {
        h = (h ^ b as u32).wrapping_mul(0x0100_0193);
    }
    h
}

fn hidden(t: &Tag) -> bool {
    if t.attr("hidden").is_some() {
        return true;
    }
    if t.value("aria-hidden")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
    {
        return true;
    }
    if let Some(s) = t.value("style") {
        let compact: String = s
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        return compact.contains("display:none") || compact.contains("visibility:hidden");
    }
    false
}

// ---- rendering ----------------------------------------------------------------------------------

struct Render {
    w: Window,
    started: bool,
    /// Line breaks wanted before the next character (1 = new line, 2 = blank line).
    brk: u8,
    /// Line breaks at the end of the output so far.
    nl: u8,
    space: bool,
    line_start: bool,
    heading: u8,
    marker: Option<String>,
    quote: u8,
    quote_over: u32,
    /// Open lists: ordered, items so far.
    lists: Vec<(bool, u32)>,
    lists_over: u32,
    dd: u32,
    pre: u32,
    fence: bool,
    skip_lf: bool,
    cells: Vec<u32>,
    tables_over: u32,
    in_cell: u32,
    links: Links,
    /// The open link: its URL and the character count when it started.
    link: Option<(Option<String>, usize)>,
    /// Link numbers whose marker is in the window.
    shown: Vec<u32>,
}

impl Render {
    fn new(offset: usize, max: usize) -> Render {
        Render {
            w: Window::new(offset, max),
            started: false,
            brk: 0,
            nl: 0,
            space: false,
            line_start: true,
            heading: 0,
            marker: None,
            quote: 0,
            quote_over: 0,
            lists: Vec::new(),
            lists_over: 0,
            dd: 0,
            pre: 0,
            fence: false,
            skip_lf: false,
            cells: Vec::new(),
            tables_over: 0,
            in_cell: 0,
            links: Links::default(),
            link: None,
            shown: Vec::new(),
        }
    }

    fn newline(&mut self) {
        self.w.push('\n');
        self.nl = self.nl.saturating_add(1);
        self.line_start = true;
    }

    fn flush_break(&mut self) {
        if self.brk > 0 {
            if self.started {
                while self.nl < self.brk {
                    // A blank line inside a quote stays in the quote.
                    if self.nl > 0 {
                        for _ in 0..self.quote {
                            self.w.push('>');
                        }
                    }
                    self.newline();
                }
            }
            self.brk = 0;
            self.space = false;
        }
    }

    /// Quote marks, indentation and the list marker, together at most [`MAX_PREFIX`]
    /// characters (indentation goes first, then quote marks): a line's prefix never costs
    /// more than a few times the bytes that asked for it.
    fn prefix(&mut self) {
        let marker = self.marker.take();
        let m = marker.as_ref().map_or(0, |m| m.len().min(MAX_PREFIX));
        let quotes = (self.quote as usize).min((MAX_PREFIX - m) / 2);
        let levels = (self.lists.len() + self.lists_over as usize + self.dd as usize)
            .saturating_sub(marker.is_some() as usize)
            .min(MAX_INDENT)
            .min((MAX_PREFIX - m) / 2 - quotes);
        for _ in 0..quotes {
            self.w.push_str("> ");
        }
        for _ in 0..levels {
            self.w.push_str("  ");
        }
        if let Some(mk) = marker {
            self.w.push_str(&mk[..m]);
        }
        if self.heading > 0 {
            for _ in 0..self.heading {
                self.w.push('#');
            }
            self.w.push(' ');
            self.heading = 0;
        }
        self.line_start = false;
    }

    /// A visible character outside `pre`.
    fn put(&mut self, c: char) {
        if self.brk > 0 {
            self.flush_break();
        } else if self.space && !self.line_start {
            self.w.push(' ');
        }
        self.space = false;
        if self.line_start {
            self.prefix();
        }
        self.w.push(c);
        self.nl = 0;
        self.started = true;
    }

    fn put_str(&mut self, s: &str) {
        for c in s.chars() {
            self.put(c);
        }
    }

    /// A character inside `pre`, verbatim.
    fn pre_char(&mut self, c: char) {
        if !self.fence {
            self.flush_break();
            if self.started && self.nl == 0 {
                self.newline();
            }
            if self.line_start {
                self.prefix();
            }
            self.w.push_str("```");
            self.newline();
            self.fence = true;
            self.started = true;
        }
        if c == '\n' {
            self.newline();
        } else {
            if self.line_start {
                self.prefix();
            }
            self.w.push(c);
            self.nl = 0;
        }
    }

    fn text(&mut self, s: &str) {
        if self.pre > 0 {
            for c in s.chars() {
                if self.skip_lf {
                    self.skip_lf = false;
                    if c == '\n' {
                        continue;
                    }
                }
                if c == '\n' || c == '\t' || kept(c) {
                    self.pre_char(c);
                }
            }
            return;
        }
        for c in s.chars() {
            if c.is_whitespace() {
                self.space = true;
            } else if kept(c) {
                self.put(c);
            }
        }
    }

    fn block(&mut self, n: u8) {
        if self.in_cell > 0 {
            self.space = true;
        } else {
            self.brk = self.brk.max(n);
        }
    }

    fn start(&mut self, k: K, t: &Tag, link: Option<&str>) {
        match k {
            K::Block1 | K::Section | K::Caption | K::Dt => self.block(1),
            K::Block2 | K::P | K::Dl => self.block(2),
            K::H(l) => {
                self.block(2);
                if self.in_cell == 0 {
                    self.heading = l;
                }
            }
            K::List(ordered) => {
                self.block(if self.lists.is_empty() { 2 } else { 1 });
                let start = t
                    .value("start")
                    .and_then(|s| s.trim().parse::<i64>().ok())
                    .unwrap_or(1)
                    .clamp(-999, 99_999);
                if self.lists.len() < MAX_INDENT * 4 {
                    self.lists.push((ordered, (start - 1) as u32));
                } else {
                    self.lists_over += 1;
                }
            }
            K::Li => {
                self.block(1);
                let m = match self.lists.last_mut() {
                    Some((true, n)) => {
                        *n = n.wrapping_add(1);
                        format!("{}. ", *n as i32)
                    }
                    _ => String::from("- "),
                };
                if self.in_cell == 0 {
                    self.marker = Some(m);
                }
            }
            K::Dd => {
                self.block(1);
                self.dd += 1;
            }
            K::Pre => {
                self.block(2);
                self.pre += 1;
                if self.pre == 1 {
                    self.fence = false;
                    self.skip_lf = true;
                }
            }
            K::Code if self.pre == 0 => self.put('`'),
            K::Quote => {
                self.block(2);
                if self.quote < MAX_QUOTE {
                    self.quote += 1;
                } else {
                    self.quote_over += 1;
                }
            }
            K::Table => {
                self.block(2);
                if self.cells.len() < MAX_TABLES {
                    self.cells.push(0);
                } else {
                    self.tables_over += 1;
                }
            }
            K::Tr => {
                self.block(1);
                if let Some(c) = self.cells.last_mut() {
                    *c = 0;
                }
            }
            K::Cell => {
                let before = self.cells.last().copied();
                if let Some(c) = self.cells.last_mut() {
                    *c += 1;
                }
                if before.is_some_and(|c| c > 0) {
                    self.space = true;
                    self.put('|');
                    self.space = true;
                }
                // A cell outside any table is just text (browsers ignore the tag).
                if before.is_some() {
                    self.in_cell += 1;
                }
            }
            K::A => {
                self.end_link();
                self.link = Some((link.map(String::from), self.w.total));
            }
            _ => {}
        }
    }

    fn end(&mut self, k: K) {
        match k {
            K::Block1 | K::Section | K::Caption | K::Dt | K::Li | K::Tr => self.block(1),
            K::Block2 | K::P | K::Dl => self.block(2),
            K::H(_) => {
                self.heading = 0;
                self.block(2);
            }
            K::List(_) => {
                if self.lists_over > 0 {
                    self.lists_over -= 1;
                } else {
                    self.lists.pop();
                }
                self.marker = None;
                self.block(if self.lists.is_empty() { 2 } else { 1 });
            }
            K::Dd => {
                self.dd = self.dd.saturating_sub(1);
                self.block(1);
            }
            K::Pre => {
                self.pre = self.pre.saturating_sub(1);
                if self.pre == 0 {
                    if self.fence {
                        if self.nl == 0 {
                            self.newline();
                        }
                        self.prefix();
                        self.w.push_str("```");
                        self.nl = 0;
                        self.fence = false;
                    }
                    self.skip_lf = false;
                    self.block(2);
                }
            }
            K::Code if self.pre == 0 => self.put('`'),
            K::Quote => {
                if self.quote_over > 0 {
                    self.quote_over -= 1;
                } else {
                    self.quote = self.quote.saturating_sub(1);
                }
                self.block(2);
            }
            K::Table => {
                if self.tables_over > 0 {
                    self.tables_over -= 1;
                } else {
                    self.cells.pop();
                }
                self.block(2);
            }
            K::Cell => self.in_cell = self.in_cell.saturating_sub(1),
            K::A => self.end_link(),
            _ => {}
        }
    }

    fn end_link(&mut self) {
        let Some((url, start)) = self.link.take() else {
            return;
        };
        if self.w.total == start {
            return; // no visible text: nothing to point at
        }
        let Some(n) = url.and_then(|u| self.links.add(&u)) else {
            return;
        };
        // The marker stays on the link's line; a break the link's end asked for comes after.
        let brk = core::mem::take(&mut self.brk);
        // Space that ended the link's text (`<a>back </a>next`) goes after the marker.
        let trailing = self.space;
        self.space = true;
        // The marker's position once the pending space is written.
        let here = self.w.total + (!self.line_start) as usize;
        self.put_str(&format!("[{n}]"));
        self.space = trailing;
        self.brk = brk;
        if here >= self.w.offset && here - self.w.offset < self.w.max {
            self.shown.push(n);
        }
    }

    fn void(&mut self, k: K, t: &Tag) {
        match k {
            K::Br => {
                if self.pre > 0 {
                    self.pre_char('\n');
                } else if self.in_cell > 0 {
                    self.space = true;
                } else {
                    self.brk = (self.brk + 1).min(2);
                }
            }
            K::Hr => {
                self.block(2);
                if self.in_cell == 0 {
                    self.put_str("---");
                }
                self.block(2);
            }
            K::Img => {
                if let Some(alt) = t.value("alt")
                    && !alt.trim().is_empty()
                {
                    self.space = true;
                    self.text(alt);
                    self.space = true;
                }
            }
            _ => {}
        }
    }

    fn finish(&mut self) {
        self.end_link();
        if self.fence {
            if self.nl == 0 {
                self.newline();
            }
            self.prefix();
            self.w.push_str("```");
            self.fence = false;
        }
    }
}

// ---- the walk -----------------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Entry {
    hash: u32,
    k: K,
    f: u16,
    to: u8,
}

struct Tree {
    stack: Vec<Entry>,
    counts: [u32; 256],
    headings: u32,
    overflow: u32,
    suppress: u32,
    main: u32,
    skip: u32,
    foreign: u32,
    saw_main: bool,
    all: Render,
    main_r: Option<Render>,
    title: Option<String>,
    title_open: bool,
    base: Option<Url>,
    base_set: bool,
    stats: Stats,
    flattened: bool,
}

impl Tree {
    fn new(o: &Options) -> Tree {
        Tree {
            stack: Vec::new(),
            counts: [0; 256],
            headings: 0,
            overflow: 0,
            suppress: 0,
            main: 0,
            skip: 0,
            foreign: 0,
            saw_main: false,
            all: Render::new(o.offset, o.max),
            main_r: (o.mode == Mode::Main).then(|| Render::new(o.offset, o.max)),
            title: None,
            title_open: false,
            base: o.base.clone(),
            base_set: false,
            stats: Stats::default(),
            flattened: false,
        }
    }

    fn renders(&mut self, to: u8, mut f: impl FnMut(&mut Render)) {
        if to & TO_ALL != 0 {
            f(&mut self.all);
        }
        if to & TO_MAIN != 0
            && let Some(m) = &mut self.main_r
        {
            f(m);
        }
    }

    fn visible(&self) -> u8 {
        if self.suppress > 0 {
            return 0;
        }
        let mut to = TO_ALL;
        if self.main > 0 && self.skip == 0 {
            to |= TO_MAIN;
        }
        to
    }

    fn pop(&mut self) {
        let Some(e) = self.stack.pop() else { return };
        self.stats.steps += 1;
        let b = (e.hash & 255) as usize;
        self.counts[b] = self.counts[b].saturating_sub(1);
        if matches!(e.k, K::H(_)) {
            self.headings = self.headings.saturating_sub(1);
        }
        if e.f & C_SUPPRESS != 0 {
            self.suppress -= 1;
        }
        if e.f & C_MAIN != 0 {
            self.main -= 1;
        }
        if e.f & C_SKIP != 0 {
            self.skip -= 1;
        }
        if e.f & C_FOREIGN != 0 {
            self.foreign -= 1;
        }
        if e.f & C_TITLE != 0 {
            self.title_open = false;
        }
        let k = e.k;
        self.renders(e.to, |r| r.end(k));
    }

    /// Pops down to and including the nearest entry matching `want`, looking at most
    /// [`MAX_SEARCH`] entries and stopping at one matching `stop`. Returns whether found.
    fn pop_to(&mut self, want: impl Fn(&Entry) -> bool, stop: impl Fn(&Entry) -> bool) -> bool {
        let n = self.stack.len();
        let mut found = None;
        for i in (n.saturating_sub(MAX_SEARCH)..n).rev() {
            self.stats.steps += 1;
            let e = &self.stack[i];
            if want(e) {
                found = Some(i);
                break;
            }
            if stop(e) {
                return false;
            }
        }
        let Some(i) = found else { return false };
        while self.stack.len() > i {
            self.pop();
        }
        true
    }

    fn open(&self, name: &str) -> bool {
        self.counts[(fnv(name) & 255) as usize] > 0
    }

    fn close_named(&mut self, names: &[&str], stop: u16, stop_k: &[K]) {
        if !names.iter().any(|n| self.open(n)) {
            return;
        }
        let hs: Vec<u32> = names.iter().map(|n| fnv(n)).collect();
        self.pop_to(
            |e| hs.contains(&e.hash),
            |e| e.f & stop != 0 || stop_k.contains(&e.k),
        );
    }

    fn start(&mut self, t: &Tag) {
        self.stats.steps += 1;
        let name = t.name.as_str();
        let mut el = classify(name);
        match t.value("role").map(str::trim) {
            Some(r) if r.eq_ignore_ascii_case("main") => el.region = Region::Main,
            Some(r)
                if ["navigation", "complementary", "contentinfo"]
                    .iter()
                    .any(|x| r.eq_ignore_ascii_case(x)) =>
            {
                el.region = Region::Skip
            }
            _ => {}
        }
        if el.k == K::Ignored {
            return;
        }
        if self.foreign > 0 && breaks_out(name) {
            while self.foreign > 0 && !self.stack.is_empty() {
                self.pop();
            }
        }
        if name == "base" && !self.base_set {
            self.base_set = true;
            if let Some(h) = t.attr("href").filter(|a| !a.truncated)
                && let Some(u) = url::link(self.base.as_ref(), &h.value)
            {
                self.base = Some(u);
            }
        }
        // Implied ends.
        if el.f & CLOSES_P != 0 && self.open("p") {
            self.close_named(&["p"], BOUNDARY, &[]);
        }
        match el.k {
            K::Li => self.close_named(&["li"], BOUNDARY, &[K::List(true), K::List(false)]),
            K::Dt | K::Dd => self.close_named(&["dt", "dd"], BOUNDARY, &[K::Dl]),
            // Rows and cells close the open cell (a boundary for everything else).
            K::Tr => self.close_named(&["tr"], 0, &[K::Table]),
            K::Cell => self.close_named(&["td", "th"], 0, &[K::Tr, K::Table]),
            K::Section => self.close_named(&["tbody", "thead", "tfoot"], 0, &[K::Table]),
            K::H(_) => {
                if self.stack.last().is_some_and(|e| matches!(e.k, K::H(_))) {
                    self.pop();
                }
            }
            K::A => self.close_named(&["a"], BOUNDARY, &[]),
            _ if (name == "option" || name == "optgroup")
                && self.stack.last().is_some_and(|e| e.hash == fnv("option")) =>
            {
                self.pop();
            }
            _ => {}
        }
        if matches!(el.k, K::Br | K::Hr | K::Img | K::Void) {
            let to = self.visible();
            self.renders(to, |r| r.void(el.k, t));
            return;
        }
        if self.foreign > 0 && t.self_closing {
            return;
        }
        if self.stack.len() >= MAX_DEPTH {
            self.overflow += 1;
            self.flattened = true;
            return;
        }
        let mut f = el.f;
        let drop = el.f & DROP != 0 && !(name == "dialog" && t.attr("open").is_some());
        if drop || hidden(t) {
            f |= C_SUPPRESS;
            self.suppress += 1;
        }
        match el.region {
            Region::Main => {
                f |= C_MAIN;
                self.main += 1;
                if self.suppress == 0 && self.skip == 0 {
                    self.saw_main = true;
                }
            }
            Region::Skip => {
                f |= C_SKIP;
                self.skip += 1;
            }
            Region::SkipInMain if self.main > 0 => {
                f |= C_SKIP;
                self.skip += 1;
            }
            _ => {}
        }
        if el.f & FOREIGN != 0 {
            f |= C_FOREIGN;
            self.foreign += 1;
        }
        if name == "title" && self.title.is_none() && self.foreign == 0 {
            f |= C_TITLE;
            self.title_open = true;
            self.title = Some(String::new());
        }
        let to = self.visible();
        let hash = fnv(name);
        self.counts[(hash & 255) as usize] += 1;
        if matches!(el.k, K::H(_)) {
            self.headings += 1;
        }
        self.stack.push(Entry {
            hash,
            k: el.k,
            f,
            to,
        });
        self.stats.deepest = self.stats.deepest.max(self.stack.len());
        let link = if el.k == K::A && to != 0 {
            t.attr("href")
                .filter(|a| !a.truncated)
                .and_then(|a| url::link(self.base.as_ref(), &a.value))
                .map(|u| alloc::string::ToString::to_string(&u))
        } else {
            None
        };
        self.renders(to, |r| r.start(el.k, t, link.as_deref()));
    }

    fn end(&mut self, name: &str) {
        self.stats.steps += 1;
        let el = classify(name);
        if el.k == K::Br {
            let to = self.visible();
            self.renders(to, |r| r.void(K::Br, &Tag::default()));
            return;
        }
        if matches!(el.k, K::Ignored | K::Hr | K::Img | K::Void) {
            return;
        }
        if self.overflow > 0 {
            self.overflow -= 1;
            return;
        }
        let hash = fnv(name);
        let heading = matches!(el.k, K::H(_));
        let open = if heading {
            self.headings > 0
        } else {
            self.counts[(hash & 255) as usize] > 0
        };
        let found = open
            && match el.k {
                K::H(_) => self.pop_to(|e| matches!(e.k, K::H(_)), |e| e.f & BOUNDARY != 0),
                K::Li => self.pop_to(
                    |e| e.hash == hash,
                    |e| e.f & BOUNDARY != 0 || matches!(e.k, K::List(_)),
                ),
                K::Dt | K::Dd => {
                    self.pop_to(|e| e.hash == hash, |e| e.f & BOUNDARY != 0 || e.k == K::Dl)
                }
                // Table parts close through cells up to their table.
                K::Table => self.pop_to(|e| e.hash == hash, |_| false),
                K::Tr | K::Section | K::Cell | K::Caption => {
                    self.pop_to(|e| e.hash == hash, |e| e.k == K::Table)
                }
                _ if el.f & (SPECIAL | FOREIGN) != 0 || name == "a" => {
                    self.pop_to(|e| e.hash == hash, |e| e.f & BOUNDARY != 0)
                }
                _ => self.pop_to(|e| e.hash == hash, |e| e.f & SPECIAL != 0),
            };
        if !found && el.k == K::P {
            // `</p>` without a `<p>`: an empty paragraph, a break.
            let to = self.visible();
            self.renders(to, |r| r.block(2));
        }
    }

    fn finish(&mut self) {
        while !self.stack.is_empty() {
            self.pop();
        }
        self.all.finish();
        if let Some(m) = &mut self.main_r {
            m.finish();
        }
    }
}

impl Sink for Tree {
    fn text(&mut self, s: &str) {
        self.stats.chars += s.len() as u64;
        if self.title_open {
            if let Some(t) = &mut self.title {
                for c in s.chars() {
                    if t.chars().count() >= MAX_TITLE {
                        break;
                    }
                    if c.is_whitespace() {
                        if !t.is_empty() && !t.ends_with(' ') {
                            t.push(' ');
                        }
                    } else if kept(c) {
                        t.push(c);
                    }
                }
            }
            return;
        }
        let to = self.visible();
        if to == 0 {
            return;
        }
        self.renders(to, |r| r.text(s));
    }

    fn tag(&mut self, t: &Tag) {
        if t.end {
            self.end(&t.name);
        } else {
            self.start(t);
        }
    }
}

// ---- the extractor ------------------------------------------------------------------------------

/// Turns a document, pushed in pieces, into a [`Page`].
pub struct Extractor {
    kind: Kind,
    http_charset: Option<String>,
    head: Vec<u8>,
    dec: Option<Decoder>,
    note: Option<String>,
    buf: String,
    tok: Tokenizer,
    tree: Tree,
    /// Text kinds: the window, and the last character (for line endings).
    plain: Window,
    options: Options,
}

impl Extractor {
    /// `http_charset`: the `charset` of the `Content-Type` header, if any.
    pub fn new(kind: Kind, options: Options, http_charset: Option<&str>) -> Extractor {
        Extractor {
            kind,
            http_charset: http_charset.map(String::from),
            head: Vec::new(),
            dec: None,
            note: None,
            buf: String::new(),
            tok: Tokenizer::new(),
            tree: Tree::new(&options),
            plain: Window::new(options.offset, options.max),
            options,
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        if self.dec.is_none() {
            self.head.extend_from_slice(bytes);
            if self.head.len() >= PRESCAN {
                self.decide();
            }
            return;
        }
        self.decode(bytes);
    }

    fn decide(&mut self) {
        let c: Choice = encoding::choose(
            &self.head,
            self.http_charset.as_deref(),
            self.kind != Kind::Text,
        );
        self.note = c.note.clone();
        self.dec = Some(Decoder::new(&c));
        let head = core::mem::take(&mut self.head);
        self.decode(&head);
    }

    fn decode(&mut self, bytes: &[u8]) {
        if let Some(d) = &mut self.dec {
            d.push(bytes, &mut self.buf);
        }
        self.consume();
    }

    fn consume(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        match self.kind {
            Kind::Html => self.tok.feed(&self.buf, &mut self.tree),
            Kind::Text | Kind::Source => {
                self.tree.stats.chars += self.buf.len() as u64;
                for c in self.buf.chars() {
                    if kept(c) {
                        self.plain.push(c);
                    }
                }
            }
        }
        self.buf.clear();
    }

    pub fn finish(mut self) -> Page {
        if self.dec.is_none() {
            self.decide();
        }
        if let Some(d) = &mut self.dec {
            d.finish(&mut self.buf);
        }
        self.consume();
        let charset = self.dec.as_ref().map_or("utf-8", |d| d.charset().name());
        let mut notes = Vec::new();
        if let Some(n) = self.note.take() {
            notes.push(n);
        }
        let o = &self.options;
        let (text, total, links, title, main) = if self.kind == Kind::Html {
            self.tok.finish(&mut self.tree);
            self.tree.finish();
            let t = &mut self.tree;
            if t.flattened {
                notes.push(format!(
                    "elements nested deeper than {MAX_DEPTH} levels were flattened"
                ));
            }
            let use_main = match &t.main_r {
                Some(m) => t.saw_main && (m.w.total >= MIN_MAIN || m.w.total * 3 >= t.all.w.total),
                None => false,
            };
            let r = if use_main {
                t.main_r.as_mut().unwrap_or(&mut t.all)
            } else {
                &mut t.all
            };
            if r.links.full {
                notes.push(format!(
                    "only the first {} links are numbered",
                    r.links.map.len()
                ));
            }
            let mut shown = core::mem::take(&mut r.shown);
            shown.sort_unstable();
            shown.dedup();
            let mut links: Vec<(u32, String)> = r
                .links
                .map
                .iter()
                .filter(|(_, n)| shown.binary_search(n).is_ok())
                .map(|(u, &n)| (n, u.clone()))
                .collect();
            links.sort_unstable_by_key(|(n, _)| *n);
            let text = core::mem::take(&mut r.w.buf);
            (text, r.w.total, links, t.title.take(), use_main)
        } else {
            (
                core::mem::take(&mut self.plain.buf),
                self.plain.total,
                Vec::new(),
                None,
                false,
            )
        };
        let title = title
            .map(|t| String::from(t.trim()))
            .filter(|t| !t.is_empty());
        if o.offset > total && total > 0 {
            notes.push(format!(
                "offset {} is past the end of the text ({total} characters)",
                o.offset
            ));
        }
        let next = (o.max != usize::MAX && total > o.offset.saturating_add(o.max))
            .then(|| o.offset + o.max);
        Page {
            title,
            text,
            links,
            offset: o.offset,
            total,
            next,
            main,
            charset,
            notes,
            stats: self.tree.stats,
        }
    }
}

/// Renders a whole document at once.
pub fn extract(kind: Kind, doc: &[u8], options: Options, http_charset: Option<&str>) -> Page {
    let mut e = Extractor::new(kind, options, http_charset);
    e.push(doc);
    e.finish()
}
