//! The painter: turns the visible grid into pixels on a [`Canvas`], repainting only cells
//! whose look changed since the previous frame.
//!
//! The renderer keeps a *shadow* of what every cell on the canvas currently shows (resolved
//! colours, character, decorations, cursor). A frame resolves the rows that may have changed,
//! compares them against the shadow and repaints the differing spans. Every cell is painted
//! strictly inside its own rectangle (glyphs are clipped to it), so a repainted cell never
//! disturbs a neighbour and an incremental frame is pixel-identical to a full repaint.
//! Scrolling moves pixels with `copy_within` and shifts the shadow the same way.

use alloc::vec::Vec;

use vibe_gfx::{
    Canvas, Color, Font, GlyphCache, Path, Point, Rasterizer, Rect, Region, Size, TextStyle,
    Transform, draw_glyph,
};

use crate::boxdraw::{self, Shapes};
use crate::cell::*;
use crate::scheme::Scheme;
use crate::screen::{CursorShape, Screen, ScrollHint};

/// Cell geometry derived from the font, size and padding.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Metrics {
    pub size: f32,
    pub cw: i32,
    pub ch: i32,
    pub pad: i32,
    baseline: i32,
    /// Offset that centres a glyph advance in the (integer) cell width.
    glyph_dx: f32,
    ul_y: i32,
    strike_y: i32,
    /// Light line thickness.
    lt: i32,
}

impl Metrics {
    pub fn new(font: &Font<'_>, size: f32, pad: i32, line_height: f32) -> Metrics {
        let size = if size.is_finite() {
            size.clamp(4.0, 200.0)
        } else {
            14.0
        };
        let line_height = if line_height.is_finite() {
            line_height.clamp(0.8, 3.0)
        } else {
            1.0
        };
        let s = font.scale(size);
        let adv = font
            .glyph_index('0')
            .map_or(font.units_per_em() as f32 * 0.6, |g| font.advance(g) as f32)
            * s;
        let cw = (adv + 0.5) as i32;
        let lm = font.line_metrics(size);
        let h = (lm.ascent + lm.descent + lm.line_gap) * line_height;
        let ch = ((h + 0.5) as i32).max(4);
        let baseline = ((ch as f32 - (lm.ascent + lm.descent)) / 2.0 + lm.ascent + 0.5) as i32;
        let lt = ((size / 14.0 + 0.3) as i32).max(1);
        let ul_y = (baseline + ((lm.descent * 0.4 + 0.5) as i32).max(1)).min(ch - lt);
        let xh = font.x_height() as f32 * s;
        let strike_y = baseline - ((xh / 2.0 + 0.5) as i32);
        Metrics {
            size,
            cw: cw.max(2),
            ch,
            pad: pad.clamp(0, 200),
            baseline,
            glyph_dx: (cw as f32 - adv) / 2.0,
            ul_y,
            strike_y,
            lt,
        }
    }
}

/// What one cell shows. `c == INVALID` marks an unknown shadow cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PCell {
    c: u32,
    fg: u32,
    bg: u32,
    deco: u32,
}

const INVALID: PCell = PCell {
    c: u32::MAX,
    fg: 0,
    bg: 0,
    deco: 0,
};

const D_BOLD: u32 = 1;
const D_ITALIC: u32 = 2;
const D_UL1: u32 = 4;
const D_UL2: u32 = 8;
const D_STRIKE: u32 = 16;
const D_WIDE: u32 = 32;
const D_SPACER: u32 = 64;
const D_EXTRA: u32 = 128;
const D_CUR_BLOCK: u32 = 256;
const D_CUR_HOLLOW: u32 = 512;
const D_CUR_BAR: u32 = 1024;
const D_CUR_UNDER: u32 = 2048;

/// Everything about the frame that is not in the screen model.
pub(crate) struct Frame<'a> {
    pub scheme: &'a Scheme,
    /// Lines scrolled back into the scrollback (0 = following output).
    pub offset: usize,
    /// Selection as inclusive `((line id, col), (line id, col))`.
    pub selection: Option<((u64, usize), (u64, usize))>,
    /// Draw the cursor this frame (visible, in its blink-on phase).
    pub cursor_on: bool,
    pub cursor_shape: CursorShape,
    pub focused: bool,
    pub bold_is_bright: bool,
    /// Re-examine every row (selection / focus changed).
    pub force_all: bool,
}

pub(crate) struct Fonts {
    pub regular: Font<'static>,
    pub bold: Option<Font<'static>>,
}

pub(crate) struct Renderer {
    pub fonts: Fonts,
    pub m: Metrics,
    shadow: Vec<PCell>,
    invalid_row: Vec<bool>,
    cols: usize,
    rows: usize,
    canvas: Size,
    full: bool,
    last_top: u64,
    last_cursor: Option<usize>,
    last_reverse: bool,
    last_indicator: Option<(i32, i32)>,
    /// Pixel (0, 0) as left by the last frame: if the canvas no longer shows it, its pixels
    /// were replaced (e.g. a new surface) and everything is repainted.
    canary: Option<u32>,
    scratch: Row,
    line: Vec<PCell>,
    shapes: Shapes,
    raster: Rasterizer,
    path: Path,
}

impl Renderer {
    pub fn new(fonts: Fonts, m: Metrics) -> Renderer {
        Renderer {
            fonts,
            m,
            shadow: Vec::new(),
            invalid_row: Vec::new(),
            cols: 0,
            rows: 0,
            canvas: Size::new(-1, -1),
            full: true,
            last_top: 0,
            last_cursor: None,
            last_reverse: false,
            last_indicator: None,
            canary: None,
            scratch: Row::default(),
            line: Vec::new(),
            shapes: Shapes::new(),
            raster: Rasterizer::new(),
            path: Path::new(),
        }
    }

    /// Forces the next frame to repaint everything.
    pub fn invalidate(&mut self) {
        self.full = true;
    }

    /// Pixel rectangle of the cell grid.
    fn grid_rect(&self) -> Rect {
        Rect::new(
            self.m.pad,
            self.m.pad,
            self.cols as i32 * self.m.cw,
            self.rows as i32 * self.m.ch,
        )
    }

    /// Moves the painted rows `top..=bot` up by `n` (down if negative) and shifts the shadow.
    fn shift_rows(
        &mut self,
        cv: &mut Canvas<'_>,
        top: usize,
        bot: usize,
        n: i32,
        damage: &mut Region,
    ) {
        let h = (bot + 1 - top) as i32;
        let cols = self.cols;
        if n == 0 || bot >= self.rows || top > bot {
            return;
        }
        if n.abs() >= h {
            self.invalid_row[top..=bot].fill(true);
            return;
        }
        let g = self.grid_rect();
        let (cw, ch) = (g.w, self.m.ch);
        let k = n.unsigned_abs() as usize;
        if n > 0 {
            cv.copy_within(
                Rect::new(g.x, g.y + (top + k) as i32 * ch, cw, (h - n) * ch),
                Point::new(g.x, g.y + top as i32 * ch),
            );
            self.shadow
                .copy_within((top + k) * cols..(bot + 1) * cols, top * cols);
            self.invalid_row.copy_within(top + k..bot + 1, top);
            self.invalid_row[bot + 1 - k..=bot].fill(true);
        } else {
            cv.copy_within(
                Rect::new(g.x, g.y + top as i32 * ch, cw, (h + n) * ch),
                Point::new(g.x, g.y + (top + k) as i32 * ch),
            );
            self.shadow
                .copy_within(top * cols..(bot + 1 - k) * cols, (top + k) * cols);
            self.invalid_row.copy_within(top..bot + 1 - k, top + k);
            self.invalid_row[top..top + k].fill(true);
        }
        // Rows scrolled in from beyond the canvas edge were never fully painted.
        let canvas_bottom = self.canvas.h as i64;
        for v in top..=bot {
            let src = v as i64 + n as i64;
            if src >= top as i64
                && src <= bot as i64
                && g.y as i64 + (src + 1) * ch as i64 > canvas_bottom
            {
                self.invalid_row[v] = true;
                self.shadow[v * cols..(v + 1) * cols].fill(INVALID);
            }
        }
        if let Some(c) = self.last_cursor
            && (top..=bot).contains(&c)
        {
            let nc = c as i64 - n as i64;
            self.last_cursor = (nc >= top as i64 && nc <= bot as i64).then_some(nc as usize);
            self.invalid_row[c] = true; // the old position too, whatever moved there
        }
        damage.add(Rect::new(g.x, g.y + top as i32 * ch, g.w, h * ch));
    }

    /// Paints a frame; returns the damaged area.
    pub fn paint(
        &mut self,
        cv: &mut Canvas<'_>,
        cache: &mut GlyphCache,
        scr: &Screen,
        f: &Frame<'_>,
    ) -> Region {
        cv.reset_clip();
        let size = cv.size();
        let mut damage = Region::new();
        let (cols, rows) = (scr.cols, scr.rows);
        let hist_len = if scr.alt { 0 } else { scr.history.len() };
        let offset = f.offset.min(hist_len);
        let pushed = scr.history.pushed;
        let top_id = pushed - offset as u64;
        let reverse = scr.modes.reverse_video;
        let def_bg = if reverse { f.scheme.fg } else { f.scheme.bg };

        // Rows moved by a region scroll keep their dirty flags clear; if the scroll could not
        // be replayed on the pixels, every row must be compared.
        let mut hint_used = false;
        let full = self.full
            || size != self.canvas
            || cols != self.cols
            || rows != self.rows
            || reverse != self.last_reverse
            || cv.pixel(0, 0) != self.canary;
        if full {
            self.full = false;
            self.canvas = size;
            self.cols = cols;
            self.rows = rows;
            self.last_reverse = reverse;
            self.shadow.clear();
            self.shadow.resize(cols * rows, INVALID);
            self.invalid_row.clear();
            self.invalid_row.resize(rows, true);
            self.last_indicator = None;
            self.last_cursor = None;
            cv.fill_rect(cv.bounds(), def_bg);
            damage.add(cv.bounds());
        } else {
            let shift = top_id as i64 - self.last_top as i64;
            if shift != 0 {
                if shift.unsigned_abs() < rows as u64 {
                    self.shift_rows(cv, 0, rows - 1, shift as i32, &mut damage);
                } else {
                    self.invalid_row.fill(true);
                }
            } else if let ScrollHint::Region { top, bot, n } = scr.hint
                && offset == 0
            {
                self.shift_rows(cv, top, bot, n, &mut damage);
                hint_used = true;
            }
        }
        self.last_top = top_id;

        let check_all = full
            || f.force_all
            || scr.all_dirty
            || (scr.hint != ScrollHint::None && !hint_used)
            || offset != 0
            || f.selection.is_some();
        // Cursor position in view rows.
        let cursor_v = (scr.cur.y + offset < rows && f.cursor_on).then_some(scr.cur.y + offset);
        let grid = scr.grid();
        let mut scratch = core::mem::take(&mut self.scratch);
        for v in 0..rows {
            let line = hist_len - offset + v; // index in scrollback + screen
            let from_screen = line >= hist_len;
            let need = check_all
                || self.invalid_row[v]
                || (from_screen && grid.row(line - hist_len).dirty)
                || self.last_cursor == Some(v)
                || cursor_v == Some(v);
            if !need {
                continue;
            }
            let row: &Row = if from_screen {
                grid.row(line - hist_len)
            } else {
                crate::history::decode(scr.history.get(line), cols, &mut scratch);
                &scratch
            };
            let id = top_id + v as u64;
            let cur_x = if cursor_v == Some(v) {
                Some(scr.cur.x)
            } else {
                None
            };
            resolve_row(&mut self.line, row, cols, id, cur_x, f, reverse);
            self.invalid_row[v] = false;
            // Diff against the shadow.
            let base = v * cols;
            let old = &self.shadow[base..base + cols];
            let mut first = None;
            let mut last = 0;
            for x in 0..cols {
                let p = self.line[x];
                if p != old[x] || p.deco & D_EXTRA != 0 {
                    first.get_or_insert(x);
                    last = x;
                }
            }
            let Some(mut x0) = first else { continue };
            let mut x1 = last + 1;
            // Never split a wide character (old or new) between repainted and kept cells.
            if x0 > 0 && (self.line[x0].deco & D_SPACER != 0 || old[x0].deco & D_SPACER != 0) {
                x0 -= 1;
            }
            if x1 < cols && (self.line[x1 - 1].deco & D_WIDE != 0 || old[x1 - 1].deco & D_WIDE != 0)
            {
                x1 += 1;
            }
            let r = self.paint_span(cv, cache, f, row, v, x0, x1);
            self.shadow[base + x0..base + x1].copy_from_slice(&self.line[x0..x1]);
            damage.add(r);
        }
        self.scratch = scratch;
        self.last_cursor = cursor_v;

        // Scrollback position indicator, in the area right of the grid.
        let g = self.grid_rect();
        let strip = Rect::from_ltrb(g.right(), 0, size.w, size.h);
        // Indicator sizes follow the padding (8 px at 100 %: 3 px wide, 3 px margins), so
        // they grow with a host's UI scale.
        let (iw, im, ir) = (
            (self.m.pad * 3 / 8).max(3),
            (self.m.pad * 3 / 8).max(3),
            (self.m.pad / 4).max(2),
        );
        let ind = if offset > 0 && hist_len > 0 && strip.w > 0 {
            let track = (size.h - 2 * im).max(1);
            let total = (hist_len + rows) as i64;
            let th = ((track as i64 * rows as i64 / total) as i32).max(self.m.ch.min(track));
            let pos = ((track - th) as i64 * (hist_len - offset) as i64 / hist_len as i64) as i32;
            Some((im + pos, im + pos + th))
        } else {
            None
        };
        if ind != self.last_indicator && !strip.is_empty() {
            cv.fill_rect(strip, def_bg);
            if let Some((y0, y1)) = ind {
                let w = iw.min(strip.w);
                let x = size.w - w - ir.min(strip.w - w);
                cv.fill_rounded_rect(
                    Rect::new(x, y0, w, y1 - y0),
                    w as f32 / 2.0,
                    f.scheme.scrollbar,
                );
            }
            damage.add(strip);
            self.last_indicator = ind;
        }
        cv.reset_clip();
        self.canary = cv.pixel(0, 0);
        damage
    }

    /// Paints cells `x0..x1` of view row `v` from `self.line`; returns the painted rect.
    #[allow(clippy::too_many_arguments)]
    fn paint_span(
        &mut self,
        cv: &mut Canvas<'_>,
        cache: &mut GlyphCache,
        f: &Frame<'_>,
        row: &Row,
        v: usize,
        x0: usize,
        x1: usize,
    ) -> Rect {
        let m = self.m;
        let g = self.grid_rect();
        let y = g.y + v as i32 * m.ch;
        let cell_x = |x: usize| g.x + x as i32 * m.cw;
        let span = Rect::new(cell_x(x0), y, (x1 - x0) as i32 * m.cw, m.ch);
        cv.set_clip(span);
        // Backgrounds, in runs.
        let mut x = x0;
        while x < x1 {
            let bg = self.line[x].bg;
            let mut e = x + 1;
            while e < x1 && self.line[e].bg == bg {
                e += 1;
            }
            cv.fill_rect(
                Rect::new(cell_x(x), y, (e - x) as i32 * m.cw, m.ch),
                Color(bg),
            );
            x = e;
        }
        // Glyphs, decorations and cursor.
        for x in x0..x1 {
            let p = self.line[x];
            if p.deco & D_SPACER != 0 {
                continue;
            }
            let wide = p.deco & D_WIDE != 0 && x + 1 < self.cols;
            let w = if wide { 2 } else { 1 } * m.cw;
            let cell = Rect::new(cell_x(x), y, w, m.ch);
            cv.set_clip(cell);
            let fg = Color(p.fg);
            if p.c != 0 && p.c != ' ' as u32 {
                if boxdraw::handles(p.c) {
                    boxdraw::draw(cv, &mut self.shapes, cell, p.c, fg, Color(p.bg), m.lt);
                } else if let Some(ch) = char::from_u32(p.c) {
                    self.glyph(cv, cache, ch, p.deco, cell, fg);
                }
                if p.deco & D_EXTRA != 0 {
                    for mark in row.extras_at(x) {
                        self.glyph(cv, cache, mark, p.deco | D_EXTRA, cell, fg);
                    }
                }
            }
            if p.deco & (D_UL1 | D_UL2) != 0 {
                let uy = y + m.ul_y;
                match p.deco & (D_UL1 | D_UL2) {
                    D_UL1 => cv.fill_rect(Rect::new(cell.x, uy, w, m.lt), fg),
                    D_UL2 => {
                        let uy = uy.min(y + m.ch - 3 * m.lt);
                        cv.fill_rect(Rect::new(cell.x, uy, w, m.lt), fg);
                        cv.fill_rect(Rect::new(cell.x, uy + 2 * m.lt, w, m.lt), fg);
                    }
                    _ => self.curly(cv, cell, uy, fg),
                }
            }
            if p.deco & D_STRIKE != 0 {
                cv.fill_rect(Rect::new(cell.x, y + m.strike_y, w, m.lt), fg);
            }
            let cc = f.scheme.cursor;
            if p.deco & D_CUR_HOLLOW != 0 {
                cv.stroke_rect(cell, 1, cc);
            } else if p.deco & D_CUR_BAR != 0 {
                cv.fill_rect(Rect::new(cell.x, y, (m.lt * 2).max(2), m.ch), cc);
            } else if p.deco & D_CUR_UNDER != 0 {
                let t = (m.lt * 2).max(2);
                cv.fill_rect(Rect::new(cell.x, y + m.ch - t, w, t), cc);
            }
        }
        cv.reset_clip();
        span
    }

    fn glyph(
        &mut self,
        cv: &mut Canvas<'_>,
        cache: &mut GlyphCache,
        ch: char,
        deco: u32,
        cell: Rect,
        fg: Color,
    ) {
        let m = self.m;
        let reg = &self.fonts.regular;
        let font = match (&self.fonts.bold, deco & D_BOLD != 0) {
            (Some(b), true) => b,
            _ => reg,
        };
        let (font, gid) = match font.glyph_index(ch) {
            Some(g) => (font, g),
            None => match reg.glyph_index(ch) {
                Some(g) => (reg, g),
                None => {
                    if deco & D_EXTRA == 0 {
                        // Missing glyph: a hollow box.
                        let inset = (m.cw / 6).max(1);
                        let top = cell.y + m.baseline - (m.ch * 5 / 8);
                        let r = Rect::from_ltrb(
                            cell.x + inset,
                            top,
                            cell.right() - inset,
                            cell.y + m.baseline,
                        );
                        cv.stroke_rect(r, 1, fg);
                    }
                    return;
                }
            },
        };
        let adv = font.advance(gid) as f32 * font.scale(m.size);
        // Centre the advance in the cell (one or two cells wide).
        let dx = if deco & D_EXTRA != 0 {
            m.glyph_dx
        } else {
            (cell.w as f32 - adv) / 2.0
        };
        let style = TextStyle::new(font, m.size, fg);
        draw_glyph(
            cv,
            cache,
            &style,
            gid,
            cell.x as f32 + dx,
            cell.y + m.baseline,
            deco & D_ITALIC != 0,
        );
    }

    fn curly(&mut self, cv: &mut Canvas<'_>, cell: Rect, uy: i32, fg: Color) {
        let lt = self.m.lt as f32;
        let amp = 2.0 * lt;
        let y0 = (uy as f32 - lt + 0.5).min(cell.bottom() as f32 - amp - lt / 2.0);
        let period = (self.m.cw as f32 / 2.0).max(3.0);
        self.path.clear();
        let mut x = cell.x as f32 - period;
        self.path.move_to(x, y0);
        let mut up = true;
        while x < cell.right() as f32 + period {
            x += period / 2.0;
            self.path.line_to(x, if up { y0 + amp } else { y0 });
            up = !up;
        }
        // Waves of neighbouring cells line up because the phase is tied to absolute x.
        let phase = (cell.x as f32) % period;
        let xf = Transform::translate(-phase, 0.0);
        self.raster
            .stroke_path(cv, &self.path, &xf, self.m.lt as f32, fg);
    }
}

/// Resolves one row into painted-cell values.
fn resolve_row(
    out: &mut Vec<PCell>,
    row: &Row,
    cols: usize,
    id: u64,
    cur_x: Option<usize>,
    f: &Frame<'_>,
    reverse: bool,
) {
    let s = f.scheme;
    let (def_fg, def_bg) = if reverse { (s.bg, s.fg) } else { (s.fg, s.bg) };
    out.clear();
    let sel = f.selection.and_then(|((ai, ax), (bi, bx))| {
        if id < ai || id > bi {
            return None;
        }
        Some((
            if id == ai { ax } else { 0 },
            if id == bi { bx } else { usize::MAX },
        ))
    });
    let mut prev_wide = false;
    for x in 0..cols {
        let cell = row.cells.get(x).copied().unwrap_or_default();
        let fl = cell.c;
        let mut fgc = cell.fg;
        if fl & BOLD != 0
            && f.bold_is_bright
            && let PColor::Indexed(i @ 0..=7) = unpack(fgc)
        {
            fgc = indexed(i + 8);
        }
        let mut fg = s.resolve(fgc, def_fg);
        let mut bg = s.resolve(cell.bg, def_bg);
        if fl & INVERSE != 0 {
            core::mem::swap(&mut fg, &mut bg);
        }
        if fl & DIM != 0 {
            fg = fg.lerp(bg, 100);
        }
        let mut deco = 0;
        let mut c = fl & CHAR_MASK;
        if fl & SPACER != 0 {
            if prev_wide {
                deco |= D_SPACER;
            }
            c = 0;
        }
        prev_wide = fl & WIDE != 0;
        if prev_wide {
            deco |= D_WIDE;
        }
        if fl & HIDDEN != 0 {
            c = 0;
        }
        if fl & BOLD != 0 {
            deco |= D_BOLD;
        }
        if fl & ITALIC != 0 {
            deco |= D_ITALIC;
        }
        match fl & UL_MASK {
            UL_SINGLE => deco |= D_UL1,
            UL_DOUBLE => deco |= D_UL2,
            UL_MASK => deco |= D_UL1 | D_UL2,
            _ => {}
        }
        if fl & STRIKE != 0 {
            deco |= D_STRIKE;
        }
        if fl & EXTRA != 0 && c != 0 {
            deco |= D_EXTRA;
        }
        if let Some((a, b)) = sel
            && x >= a
            && x <= b
        {
            bg = s.selection;
            if fg == bg {
                fg = def_fg;
            }
        }
        out.push(PCell {
            c,
            fg: fg.0,
            bg: bg.0,
            deco,
        });
    }
    // Cursor (moved to the head if it sits on the second half of a wide character).
    if let Some(mut cx) = cur_x.filter(|&x| x < cols) {
        if out[cx].deco & D_SPACER != 0 && cx > 0 {
            cx -= 1;
        }
        let wide = out[cx].deco & D_WIDE != 0 && cx + 1 < cols;
        let n = if wide { 2 } else { 1 };
        for p in &mut out[cx..cx + n] {
            match (f.cursor_shape, f.focused) {
                (CursorShape::Block, true) => {
                    p.deco |= D_CUR_BLOCK;
                    p.bg = s.cursor.0;
                    p.fg = s.cursor_text.0;
                }
                (CursorShape::Block, false) => p.deco |= D_CUR_HOLLOW,
                (CursorShape::Bar, _) => p.deco |= D_CUR_BAR,
                (CursorShape::Underline, _) => p.deco |= D_CUR_UNDER,
            }
        }
    }
}
