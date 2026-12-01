//! Text rendering: a bounded [`GlyphCache`] and single-line layout, measuring, drawing and
//! eliding of UTF-8 text.
//!
//! Layout accumulates advances in `f32` (with optional `kern` kerning) so spacing stays
//! correct at small sizes; each glyph is drawn at the nearest quarter pixel horizontally
//! ([`SUBPIXEL_STEPS`] pre-rasterized variants) and on a pixel-snapped baseline.

use alloc::vec;
use alloc::vec::Vec;

use crate::color::Color;
use crate::font::{Font, GlyphId, LineMetrics};
use crate::geom::{Point, Rect};
use crate::math::{floor, round};
use crate::path::{Path, Rasterizer};
use crate::surface::Canvas;

/// Number of horizontal sub-pixel positions glyphs are rasterized at.
pub const SUBPIXEL_STEPS: u32 = 4;

/// What to draw text with: font, size in pixels per em, color and kerning switch.
#[derive(Clone, Copy)]
pub struct TextStyle<'f> {
    /// The font.
    pub font: &'f Font<'f>,
    /// Size in pixels per em.
    pub size: f32,
    /// Text color (premultiplied).
    pub color: Color,
    /// Apply `kern`-table kerning (default `true`).
    pub kerning: bool,
}

impl<'f> TextStyle<'f> {
    /// A style with kerning enabled.
    pub fn new(font: &'f Font<'f>, size: f32, color: Color) -> TextStyle<'f> {
        TextStyle { font, size, color, kerning: true }
    }

    /// Line metrics of the font at this size.
    pub fn line_metrics(&self) -> LineMetrics {
        self.font.line_metrics(self.size)
    }

    /// Returns a copy with another color.
    pub fn with_color(self, color: Color) -> TextStyle<'f> {
        TextStyle { color, ..self }
    }
}

/// One positioned glyph produced by layout.
#[derive(Clone, Copy, Debug)]
struct Placed {
    /// `None` for a character the font lacks (drawn as a box).
    glyph: Option<GlyphId>,
    /// Pen position (pixels from the start of the line).
    x: f32,
    /// Advance in pixels.
    advance: f32,
}

/// Lays out `text`, calling `f` per glyph; returns the total advance. Control characters
/// are skipped; a tab advances by four spaces.
fn layout(style: &TextStyle<'_>, text: &str, f: &mut dyn FnMut(usize, Placed) -> bool) -> f32 {
    let font = style.font;
    let s = font.scale(style.size);
    if !(s > 0.0) || !s.is_finite() {
        return 0.0;
    }
    let mut pen = 0.0f32;
    let mut prev: Option<GlyphId> = None;
    for (byte, ch) in text.char_indices() {
        let (glyph, advance) = if ch == '\t' {
            let sp = font.glyph_index(' ').map(|g| font.advance(g)).unwrap_or(font.units_per_em() / 4);
            prev = None;
            (None, sp as f32 * 4.0 * s)
        } else if ch.is_control() {
            continue;
        } else {
            match font.glyph_index(ch) {
                Some(g) => {
                    if style.kerning
                        && let Some(p) = prev
                    {
                        pen += font.kerning(p, g) as f32 * s;
                    }
                    prev = Some(g);
                    (Some(g), font.advance(g) as f32 * s)
                }
                None => {
                    prev = None;
                    (None, font.advance(0) as f32 * s)
                }
            }
        };
        let placed = Placed { glyph, x: pen, advance };
        if ch != '\t' && !f(byte, placed) {
            return pen;
        }
        pen += advance;
    }
    pen
}

/// Width in pixels of `text` drawn with `style` (sum of advances and kerning). Equal to the
/// value [`draw_text`] returns.
pub fn measure(style: &TextStyle<'_>, text: &str) -> f32 {
    layout(style, text, &mut |_, _| true)
}

/// Where to cut a string so it fits a width, as computed by [`elide`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Elided {
    /// Byte length of the prefix of the text to keep.
    pub len: usize,
    /// Whether an ellipsis must follow the prefix.
    pub ellipsis: bool,
    /// Width of prefix plus ellipsis, in pixels.
    pub width: f32,
}

/// The ellipsis drawn by [`draw_text_elided`]: `…` if the font has it, else `...`.
fn ellipsis_str(font: &Font<'_>) -> &'static str {
    if font.glyph_index('…').is_some() { "…" } else { "..." }
}

/// Computes how much of `text` fits in `max_width` pixels, reserving room for an ellipsis
/// when the whole text does not fit.
pub fn elide(style: &TextStyle<'_>, text: &str, max_width: f32) -> Elided {
    let full = measure(style, text);
    if full <= max_width {
        return Elided { len: text.len(), ellipsis: false, width: full };
    }
    let ell = measure(style, ellipsis_str(style.font));
    let avail = max_width - ell;
    let mut len = 0;
    let mut width = 0.0;
    layout(style, text, &mut |byte, p| {
        if p.x + p.advance > avail {
            return false;
        }
        len = byte + text[byte..].chars().next().map_or(0, char::len_utf8);
        width = p.x + p.advance;
        true
    });
    // Drop trailing spaces before the ellipsis.
    let kept = text[..len].trim_end();
    if kept.len() != len {
        len = kept.len();
        width = measure(style, kept);
    }
    Elided { len, ellipsis: true, width: if avail < 0.0 { ell } else { width + ell } }
}

/// Draws `text` with its baseline starting at local `origin`, returning the advance width in
/// pixels. Glyphs come from (and are added to) `cache`.
pub fn draw_text(canvas: &mut Canvas<'_>, cache: &mut GlyphCache, style: &TextStyle<'_>, origin: Point, text: &str) -> f32 {
    draw_run(canvas, cache, style, origin.x as f32, origin.y, text)
}

/// Like [`draw_text`] but the pen starts at the fractional x `pen_x` (baseline `y`): for
/// drawing the visible tail of a long line at exactly the position it has in the whole line.
pub fn draw_text_at(canvas: &mut Canvas<'_>, cache: &mut GlyphCache, style: &TextStyle<'_>, pen_x: f32, y: i32, text: &str) -> f32 {
    if !pen_x.is_finite() {
        return 0.0;
    }
    draw_run(canvas, cache, style, pen_x, y, text)
}

/// Draws a run starting at fractional pen position `base_x` on baseline `y`.
fn draw_run(canvas: &mut Canvas<'_>, cache: &mut GlyphCache, style: &TextStyle<'_>, base_x: f32, y: i32, text: &str) -> f32 {
    let font = style.font;
    let size = style.size;
    let color = style.color;
    // Glyphs entirely outside the clip are skipped before touching the cache.
    let clip = canvas.clip();
    let lm = font.line_metrics(size);
    let (top, bottom) = (y as f32 - lm.ascent - 2.0, y as f32 + lm.descent + 2.0);
    if bottom < clip.y as f32 || top > clip.bottom() as f32 {
        return measure(style, text);
    }
    let cap = font.cap_height() as f32 * font.y_scale(size);
    let steps = SUBPIXEL_STEPS as f32;
    let lut = *cache.lut_for(color);
    let mut visible_end = true;
    let width = layout(style, text, &mut |_, p| {
        let x = base_x + p.x;
        if x > clip.right() as f32 + 1.0 {
            visible_end = false;
            return false;
        }
        if x + p.advance + 4.0 < clip.x as f32 {
            return true;
        }
        let fx = floor(x);
        let q = round((x - fx) * steps) as u32;
        let (xi, sub) = if q >= SUBPIXEL_STEPS { (fx as i32 + 1, 0) } else { (fx as i32, q) };
        match p.glyph {
            Some(g) => {
                if let Some(e) = cache.get(font, g, size, sub) {
                    let at = Point::new(xi + e.left, y + e.top);
                    canvas.fill_coverage_lut(&e.data, e.w as i32, e.h as i32, at, color, Some(&lut));
                }
            }
            None if p.advance >= 3.0 => {
                // Missing glyph: an outlined box of cap height.
                let h = (round(cap) as i32).max(3);
                let r = Rect::new(round(x + p.advance * 0.1) as i32, y - h, (p.advance * 0.8) as i32, h);
                canvas.stroke_rect(r, 1, color);
            }
            None => {}
        }
        true
    });
    if visible_end { width } else { measure(style, text) }
}

/// Draws the single glyph `glyph` of `style.font` with its pen at fractional local `x` on
/// baseline `y`, bypassing text layout (no kerning, no per-call metrics). This is the
/// primitive for grid renderers such as a terminal, which position every glyph themselves.
/// `oblique` slants the glyph (synthetic italic); slanted glyphs are cached separately.
pub fn draw_glyph(
    canvas: &mut Canvas<'_>,
    cache: &mut GlyphCache,
    style: &TextStyle<'_>,
    glyph: GlyphId,
    x: f32,
    y: i32,
    oblique: bool,
) {
    if !x.is_finite() {
        return;
    }
    let clip = canvas.clip();
    let size = style.size;
    // Cheap reject before touching the cache: glyphs stay within a few ems of the pen.
    let reach = 2.0 * size + 4.0;
    if x + reach < clip.x as f32
        || x - reach > clip.right() as f32
        || (y as f32) + reach < clip.y as f32
        || (y as f32) - reach > clip.bottom() as f32
    {
        return;
    }
    let steps = SUBPIXEL_STEPS as f32;
    let fx = floor(x);
    let q = round((x - fx) * steps) as u32;
    let (xi, sub) = if q >= SUBPIXEL_STEPS { (fx as i32 + 1, 0) } else { (fx as i32, q) };
    let lut = *cache.lut_for(style.color);
    let sub = if oblique { sub | OBLIQUE_BIT } else { sub };
    if let Some(e) = cache.get(style.font, glyph, size, sub) {
        let at = Point::new(xi + e.left, y + e.top);
        canvas.fill_coverage_lut(&e.data, e.w as i32, e.h as i32, at, style.color, Some(&lut));
    }
}

/// Flag in the cache key's sub-pixel field marking a slanted (synthetic oblique) glyph.
const OBLIQUE_BIT: u32 = 0x80;
/// Slant of synthetic oblique glyphs (horizontal offset per unit of height, ~11°).
const OBLIQUE_SHEAR: f32 = 0.2;

/// Draws `text` like [`draw_text`] but cut to `max_width` pixels with a trailing ellipsis if
/// it does not fit. Returns the drawn width.
pub fn draw_text_elided(
    canvas: &mut Canvas<'_>,
    cache: &mut GlyphCache,
    style: &TextStyle<'_>,
    origin: Point,
    text: &str,
    max_width: f32,
) -> f32 {
    let e = elide(style, text, max_width);
    if !e.ellipsis {
        return draw_text(canvas, cache, style, origin, text);
    }
    if e.width > max_width {
        return 0.0; // not even the ellipsis fits
    }
    let x = origin.x as f32;
    let w = draw_run(canvas, cache, style, x, origin.y, &text[..e.len]);
    w + draw_run(canvas, cache, style, x + w, origin.y, ellipsis_str(style.font))
}

/// Cache key: font identity, glyph, size (1/64 px) and sub-pixel step.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Key {
    font: u32,
    size: u32,
    glyph: u16,
    sub: u8,
}

impl Key {
    #[inline]
    fn hash(&self) -> u32 {
        let mut h = (self.font ^ self.size.rotate_left(16)) as u64;
        h ^= (self.glyph as u64) << 32 | (self.sub as u64) << 48;
        h = h.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        (h >> 32) as u32
    }
}

/// A cached glyph image.
struct Entry {
    key: Key,
    last_used: u32,
    left: i32,
    top: i32,
    w: u16,
    h: u16,
    data: Vec<u8>,
}

/// Bookkeeping cost charged per entry on top of its pixels.
const ENTRY_OVERHEAD: usize = 64;

/// Hit/miss counters of a [`GlyphCache`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Lookups served from the cache.
    pub hits: u64,
    /// Lookups that rasterized a glyph.
    pub misses: u64,
    /// Entries evicted to stay within the budget.
    pub evictions: u64,
}

/// A bounded cache of rasterized glyphs keyed by (font, glyph, size, sub-pixel offset).
///
/// Memory use is capped by a byte budget (pixels plus a fixed per-entry overhead); when full,
/// the least recently used glyphs are evicted. Once the working set is cached, drawing text
/// performs no rasterization and no allocation. One cache can serve any number of fonts.
pub struct GlyphCache {
    budget: usize,
    used: usize,
    tick: u32,
    entries: Vec<Option<Entry>>,
    free: Vec<u32>,
    /// Open-addressing table of `entry index + 1` (0 = empty), linear probing.
    table: Vec<u32>,
    live: usize,
    max_entries: usize,
    raster: Rasterizer,
    path: Path,
    stats: CacheStats,
    contrast: f32,
    /// Coverage remapping per text-luminance bucket (dark .. light).
    luts: [[u8; 256]; LUT_BUCKETS],
}

const LUT_BUCKETS: usize = 4;

/// Default for [`GlyphCache::set_text_contrast`].
pub const DEFAULT_TEXT_CONTRAST: f32 = 0.5;

fn build_luts(contrast: f32) -> [[u8; 256]; LUT_BUCKETS] {
    let mut luts = [[0u8; 256]; LUT_BUCKETS];
    for (b, lut) in luts.iter_mut().enumerate() {
        let lum = b as f32 / (LUT_BUCKETS - 1) as f32;
        // Dark text gets its coverage boosted (it looks thin when blended in sRGB space),
        // light text is thinned slightly (it looks heavy). k = 0 is the identity.
        let k = (contrast * (1.0 - lum * 7.0 / 6.0)).clamp(-0.9, 4.0);
        for (i, v) in lut.iter_mut().enumerate() {
            let c = i as f32 / 255.0;
            let m = c * (1.0 + k) / (1.0 + k * c);
            *v = (m * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
        }
    }
    luts
}

impl GlyphCache {
    /// A cache using at most about `budget_bytes` of glyph memory (at least 4 KiB).
    /// 256 KiB comfortably holds several UI fonts/sizes.
    pub fn new(budget_bytes: usize) -> GlyphCache {
        let budget = budget_bytes.max(4096);
        let max_entries = (budget / ENTRY_OVERHEAD).clamp(16, 1 << 16);
        let table_len = (max_entries * 2).next_power_of_two();
        GlyphCache {
            budget,
            used: 0,
            tick: 0,
            entries: Vec::new(),
            free: Vec::new(),
            table: vec![0; table_len],
            live: 0,
            max_entries,
            raster: Rasterizer::new(),
            path: Path::new(),
            stats: CacheStats::default(),
            contrast: DEFAULT_TEXT_CONTRAST,
            luts: build_luts(DEFAULT_TEXT_CONTRAST),
        }
    }

    /// Sets how strongly glyph coverage is adjusted for text color: dark text is emboldened
    /// and light text thinned slightly to compensate for blending in non-linear sRGB space.
    /// `0.0` draws raw coverage; the default is [`DEFAULT_TEXT_CONTRAST`].
    pub fn set_text_contrast(&mut self, contrast: f32) {
        let c = if contrast.is_finite() { contrast.clamp(0.0, 3.0) } else { 0.0 };
        self.contrast = c;
        self.luts = build_luts(c);
    }

    /// Coverage LUT for text of color `c`.
    fn lut_for(&self, c: Color) -> &[u8; 256] {
        let [r, g, b, _] = c.to_rgba();
        let lum = (54 * r as u32 + 183 * g as u32 + 19 * b as u32) / 256; // Rec. 709 weights
        &self.luts[((lum * (LUT_BUCKETS as u32 - 1) + 127) / 255) as usize]
    }

    /// Bytes currently charged against the budget.
    pub fn used_bytes(&self) -> usize {
        self.used
    }

    /// Number of cached glyphs.
    pub fn len(&self) -> usize {
        self.live
    }

    /// True if nothing is cached.
    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    /// Hit/miss/eviction counters.
    pub fn stats(&self) -> CacheStats {
        self.stats
    }

    /// Drops every cached glyph (keeps allocations of the table).
    pub fn clear(&mut self) {
        self.entries.clear();
        self.free.clear();
        self.table.fill(0);
        self.used = 0;
        self.live = 0;
    }

    fn find(&self, key: &Key) -> Option<usize> {
        let mask = self.table.len() - 1;
        let mut i = key.hash() as usize & mask;
        loop {
            let v = self.table[i];
            if v == 0 {
                return None;
            }
            if let Some(e) = &self.entries[v as usize - 1]
                && e.key == *key
            {
                return Some(i);
            }
            i = (i + 1) & mask;
        }
    }

    /// Removes the table slot `i` (backward-shift deletion keeps probe chains intact).
    fn remove_slot(&mut self, mut i: usize) {
        let mask = self.table.len() - 1;
        let idx = self.table[i] as usize - 1;
        if let Some(e) = self.entries[idx].take() {
            self.used -= e.data.len() + ENTRY_OVERHEAD;
            self.live -= 1;
            self.stats.evictions += 1;
        }
        self.free.push(idx as u32);
        self.table[i] = 0;
        let mut j = (i + 1) & mask;
        while self.table[j] != 0 {
            let home = match &self.entries[self.table[j] as usize - 1] {
                Some(e) => e.key.hash() as usize & mask,
                None => j,
            };
            // Move j back to i if its home is not cyclically within (i, j].
            let in_range = if i <= j { home > i && home <= j } else { home > i || home <= j };
            if !in_range {
                self.table[i] = self.table[j];
                self.table[j] = 0;
                i = j;
            }
            j = (j + 1) & mask;
        }
    }

    fn evict_lru(&mut self) {
        let mut best: Option<(u32, usize)> = None;
        for (ti, &v) in self.table.iter().enumerate() {
            if v == 0 {
                continue;
            }
            if let Some(e) = &self.entries[v as usize - 1] {
                let age = self.tick.wrapping_sub(e.last_used);
                if best.is_none_or(|(a, _)| age > a) {
                    best = Some((age, ti));
                }
            }
        }
        if let Some((_, ti)) = best {
            self.remove_slot(ti);
        }
    }

    /// Looks up (or rasterizes and inserts) a glyph. `sub` is the sub-pixel step
    /// (`0..SUBPIXEL_STEPS`), optionally with [`OBLIQUE_BIT`]. Returns `None` for empty glyphs.
    fn get(&mut self, font: &Font<'_>, glyph: GlyphId, size: f32, sub: u32) -> Option<&Entry> {
        self.tick = self.tick.wrapping_add(1);
        let key = Key { font: font.id(), size: (size * 64.0) as u32, glyph, sub: sub as u8 };
        if let Some(ti) = self.find(&key) {
            self.stats.hits += 1;
            let idx = self.table[ti] as usize - 1;
            let tick = self.tick;
            let e = self.entries[idx].as_mut()?;
            e.last_used = tick;
            return (e.w > 0).then_some(&*e);
        }
        self.stats.misses += 1;
        let bmp = font.rasterize_with(
            glyph,
            size,
            (sub & !OBLIQUE_BIT) as f32 / SUBPIXEL_STEPS as f32,
            if sub & OBLIQUE_BIT != 0 { OBLIQUE_SHEAR } else { 0.0 },
            &mut self.raster,
            &mut self.path,
        );
        let (left, top, w, h, data) = match bmp {
            Some(b) if b.mask.width() <= u16::MAX as i32 && b.mask.height() <= u16::MAX as i32 => {
                let (w, h) = (b.mask.width() as u16, b.mask.height() as u16);
                (b.left, b.top, w, h, b.mask.data().to_vec())
            }
            _ => (0, 0, 0, 0, Vec::new()),
        };
        let cost = data.len() + ENTRY_OVERHEAD;
        if cost > self.budget {
            return None; // larger than the whole cache: not cached, not drawn
        }
        while (self.used + cost > self.budget || self.live >= self.max_entries) && self.live > 0 {
            self.evict_lru();
        }
        let entry = Entry { key, last_used: self.tick, left, top, w, h, data };
        let idx = match self.free.pop() {
            Some(i) => {
                self.entries[i as usize] = Some(entry);
                i as usize
            }
            None => {
                self.entries.push(Some(entry));
                self.entries.len() - 1
            }
        };
        self.used += cost;
        self.live += 1;
        let mask = self.table.len() - 1;
        let mut ti = key.hash() as usize & mask;
        while self.table[ti] != 0 {
            ti = (ti + 1) & mask;
        }
        self.table[ti] = idx as u32 + 1;
        let e = self.entries[idx].as_ref()?;
        (e.w > 0).then_some(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static LATO: &[u8] = include_bytes!("../../../assets/fonts/Lato-Regular.ttf");

    #[test]
    fn cache_eviction_respects_budget() {
        let font = Font::from_bytes(LATO).unwrap();
        let mut cache = GlyphCache::new(8 * 1024);
        for size in [12.0f32, 24.0, 48.0] {
            for c in 'A'..='z' {
                let g = font.glyph_index(c).unwrap();
                let _ = cache.get(&font, g, size, 0);
                assert!(cache.used_bytes() <= 8 * 1024);
            }
        }
        assert!(cache.stats().evictions > 0);
        // Every remaining entry is still findable (probe chains intact after deletions).
        let live: Vec<Key> = cache.entries.iter().flatten().map(|e| e.key).collect();
        assert_eq!(live.len(), cache.len());
        for k in &live {
            assert!(cache.find(k).is_some());
        }
        // A hot glyph survives a stream of cold ones.
        let g = font.glyph_index('W').unwrap();
        let mut cache = GlyphCache::new(16 * 1024);
        for c in 'a'..='z' {
            let _ = cache.get(&font, g, 20.0, 0);
            let _ = cache.get(&font, font.glyph_index(c).unwrap(), 30.0, 1);
        }
        let misses = cache.stats().misses;
        let _ = cache.get(&font, g, 20.0, 0);
        assert_eq!(cache.stats().misses, misses);
    }

    #[test]
    fn steady_state_hits() {
        let font = Font::from_bytes(LATO).unwrap();
        let mut cache = GlyphCache::new(256 * 1024);
        let style = TextStyle::new(&font, 14.0, Color::BLACK);
        let mut s = crate::Surface::new(400, 40);
        let text = "The quick brown fox jumps over the lazy dog";
        let w1 = draw_text(&mut s.canvas(), &mut cache, &style, Point::new(2, 20), text);
        let misses = cache.stats().misses;
        let w2 = draw_text(&mut s.canvas(), &mut cache, &style, Point::new(2, 20), text);
        assert_eq!(cache.stats().misses, misses);
        assert_eq!(w1, w2);
        assert_eq!(w1, measure(&style, text));
    }

    #[test]
    fn draw_glyph_matches_draw_text_and_caches_oblique_separately() {
        let font = Font::from_bytes(LATO).unwrap();
        let mut cache = GlyphCache::new(256 * 1024);
        let style = TextStyle::new(&font, 16.0, Color::BLACK);
        let mut a = crate::Surface::new(40, 30);
        let mut b = crate::Surface::new(40, 30);
        draw_text(&mut a.canvas(), &mut cache, &style, Point::new(5, 20), "g");
        let g = font.glyph_index('g').unwrap();
        draw_glyph(&mut b.canvas(), &mut cache, &style, g, 5.0, 20, false);
        assert_eq!(a.pixels(), b.pixels());
        let mut c = crate::Surface::new(40, 30);
        draw_glyph(&mut c.canvas(), &mut cache, &style, g, 5.0, 20, true);
        assert_ne!(b.pixels(), c.pixels());
        assert!(c.pixels().iter().any(|&p| p != 0));
        let misses = cache.stats().misses;
        draw_glyph(&mut c.canvas(), &mut cache, &style, g, 5.0, 20, true);
        draw_glyph(&mut c.canvas(), &mut cache, &style, g, f32::NAN, 20, true);
        draw_glyph(&mut c.canvas(), &mut cache, &style, g, -1e9, 20, false);
        assert_eq!(cache.stats().misses, misses);
    }
}
