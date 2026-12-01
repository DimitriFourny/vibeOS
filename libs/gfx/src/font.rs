//! TrueType font parsing: tables `head`, `maxp`, `hhea`, `hmtx`, `OS/2`, `cmap` (formats 4
//! and 12), `loca`, `glyf` (simple and composite glyphs) and `kern` (format 0).
//!
//! Every read is bounds-checked: malformed fonts produce a [`FontError`] at load time or an
//! empty glyph later, never a panic or an out-of-bounds read.

use alloc::vec::Vec;

use crate::geom::PointF;
use crate::mask::Mask;
use crate::math::round;
use crate::path::{Path, Rasterizer, Transform};

/// Index of a glyph inside a font (0 is the "missing glyph").
pub type GlyphId = u16;

/// Why a font could not be loaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontError {
    /// The data ends before a required structure.
    Truncated,
    /// Not a TrueType (`glyf`-flavoured) font; CFF/OpenType-PS fonts are not supported.
    Unsupported,
    /// A required table is missing.
    MissingTable([u8; 4]),
    /// A table has impossible contents.
    Malformed(&'static str),
}

impl core::fmt::Display for FontError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            FontError::Truncated => f.write_str("font data truncated"),
            FontError::Unsupported => f.write_str("unsupported font format"),
            FontError::MissingTable(t) => {
                write!(f, "missing table {}", core::str::from_utf8(t).unwrap_or("????"))
            }
            FontError::Malformed(w) => write!(f, "malformed font: {w}"),
        }
    }
}

#[inline]
fn rd_u8(d: &[u8], o: usize) -> Option<u8> {
    d.get(o).copied()
}
#[inline]
fn rd_u16(d: &[u8], o: usize) -> Option<u16> {
    let b = d.get(o..o.checked_add(2)?)?;
    Some(u16::from_be_bytes([b[0], b[1]]))
}
#[inline]
fn rd_i16(d: &[u8], o: usize) -> Option<i16> {
    rd_u16(d, o).map(|v| v as i16)
}
#[inline]
fn rd_u32(d: &[u8], o: usize) -> Option<u32> {
    let b = d.get(o..o.checked_add(4)?)?;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

/// Byte range of a table inside the font data.
#[derive(Clone, Copy, Debug, Default)]
struct Table {
    off: usize,
    len: usize,
}

impl Table {
    fn slice<'d>(&self, d: &'d [u8]) -> &'d [u8] {
        d.get(self.off..self.off + self.len).unwrap_or(&[])
    }
}

#[derive(Clone, Copy, Debug)]
enum CmapKind {
    Fmt4,
    Fmt12,
}

enum FontData<'a> {
    Borrowed(&'a [u8]),
    Owned(Vec<u8>),
}

/// Vertical metrics of a font at a given pixel size (all in pixels, positive numbers).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LineMetrics {
    /// Distance from the baseline to the top of the tallest glyphs.
    pub ascent: f32,
    /// Distance from the baseline down to the bottom of the deepest glyphs.
    pub descent: f32,
    /// Recommended extra space between lines.
    pub line_gap: f32,
}

impl LineMetrics {
    /// Recommended baseline-to-baseline distance (`ascent + descent + line_gap`).
    pub fn line_height(&self) -> f32 {
        self.ascent + self.descent + self.line_gap
    }

    /// Integer offset from the top of a line box to its baseline (`round(ascent)`), so that
    /// text laid out in pixel-aligned boxes gets a pixel-snapped baseline.
    pub fn baseline(&self) -> i32 {
        round(self.ascent) as i32
    }
}

/// Horizontal metrics of one glyph, in font units.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GlyphMetrics {
    /// Advance width.
    pub advance: u16,
    /// Left side bearing.
    pub lsb: i16,
    /// Bounding box `(x_min, y_min, x_max, y_max)` (y up), zero for empty glyphs.
    pub bbox: (i16, i16, i16, i16),
}

/// A rasterized glyph: an 8-bit coverage mask positioned relative to the pen.
#[derive(Clone, Debug)]
pub struct GlyphBitmap {
    /// Offset from the pen x position to the mask's left column.
    pub left: i32,
    /// Offset from the baseline to the mask's top row (negative = above the baseline).
    pub top: i32,
    /// Coverage.
    pub mask: Mask,
}

/// A parsed TrueType font. Cheap to query; holds the font bytes (borrowed or owned) and the
/// table offsets.
///
/// ```
/// # let bytes = include_bytes!("../../../assets/fonts/Lato-Regular.ttf");
/// let font = vibe_gfx::Font::from_bytes(bytes).unwrap();
/// let g = font.glyph_index('A').unwrap();
/// assert!(font.advance(g) > 0);
/// let m = font.line_metrics(14.0);
/// assert!(m.ascent > 10.0);
/// ```
pub struct Font<'a> {
    data: FontData<'a>,
    id: u32,
    upem: u16,
    num_glyphs: u16,
    loca_long: bool,
    loca: Table,
    glyf: Table,
    hmtx: Table,
    num_hmetrics: u16,
    cmap: Option<(Table, CmapKind)>,
    /// Offset and pair count of a format-0 horizontal kerning subtable.
    kern: Option<(usize, u16)>,
    ascent: i16,
    descent: i16,
    line_gap: i16,
    x_height: i16,
    cap_height: i16,
    ascii: [u16; 128],
}

/// Maximum nesting of composite glyphs.
const MAX_DEPTH: u32 = 8;
/// Maximum total number of components expanded for one glyph.
const MAX_COMPONENTS: u32 = 256;

impl<'a> Font<'a> {
    /// Parses a TrueType font from borrowed bytes.
    pub fn from_bytes(data: &'a [u8]) -> Result<Font<'a>, FontError> {
        Font::parse(FontData::Borrowed(data))
    }

    /// The raw font bytes.
    pub fn data(&self) -> &[u8] {
        match &self.data {
            FontData::Borrowed(d) => d,
            FontData::Owned(v) => v,
        }
    }

    fn parse(data: FontData<'a>) -> Result<Font<'a>, FontError> {
        let d: &[u8] = match &data {
            FontData::Borrowed(d) => d,
            FontData::Owned(v) => v,
        };
        let version = rd_u32(d, 0).ok_or(FontError::Truncated)?;
        match version {
            0x0001_0000 | 0x7472_7565 /* 'true' */ => {}
            _ => return Err(FontError::Unsupported),
        }
        let num_tables = rd_u16(d, 4).ok_or(FontError::Truncated)? as usize;
        let find = |tag: &[u8; 4]| -> Option<Table> {
            (0..num_tables).find_map(|i| {
                let rec = 12 + 16 * i;
                let t = d.get(rec..rec + 4)?;
                if t != tag {
                    return None;
                }
                let off = rd_u32(d, rec + 8)? as usize;
                let len = rd_u32(d, rec + 12)? as usize;
                (off.checked_add(len)? <= d.len()).then_some(Table { off, len })
            })
        };
        let need = |tag: &'static [u8; 4]| find(tag).ok_or(FontError::MissingTable(*tag));

        let head = need(b"head")?.slice(d);
        let upem = rd_u16(head, 18).ok_or(FontError::Truncated)?;
        if !(16..=16384).contains(&upem) {
            return Err(FontError::Malformed("unitsPerEm"));
        }
        let loca_long = rd_i16(head, 50).ok_or(FontError::Truncated)? != 0;
        let checksum = rd_u32(head, 8).unwrap_or(0);

        let maxp = need(b"maxp")?.slice(d);
        let num_glyphs = rd_u16(maxp, 4).ok_or(FontError::Truncated)?;
        if num_glyphs == 0 {
            return Err(FontError::Malformed("no glyphs"));
        }

        let hhea = need(b"hhea")?.slice(d);
        let ascent = rd_i16(hhea, 4).ok_or(FontError::Truncated)?;
        let descent = rd_i16(hhea, 6).ok_or(FontError::Truncated)?;
        let line_gap = rd_i16(hhea, 8).ok_or(FontError::Truncated)?;
        let num_hmetrics = rd_u16(hhea, 34).ok_or(FontError::Truncated)?;
        let hmtx = need(b"hmtx")?;
        if num_hmetrics == 0 || (num_hmetrics as usize) * 4 > hmtx.len {
            return Err(FontError::Malformed("hmtx"));
        }

        let loca = need(b"loca")?;
        let glyf = need(b"glyf")?;
        let entry = if loca_long { 4 } else { 2 };
        if loca.len < (num_glyphs as usize + 1) * entry {
            return Err(FontError::Malformed("loca"));
        }

        let mut x_height = 0;
        let mut cap_height = 0;
        if let Some(os2) = find(b"OS/2") {
            let os2 = os2.slice(d);
            if rd_u16(os2, 0).unwrap_or(0) >= 2 {
                x_height = rd_i16(os2, 86).unwrap_or(0);
                cap_height = rd_i16(os2, 88).unwrap_or(0);
            }
        }

        let cmap = find(b"cmap").and_then(|t| pick_cmap(d, t));
        let kern = find(b"kern").and_then(|t| parse_kern(d, t));

        let id = {
            // Identity for glyph caches: equal for identical font files, different otherwise
            // in practice.
            let mut h: u32 = 0x811c_9dc5;
            for v in [checksum, d.len() as u32, num_glyphs as u32, upem as u32, glyf.len as u32] {
                h = (h ^ v).wrapping_mul(0x0100_0193);
                h ^= h >> 15;
            }
            h
        };

        let mut font = Font {
            data,
            id,
            upem,
            num_glyphs,
            loca_long,
            loca,
            glyf,
            hmtx,
            num_hmetrics,
            cmap,
            kern,
            ascent,
            descent,
            line_gap,
            x_height,
            cap_height,
            ascii: [0; 128],
        };
        for c in 0..128u8 {
            font.ascii[c as usize] = font.lookup_cmap(c as u32);
        }
        if font.x_height <= 0 {
            font.x_height = font.glyph_index('x').map(|g| font.glyph_metrics(g).bbox.3).unwrap_or(0);
        }
        if font.cap_height <= 0 {
            font.cap_height = font.glyph_index('H').map(|g| font.glyph_metrics(g).bbox.3).unwrap_or(0);
        }
        Ok(font)
    }

    /// A stable identifier for this font's contents (used as glyph-cache key).
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Font design units per em.
    pub fn units_per_em(&self) -> u16 {
        self.upem
    }

    /// Number of glyphs.
    pub fn num_glyphs(&self) -> u16 {
        self.num_glyphs
    }

    /// Pixels per font unit at `size` pixels per em.
    #[inline]
    pub fn scale(&self, size: f32) -> f32 {
        size / self.upem as f32
    }

    /// Ascent/descent/line gap at `size` pixels per em (from `hhea`).
    pub fn line_metrics(&self, size: f32) -> LineMetrics {
        let s = self.scale(size);
        LineMetrics {
            ascent: self.ascent as f32 * s,
            descent: -(self.descent as f32) * s,
            line_gap: self.line_gap as f32 * s,
        }
    }

    /// x-height in font units (from `OS/2`, or measured from `x`).
    pub fn x_height(&self) -> i16 {
        self.x_height
    }

    /// Cap height in font units (from `OS/2`, or measured from `H`).
    pub fn cap_height(&self) -> i16 {
        self.cap_height
    }

    /// The glyph for `c`, or `None` if the font has no glyph for it.
    #[inline]
    pub fn glyph_index(&self, c: char) -> Option<GlyphId> {
        let cp = c as u32;
        let g = if cp < 128 { self.ascii[cp as usize] } else { self.lookup_cmap(cp) };
        (g != 0).then_some(g)
    }

    fn lookup_cmap(&self, cp: u32) -> GlyphId {
        let Some((t, kind)) = self.cmap else { return 0 };
        let d = t.slice(self.data());
        let g = match kind {
            CmapKind::Fmt4 => cmap4(d, cp),
            CmapKind::Fmt12 => cmap12(d, cp),
        }
        .unwrap_or(0);
        if g < self.num_glyphs { g } else { 0 }
    }

    /// Advance width of `g` in font units.
    #[inline]
    pub fn advance(&self, g: GlyphId) -> u16 {
        let h = self.hmtx.slice(self.data());
        let i = (g.min(self.num_hmetrics - 1)) as usize;
        rd_u16(h, i * 4).unwrap_or(0)
    }

    /// Advance, side bearing and bounding box of `g` (font units).
    pub fn glyph_metrics(&self, g: GlyphId) -> GlyphMetrics {
        let h = self.hmtx.slice(self.data());
        let lsb = if g < self.num_hmetrics {
            rd_i16(h, g as usize * 4 + 2)
        } else {
            rd_i16(h, self.num_hmetrics as usize * 4 + (g - self.num_hmetrics) as usize * 2)
        }
        .unwrap_or(0);
        let bbox = self
            .glyph_data(g)
            .and_then(|gd| Some((rd_i16(gd, 2)?, rd_i16(gd, 4)?, rd_i16(gd, 6)?, rd_i16(gd, 8)?)))
            .unwrap_or_default();
        GlyphMetrics { advance: self.advance(g), lsb, bbox }
    }

    /// Kerning adjustment between two glyphs in font units (0 without a `kern` table).
    pub fn kerning(&self, left: GlyphId, right: GlyphId) -> i16 {
        let Some((off, n)) = self.kern else { return 0 };
        let d = self.data();
        let key = (left as u32) << 16 | right as u32;
        let (mut lo, mut hi) = (0usize, n as usize);
        while lo < hi {
            let mid = (lo + hi) / 2;
            let rec = off + mid * 6;
            let Some(k) = rd_u32(d, rec) else { return 0 };
            if k == key {
                return rd_i16(d, rec + 4).unwrap_or(0);
            }
            if k < key {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        0
    }

    /// The raw `glyf` bytes of `g` (`None` for empty glyphs or bad offsets).
    fn glyph_data(&self, g: GlyphId) -> Option<&[u8]> {
        if g >= self.num_glyphs {
            return None;
        }
        let d = self.data();
        let loca = self.loca.slice(d);
        let i = g as usize;
        let (start, end) = if self.loca_long {
            (rd_u32(loca, i * 4)? as usize, rd_u32(loca, i * 4 + 4)? as usize)
        } else {
            (rd_u16(loca, i * 2)? as usize * 2, rd_u16(loca, i * 2 + 2)? as usize * 2)
        };
        if end <= start || end - start < 10 {
            return None;
        }
        self.glyf.slice(d).get(start..end)
    }

    /// Appends the outline of `g` to `path`, transformed by `xf` (font units → output).
    /// Returns `false` if the glyph is empty or malformed (the path may then hold a partial
    /// outline of earlier components, which is harmless to draw).
    pub fn outline(&self, g: GlyphId, xf: &Transform, path: &mut Path) -> bool {
        let mut budget = MAX_COMPONENTS;
        let mut scratch = Vec::new();
        self.outline_rec(g, xf, path, 0, &mut budget, &mut scratch).is_some()
    }

    fn outline_rec(
        &self,
        g: GlyphId,
        xf: &Transform,
        path: &mut Path,
        depth: u32,
        budget: &mut u32,
        pts: &mut Vec<(i16, i16, bool)>,
    ) -> Option<()> {
        let gd = self.glyph_data(g)?;
        let ncont = rd_i16(gd, 0)?;
        if ncont >= 0 {
            return simple_glyph(gd, ncont as usize, xf, path, pts);
        }
        if depth >= MAX_DEPTH {
            return None;
        }
        // Composite glyph.
        let mut o = 10;
        loop {
            if *budget == 0 {
                return None;
            }
            *budget -= 1;
            let flags = rd_u16(gd, o)?;
            let child = rd_u16(gd, o + 2)?;
            o += 4;
            let (a1, a2) = if flags & 0x0001 != 0 {
                let r = (rd_i16(gd, o)? as i32, rd_i16(gd, o + 2)? as i32);
                o += 4;
                r
            } else {
                let r = (rd_u8(gd, o)? as i8 as i32, rd_u8(gd, o + 1)? as i8 as i32);
                o += 2;
                r
            };
            let f2 = |v: i16| v as f32 / 16384.0;
            let (mut a, mut b, mut c, mut dd) = (1.0, 0.0, 0.0, 1.0);
            if flags & 0x0008 != 0 {
                a = f2(rd_i16(gd, o)?);
                dd = a;
                o += 2;
            } else if flags & 0x0040 != 0 {
                a = f2(rd_i16(gd, o)?);
                dd = f2(rd_i16(gd, o + 2)?);
                o += 4;
            } else if flags & 0x0080 != 0 {
                a = f2(rd_i16(gd, o)?);
                b = f2(rd_i16(gd, o + 2)?);
                c = f2(rd_i16(gd, o + 4)?);
                dd = f2(rd_i16(gd, o + 6)?);
                o += 8;
            }
            // Only offset-positioned components are supported; point matching (rare) is
            // treated as a zero offset.
            let (mut dx, mut dy) = if flags & 0x0002 != 0 { (a1 as f32, a2 as f32) } else { (0.0, 0.0) };
            if flags & 0x0800 != 0 && flags & 0x1000 == 0 {
                let (sx, sy) = (a * dx + c * dy, b * dx + dd * dy);
                dx = sx;
                dy = sy;
            }
            let local = Transform { sx: a, kx: c, ky: b, sy: dd, tx: dx, ty: dy };
            // A broken component is skipped; the others still render.
            let _ = self.outline_rec(child, &local.then(xf), path, depth + 1, budget, pts);
            if flags & 0x0020 == 0 {
                break;
            }
        }
        Some(())
    }

    /// Rasterizes glyph `g` at `size` pixels per em with the pen at `x_offset` (sub-pixel,
    /// `0.0..1.0`) on the baseline. Returns `None` for empty glyphs (e.g. space).
    pub fn rasterize(&self, g: GlyphId, size: f32, x_offset: f32) -> Option<GlyphBitmap> {
        self.rasterize_with(g, size, x_offset, 0.0, &mut Rasterizer::new(), &mut Path::new())
    }

    /// Rasterizes with an optional horizontal `shear` (synthetic oblique: x moves right by
    /// `shear` per unit of height, pivoting around half the x-height so the slanted glyph
    /// stays centred on its advance).
    pub(crate) fn rasterize_with(
        &self,
        g: GlyphId,
        size: f32,
        x_offset: f32,
        shear: f32,
        raster: &mut Rasterizer,
        path: &mut Path,
    ) -> Option<GlyphBitmap> {
        if !(size > 0.0 && size <= MAX_GLYPH_SIZE) || !x_offset.is_finite() || !shear.is_finite() {
            return None;
        }
        let s = self.scale(size);
        let sy = self.y_scale(size);
        let kx = shear * sy;
        let tx = x_offset - kx * self.x_height as f32 / 2.0;
        path.clear();
        if !self.outline(g, &Transform { sx: s, kx, ky: 0.0, sy: -sy, tx, ty: 0.0 }, path)
            && path.is_empty()
        {
            return None;
        }
        // Real glyphs fit within a few ems; anything larger is a corrupt outline that would
        // only waste time and memory.
        let (lo, hi) = path.bounds()?;
        let limit = 4.0 * size + 64.0;
        if !(hi.x - lo.x <= limit && hi.y - lo.y <= limit && lo.x.abs() <= limit && lo.y.abs() <= limit) {
            return None;
        }
        let (mask, at) = raster.fill_to_mask(path, &Transform::IDENTITY)?;
        Some(GlyphBitmap { left: at.x, top: at.y, mask })
    }

    /// Vertical scale used for rendering: at UI sizes the scale is nudged (by at most a few
    /// percent) so the x-height lands exactly on a pixel boundary, which keeps the tops of
    /// lowercase letters crisp without a hinting engine. Horizontal metrics are unaffected.
    pub(crate) fn y_scale(&self, size: f32) -> f32 {
        let s = self.scale(size);
        let xh = self.x_height as f32;
        if size > 40.0 || xh <= 0.0 {
            return s;
        }
        let px = xh * s;
        let snapped = round(px).max(1.0);
        let k = snapped / px;
        if (0.9..=1.1).contains(&k) { s * k } else { s }
    }
}

impl Font<'static> {
    /// Parses a TrueType font that takes ownership of its bytes.
    pub fn from_vec(data: Vec<u8>) -> Result<Font<'static>, FontError> {
        Font::parse(FontData::Owned(data))
    }
}

/// Largest pixel size [`Font::rasterize`] accepts.
pub const MAX_GLYPH_SIZE: f32 = 1024.0;

fn pick_cmap(d: &[u8], t: Table) -> Option<(Table, CmapKind)> {
    let c = t.slice(d);
    let n = rd_u16(c, 2)? as usize;
    let mut best: Option<(u8, Table, CmapKind)> = None;
    for i in 0..n {
        let rec = 4 + 8 * i;
        let (Some(plat), Some(enc), Some(off)) = (rd_u16(c, rec), rd_u16(c, rec + 2), rd_u32(c, rec + 4)) else {
            break;
        };
        let off = off as usize;
        let Some(fmt) = rd_u16(c, off) else { continue };
        let unicode = plat == 0 || (plat == 3 && (enc == 1 || enc == 10));
        if !unicode {
            continue;
        }
        let (rank, kind, len) = match fmt {
            12 => (2, CmapKind::Fmt12, rd_u32(c, off + 4)? as usize),
            4 => (1, CmapKind::Fmt4, rd_u16(c, off + 2)? as usize),
            _ => continue,
        };
        let avail = c.len().saturating_sub(off);
        let sub = Table { off: t.off + off, len: len.min(avail) };
        if best.as_ref().is_none_or(|b| rank > b.0) {
            best = Some((rank, sub, kind));
        }
    }
    best.map(|(_, t, k)| (t, k))
}

fn cmap4(d: &[u8], cp: u32) -> Option<u16> {
    if cp > 0xFFFF {
        return None;
    }
    let seg2 = rd_u16(d, 6)? as usize;
    let segs = seg2 / 2;
    let ends = 14;
    let starts = 16 + seg2;
    let deltas = 16 + 2 * seg2;
    let ranges = 16 + 3 * seg2;
    // Binary search the first segment whose end >= cp.
    let (mut lo, mut hi) = (0usize, segs);
    while lo < hi {
        let mid = (lo + hi) / 2;
        if (rd_u16(d, ends + mid * 2)? as u32) < cp {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo >= segs {
        return None;
    }
    let i = lo;
    let start = rd_u16(d, starts + i * 2)? as u32;
    if cp < start {
        return None;
    }
    let delta = rd_u16(d, deltas + i * 2)?;
    let ro_pos = ranges + i * 2;
    let ro = rd_u16(d, ro_pos)? as usize;
    if ro == 0 {
        return Some((cp as u16).wrapping_add(delta));
    }
    let addr = ro_pos + ro + 2 * (cp - start) as usize;
    let g = rd_u16(d, addr)?;
    if g == 0 { None } else { Some(g.wrapping_add(delta)) }
}

fn cmap12(d: &[u8], cp: u32) -> Option<u16> {
    let n = rd_u32(d, 12)? as usize;
    let n = n.min(d.len() / 12);
    let (mut lo, mut hi) = (0usize, n);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let rec = 16 + mid * 12;
        let start = rd_u32(d, rec)?;
        let end = rd_u32(d, rec + 4)?;
        if cp < start {
            hi = mid;
        } else if cp > end {
            lo = mid + 1;
        } else {
            let g = rd_u32(d, rec + 8)?.checked_add(cp - start)?;
            return u16::try_from(g).ok();
        }
    }
    None
}

fn parse_kern(d: &[u8], t: Table) -> Option<(usize, u16)> {
    let k = t.slice(d);
    if rd_u16(k, 0)? != 0 {
        return None; // Apple 'kern' (version 1.0) is not supported.
    }
    let n = rd_u16(k, 2)?;
    let mut o = 4usize;
    for _ in 0..n {
        let len = rd_u16(k, o + 2)? as usize;
        let cov = rd_u16(k, o + 4)?;
        let format = cov >> 8;
        // Horizontal, not minimum values, not cross-stream.
        if format == 0 && cov & 0x7 == 0x1 {
            let npairs = rd_u16(k, o + 6)?;
            let pairs = o + 14;
            let fit = (k.len().saturating_sub(pairs) / 6).min(npairs as usize) as u16;
            return Some((t.off + pairs, fit));
        }
        if len < 6 {
            return None;
        }
        o += len;
    }
    None
}

/// Decodes a simple glyph and appends its contours to `path`.
fn simple_glyph(
    gd: &[u8],
    ncont: usize,
    xf: &Transform,
    path: &mut Path,
    pts: &mut Vec<(i16, i16, bool)>,
) -> Option<()> {
    if ncont == 0 {
        return Some(());
    }
    let ends_off = 10;
    let last_end = rd_u16(gd, ends_off + (ncont - 1) * 2)? as usize;
    let npts = last_end + 1;
    let ins_len = rd_u16(gd, ends_off + ncont * 2)? as usize;
    let mut o = ends_off + ncont * 2 + 2 + ins_len;
    // Flags.
    pts.clear();
    pts.reserve(npts);
    let mut flags: Vec<u8> = Vec::with_capacity(npts);
    while flags.len() < npts {
        let f = rd_u8(gd, o)?;
        o += 1;
        flags.push(f);
        if f & 0x08 != 0 {
            let rep = rd_u8(gd, o)?;
            o += 1;
            for _ in 0..rep {
                if flags.len() >= npts {
                    break;
                }
                flags.push(f);
            }
        }
    }
    // X coordinates.
    let mut x: i32 = 0;
    for &f in &flags {
        if f & 0x02 != 0 {
            let v = rd_u8(gd, o)? as i32;
            o += 1;
            x += if f & 0x10 != 0 { v } else { -v };
        } else if f & 0x10 == 0 {
            x += rd_i16(gd, o)? as i32;
            o += 2;
        }
        pts.push((x as i16, 0, f & 0x01 != 0));
    }
    // Y coordinates.
    let mut y: i32 = 0;
    for (i, &f) in flags.iter().enumerate() {
        if f & 0x04 != 0 {
            let v = rd_u8(gd, o)? as i32;
            o += 1;
            y += if f & 0x20 != 0 { v } else { -v };
        } else if f & 0x20 == 0 {
            y += rd_i16(gd, o)? as i32;
            o += 2;
        }
        pts[i].1 = y as i16;
    }
    // Contours.
    let mut start = 0usize;
    for c in 0..ncont {
        let end = rd_u16(gd, ends_off + c * 2)? as usize;
        if end < start || end >= npts {
            return None;
        }
        emit_contour(&pts[start..=end], xf, path);
        start = end + 1;
    }
    Some(())
}

/// Converts one TrueType contour (on/off-curve quadratic points) to path commands.
fn emit_contour(c: &[(i16, i16, bool)], xf: &Transform, path: &mut Path) {
    let n = c.len();
    if n < 2 {
        return;
    }
    let p = |i: usize| xf.apply(PointF::new(c[i].0 as f32, c[i].1 as f32));
    let mid = |a: PointF, b: PointF| PointF::new((a.x + b.x) * 0.5, (a.y + b.y) * 0.5);
    let first_on = c.iter().position(|q| q.2);
    let (start, first) = match first_on {
        Some(i) => (p(i), i + 1),
        None => (mid(p(n - 1), p(0)), 0),
    };
    let count = if first_on.is_some() { n - 1 } else { n };
    path.move_to(start.x, start.y);
    let mut ctrl: Option<PointF> = None;
    for k in 0..count {
        let i = (first + k) % n;
        let q = p(i);
        if c[i].2 {
            match ctrl.take() {
                Some(cp) => path.quad_to(cp.x, cp.y, q.x, q.y),
                None => path.line_to(q.x, q.y),
            };
        } else {
            if let Some(cp) = ctrl {
                let m = mid(cp, q);
                path.quad_to(cp.x, cp.y, m.x, m.y);
            }
            ctrl = Some(q);
        }
    }
    match ctrl {
        Some(cp) => path.quad_to(cp.x, cp.y, start.x, start.y),
        None => path.line_to(start.x, start.y),
    };
    path.close();
}
