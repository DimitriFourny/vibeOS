//! Text layout helpers on top of [`vibe_gfx::measure`]: caret positions,
//! hit-testing and word wrapping.
//!
//! All positions agree with vibe-gfx's own single-line layout: the x of byte offset `i` is
//! exactly `measure(&text[..i])` (advances, kerning, tab = four spaces, control characters
//! skipped).

use alloc::vec::Vec;

use vibe_gfx::{elide, measure, Elided, TextStyle};

/// One wrapped line: the bytes `start..end` are drawn; `next` is where the following line
/// starts (it skips the spaces or the newline the line was broken at).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Line {
    /// First byte of the line.
    pub start: u32,
    /// End of the drawn text (exclusive; trailing break spaces and the newline excluded).
    pub end: u32,
    /// First byte of the next line (`== text.len()` for the last line).
    pub next: u32,
    /// Width of `start..end` in pixels.
    pub width: f32,
}

impl Line {
    /// The drawn part of the line.
    pub fn text<'t>(&self, text: &'t str) -> &'t str {
        &text[self.start as usize..self.end as usize]
    }
}

/// Per-character advances exactly as vibe-gfx lays text out (the single source of truth for
/// [`for_each_advance`], wrapping and hit-testing): feed the characters in order to
/// [`Advancer::next`].
pub(crate) struct Advancer<'f> {
    font: &'f vibe_gfx::Font<'f>,
    s: f32,
    tab: f32,
    missing: f32,
    kerning: bool,
    prev: Option<vibe_gfx::GlyphId>,
    prev_ch: u32,
    pairs: Option<&'f mut KernCache>,
}

/// Kerning values (font units) of ASCII character pairs, looked up once: the `kern` table
/// is a binary search per pair, which dominates measuring proportional text. Valid for one
/// font (the owner resets it when the font changes).
#[derive(Default)]
pub(crate) struct KernCache {
    font: usize,
    pairs: Vec<i16>,
}

impl KernCache {
    const UNKNOWN: i16 = i16::MIN;

    fn bind(&mut self, font: &vibe_gfx::Font<'_>) {
        let id = font as *const _ as usize;
        if self.font != id || self.pairs.is_empty() {
            self.font = id;
            self.pairs.clear();
            self.pairs.resize(128 * 128, Self::UNKNOWN);
        }
    }
}

impl<'f> Advancer<'f> {
    /// `None` for a degenerate size (everything has zero width then).
    pub(crate) fn new(style: &TextStyle<'f>) -> Option<Advancer<'f>> {
        let font = style.font;
        let s = font.scale(style.size);
        if !(s > 0.0) || !s.is_finite() {
            return None;
        }
        let space = font.glyph_index(' ').map(|g| font.advance(g)).unwrap_or(font.units_per_em() / 4);
        Some(Advancer {
            font,
            s,
            tab: space as f32 * 4.0 * s,
            missing: font.advance(0) as f32 * s,
            kerning: style.kerning,
            prev: None,
            prev_ch: u32::MAX,
            pairs: None,
        })
    }

    /// Uses (and fills) `cache` for the kerning of ASCII pairs.
    pub(crate) fn with_cache(mut self, cache: &'f mut KernCache) -> Advancer<'f> {
        cache.bind(self.font);
        self.pairs = Some(cache);
        self
    }

    #[inline]
    fn kern(&mut self, p: vibe_gfx::GlyphId, g: vibe_gfx::GlyphId, ch: char) -> i16 {
        let c = ch as u32;
        if let Some(cache) = self.pairs.as_deref_mut()
            && c < 128
            && self.prev_ch < 128
        {
            let slot = &mut cache.pairs[(self.prev_ch * 128 + c) as usize];
            if *slot == KernCache::UNKNOWN {
                *slot = self.font.kerning(p, g);
            }
            return *slot;
        }
        self.font.kerning(p, g)
    }

    /// Advance of `ch` (including kerning with the previous character).
    #[inline]
    pub(crate) fn next(&mut self, ch: char) -> f32 {
        if ch == '\t' {
            self.prev = None;
            self.tab
        } else if ch.is_control() {
            0.0
        } else {
            let font = self.font;
            match font.glyph_index(ch) {
                Some(g) => {
                    let mut a = font.advance(g) as f32 * self.s;
                    if self.kerning
                        && let Some(p) = self.prev
                    {
                        a += self.kern(p, g, ch) as f32 * self.s;
                    }
                    self.prev = Some(g);
                    self.prev_ch = ch as u32;
                    a
                }
                None => {
                    self.prev = None;
                    self.missing
                }
            }
        }
    }
}

/// Calls `f(byte_offset, char, advance_including_kerning)` for every character, the way
/// vibe-gfx lays text out. Returns the total width.
pub fn for_each_advance(style: &TextStyle<'_>, text: &str, f: &mut dyn FnMut(usize, char, f32)) -> f32 {
    let Some(mut adv) = Advancer::new(style) else { return 0.0 };
    let mut pen = 0.0f32;
    for (b, ch) in text.char_indices() {
        let a = adv.next(ch);
        f(b, ch, a);
        pen += a;
    }
    pen
}

/// The part of a long line that falls in `x0..x1` (pixels from the line start): returns
/// `(first byte, pen x at that byte, end byte)`. Characters are kept whole; the result is
/// independent of anything but the arguments, so partial and full repaints agree.
pub(crate) fn visible_span(style: &TextStyle<'_>, text: &str, x0: f32, x1: f32) -> (usize, f32, usize) {
    let Some(mut adv) = Advancer::new(style) else { return (0, 0.0, 0) };
    let mut pen = 0.0f32;
    let mut first: Option<(usize, f32)> = None;
    for (b, ch) in text.char_indices() {
        let a = adv.next(ch);
        if first.is_none() && pen + a >= x0 {
            first = Some((b, pen));
        }
        if pen > x1 {
            let (f, fx) = first.unwrap_or((b, pen));
            return (f, fx, b);
        }
        pen += a;
    }
    let (f, fx) = first.unwrap_or((text.len(), pen));
    (f, fx, text.len())
}

/// Pixel x of every char boundary of `text`: `out[k]` is the x before the `k`-th char and the
/// last entry is the total width. `offsets[k]` (also filled) is the byte offset of that
/// boundary.
pub fn boundaries(style: &TextStyle<'_>, text: &str, xs: &mut Vec<f32>, offsets: &mut Vec<u32>) {
    xs.clear();
    offsets.clear();
    let mut pen = 0.0;
    for_each_advance(style, text, &mut |b, _, adv| {
        xs.push(pen);
        offsets.push(b as u32);
        pen += adv;
    });
    xs.push(pen);
    offsets.push(text.len() as u32);
}

/// X position of byte offset `index` (clamped to the text, rounded down to a char boundary).
pub fn x_of(style: &TextStyle<'_>, text: &str, index: usize) -> f32 {
    let mut i = index.min(text.len());
    while !text.is_char_boundary(i) {
        i -= 1;
    }
    measure(style, &text[..i])
}

/// Byte offset of the char boundary nearest to pixel `x` (relative to the text start).
pub fn index_at(style: &TextStyle<'_>, text: &str, x: f32) -> usize {
    if x <= 0.0 {
        return 0;
    }
    let mut pen = 0.0;
    let mut found = None;
    for_each_advance(style, text, &mut |b, _, adv| {
        if found.is_none() && x < pen + adv * 0.5 {
            found = Some(b);
        }
        pen += adv;
    });
    found.unwrap_or(text.len())
}

/// Breaks `text` into lines no wider than `max_width` (except single words that do not fit,
/// which are broken between characters). `\n` always breaks. The result has at least one
/// line (an empty text gives one empty line).
pub fn wrap(style: &TextStyle<'_>, text: &str, max_width: f32, out: &mut Vec<Line>) {
    out.clear();
    wrap_range(style, text, 0, text.len(), max_width, out);
}

/// Wraps the paragraphs of `text[from..to]`, appending lines to `out`. `from` must be a
/// paragraph start and `to` a paragraph end (the index of a `\n`, or the text length).
pub(crate) fn wrap_range(style: &TextStyle<'_>, text: &str, from: usize, to: usize, max_width: f32, out: &mut Vec<Line>) {
    let max_width = if max_width.is_finite() { max_width.max(1.0) } else { f32::MAX };
    let mut p = from;
    loop {
        let pe = text[p..to].find('\n').map_or(to, |i| p + i);
        wrap_paragraph(style, text, p, pe, max_width, out);
        if pe < text.len()
            && text.as_bytes()[pe] == b'\n'
            && let Some(l) = out.last_mut()
        {
            l.next = pe as u32 + 1;
        }
        if pe >= to {
            break;
        }
        p = pe + 1;
    }
}

fn wrap_paragraph(style: &TextStyle<'_>, text: &str, start: usize, end: usize, max_w: f32, out: &mut Vec<Line>) {
    let first = out.len();
    paragraph_breaks(style, &text[start..end], max_w, &mut |s, e, n| {
        out.push(Line { start: (start + s) as u32, end: (start + e) as u32, next: (start + n) as u32, width: 0.0 });
    });
    for l in &mut out[first..] {
        // Trailing spaces of the last line are kept for caret placement but not drawn width.
        let s = &text[l.start as usize..l.end as usize];
        let trimmed = s.trim_end_matches(' ');
        l.width = measure(style, trimmed);
    }
}

/// Word-wraps one paragraph (no `\n` inside) to `max_w`, calling `emit(start, end, next)`
/// per line with byte offsets relative to `para` (see [`Line`]). Always emits at least one
/// line. Measures every character once.
pub(crate) fn paragraph_breaks(style: &TextStyle<'_>, para: &str, max_w: f32, emit: &mut dyn FnMut(usize, usize, usize)) {
    paragraph_breaks_cached(style, None, para, max_w, emit)
}

/// [`paragraph_breaks`] with a kerning cache kept across calls.
pub(crate) fn paragraph_breaks_cached(
    style: &TextStyle<'_>,
    cache: Option<&mut KernCache>,
    para: &str,
    max_w: f32,
    emit: &mut dyn FnMut(usize, usize, usize),
) {
    let mut line_start = 0usize;
    let mut pen = 0.0f32;
    // Last break opportunity: (end of drawn text, start of next line, pen at next start).
    let mut brk: Option<(usize, usize, f32)> = None;
    let mut in_space = false;
    let mut space_from = 0usize;
    let adv = Advancer::new(style).map(|a| match cache {
        Some(c) => a.with_cache(c),
        None => a,
    });
    if let Some(mut adv) = adv {
        for (b, ch) in para.char_indices() {
            let a = adv.next(ch);
            if ch == ' ' {
                if !in_space {
                    in_space = true;
                    space_from = b;
                }
                pen += a;
                brk = Some((space_from, b + 1, pen));
                continue;
            }
            in_space = false;
            if pen + a > max_w && b > line_start {
                match brk {
                    Some((e, next, pen_next)) if e > line_start => {
                        emit(line_start, e, next);
                        line_start = next;
                        pen -= pen_next;
                    }
                    _ => {
                        emit(line_start, b, b);
                        line_start = b;
                        pen = 0.0;
                    }
                }
                brk = None;
            }
            pen += a;
        }
    }
    emit(line_start, para.len(), para.len());
}

/// [`elide`] re-exported for multi-line elision of the last visible line.
pub(crate) fn elide_line(style: &TextStyle<'_>, text: &str, max_width: f32) -> Elided {
    elide(style, text, max_width)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use vibe_gfx::{Color, Font};

    static LATO: &[u8] = include_bytes!("../../../assets/fonts/Lato-Regular.ttf");

    fn lines<'a>(t: &'a str, ls: &[Line]) -> Vec<&'a str> {
        ls.iter().map(|l| l.text(t)).collect()
    }

    #[test]
    fn boundaries_match_measure() {
        let f = Font::from_bytes(LATO).unwrap();
        let st = TextStyle::new(&f, 14.0, Color::BLACK);
        let t = "AVAta\tWay — héllo";
        let (mut xs, mut offs) = (Vec::new(), Vec::new());
        boundaries(&st, t, &mut xs, &mut offs);
        for (x, &o) in xs.iter().zip(&offs) {
            assert!((x - measure(&st, &t[..o as usize])).abs() < 1e-3);
        }
        assert_eq!(*offs.last().unwrap() as usize, t.len());
        assert_eq!(index_at(&st, t, -5.0), 0);
        assert_eq!(index_at(&st, t, 1e9), t.len());
        let mid = offs[3] as usize;
        assert_eq!(index_at(&st, t, x_of(&st, t, mid) + 0.1), mid);
        // Inside a multi-byte char rounds down to its start.
        let e = t.find('é').unwrap();
        assert_eq!(x_of(&st, t, e + 1), x_of(&st, t, e));
    }

    #[test]
    fn wrap_words_and_newlines() {
        let f = Font::from_bytes(LATO).unwrap();
        let st = TextStyle::new(&f, 14.0, Color::BLACK);
        let t = "the quick brown fox jumps over the lazy dog";
        let w = measure(&st, "the quick brown");
        let mut out = Vec::new();
        wrap(&st, t, w + 1.0, &mut out);
        assert_eq!(lines(t, &out), vec!["the quick brown", "fox jumps over", "the lazy dog"]);
        for l in &out {
            assert!(l.width <= w + 1.0);
        }
        // Lines tile the text.
        assert_eq!(out[0].start, 0);
        for p in out.windows(2) {
            assert_eq!(p[0].next, p[1].start);
        }
        assert_eq!(out.last().unwrap().next as usize, t.len());

        let t = "one\n\ntwo three";
        wrap(&st, t, 1000.0, &mut out);
        assert_eq!(lines(t, &out), vec!["one", "", "two three"]);
        assert_eq!(out[0].next, 4);
        assert_eq!(out[1].next, 5);

        let t = "line\n";
        wrap(&st, t, 1000.0, &mut out);
        assert_eq!(lines(t, &out), vec!["line", ""]);

        wrap(&st, "", 100.0, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0], Line::default());
    }

    #[test]
    fn wrap_breaks_long_words() {
        let f = Font::from_bytes(LATO).unwrap();
        let st = TextStyle::new(&f, 14.0, Color::BLACK);
        let t = "supercalifragilistic ok";
        let mut out = Vec::new();
        wrap(&st, t, measure(&st, "superca") + 0.5, &mut out);
        assert!(out.len() >= 3);
        assert_eq!(lines(t, &out)[0], "superca");
        let joined: alloc::string::String = out.iter().map(|l| &t[l.start as usize..l.next as usize]).collect();
        assert_eq!(joined, t);
        // Multi-byte chars are never split.
        let t = "ééééééééééééééééééééé";
        wrap(&st, t, 20.0, &mut out);
        assert!(out.len() > 2);
        for l in &out {
            assert!(t.is_char_boundary(l.start as usize) && t.is_char_boundary(l.end as usize));
        }
    }

    #[test]
    fn kerning_cache_changes_nothing() {
        let f = Font::from_bytes(LATO).unwrap();
        let st = TextStyle::new(&f, 14.0, Color::BLACK);
        let mut cache = KernCache::default();
        let t = "AVAta To Wa Yo LT ff — Ünïcödé AV AV \t tab. Kerning: AWAY, Typo, VAT; WAVE";
        for w in [40.0, 90.0, 200.0, 1000.0] {
            let (mut a, mut b) = (Vec::new(), Vec::new());
            paragraph_breaks(&st, t, w, &mut |s, e, n| a.push((s, e, n)));
            paragraph_breaks_cached(&st, Some(&mut cache), t, w, &mut |s, e, n| b.push((s, e, n)));
            assert_eq!(a, b);
        }
        // Same advances, bit for bit.
        let mut plain = Advancer::new(&st).unwrap();
        let mut cached = Advancer::new(&st).unwrap().with_cache(&mut cache);
        for c in t.chars() {
            assert_eq!(plain.next(c).to_bits(), cached.next(c).to_bits());
        }
    }
}
