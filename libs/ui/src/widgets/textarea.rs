//! Multi-line text editor: word wrap or horizontal scrolling, optional line-number gutter,
//! current-line and search-match highlights, indentation helpers — built to stay fast on
//! megabyte documents.
//!
//! **Cost model.** The text is one `String` (an edit moves the tail: one `memmove`, ~50 µs
//! for 1 MiB). Visual rows live in a [`RowIndex`] (binary-search lookups, lazily shifted on
//! edits), so a keystroke re-wraps only the paragraph it touched. Painting is damage-driven:
//! typing repaints the changed row(s), a selection change the rows whose selection changed,
//! the caret blink only the caret; scrolling repaints the viewport. Without wrap, nothing is
//! measured to lay rows out, and long lines are drawn from their first visible character.

use alloc::string::String;
use alloc::vec::Vec;
use core::ops::Range;

use vibe_gfx::{draw_text, draw_text_at, measure, Color, Font, Point, Rect, Size, TextStyle};

use super::scroll::BAR_W;
use super::textfield::blink_on;
use super::{hover_mix, Action, ScrollBar, State, WCx, WEvent};
use crate::edit::EditBuffer;
use crate::event::{Key, Modifiers, MouseButton, Request};
use crate::indent;
use crate::math::{ceil, floor, iround};
use crate::node::WidgetId;
use crate::paint::{Painter, TextRole};
use crate::rows::{Row, RowIndex};
use crate::textlayout::{index_at, paragraph_breaks_cached, visible_span, KernCache};
use crate::theme::Theme;
use crate::ui::Ui;

const PAD_X: i32 = 12;
const PAD_Y: i32 = 9;
/// Room kept free for the scrollbar on the right.
const SCROLL_ROOM: i32 = 6;
/// Space on each side of the line numbers.
const GUTTER_PAD: i32 = 10;
/// Lines longer than this (bytes) are drawn from their first visible character.
const LONG_LINE: usize = 512;

/// Behaviour and looks of a [`text_area`](crate::Builder::text_area), read with
/// [`Ui::text_options`] and changed with [`Ui::set_text_options`] (or the builder methods).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextAreaOptions {
    /// Word wrap at the widget width (otherwise lines scroll horizontally).
    pub wrap: bool,
    /// A line-number gutter on the left.
    pub line_numbers: bool,
    /// Tint the row of the caret.
    pub highlight_line: bool,
    /// Text can be selected and copied but not changed.
    pub read_only: bool,
    /// Tab / Shift+Tab indent and outdent (selected lines, or soft tabs at the caret) and
    /// Enter keeps the indentation of the line, instead of Tab moving the focus.
    pub tab_indents: bool,
    /// Indent unit for `tab_indents`: `0` = a tab character, `n` = `n` spaces.
    pub indent_width: u8,
    /// No frame or focus border: for an editor that fills its window.
    pub plain: bool,
    /// Font size in pixels, overriding the theme's size for the text role.
    pub font_size: Option<f32>,
}

impl Default for TextAreaOptions {
    fn default() -> Self {
        TextAreaOptions {
            wrap: true,
            line_numbers: false,
            highlight_line: false,
            read_only: false,
            tab_indents: false,
            indent_width: 4,
            plain: false,
            font_size: None,
        }
    }
}

/// Where the caret is, from [`Ui::text_position`]. Lines and columns are 0-based; columns
/// count characters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextPosition {
    /// Logical line of the caret.
    pub line: usize,
    /// Characters between the start of the line and the caret.
    pub column: usize,
    /// Number of logical lines.
    pub lines: usize,
    /// Characters selected.
    pub selected_chars: usize,
    /// Byte offset of the caret.
    pub offset: usize,
}

/// Memory and size counters of a text area, from [`Ui::text_stats`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextStats {
    /// Bytes of text.
    pub bytes: usize,
    /// Capacity of the text buffer.
    pub capacity: usize,
    /// Visual rows.
    pub rows: usize,
    /// Bytes held by the row index.
    pub index_bytes: usize,
    /// Bytes held by the undo/redo history.
    pub history_bytes: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Metrics {
    lh: i32,
    /// Baseline below the top of a row.
    base: i32,
    gutter: i32,
    pad_x: i32,
    pad_y: i32,
    digit: f32,
    /// Advance of every glyph if the font is monospaced (`0.0` otherwise).
    mono: f32,
    /// Lengths at the theme's scale: scrollbar width, scrollbar room, caret width, gutter
    /// padding, frame inset.
    bar_w: i32,
    room: i32,
    caret_w: i32,
    gutter_pad: i32,
    inset: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DragMode {
    Char,
    Word(usize, usize),
    Line(usize, usize),
}

/// What the screen shows, compared before/after an event to find the damage.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Snap {
    sy: i32,
    sx: i32,
    caret: usize,
    anchor: usize,
    caret_row: usize,
    anchor_row: usize,
    line_row: usize,
    rows: usize,
    gutter: i32,
    content_w: i32,
    /// The caret blink phase restarts with input: the caret must be redrawn.
    blink: u64,
}

/// Horizontal scroll state and its overlay scrollbar along the bottom edge.
#[derive(Clone, Copy, Debug, Default)]
struct HBar {
    offset: i32,
    content: i32,
    viewport: i32,
    grab: Option<i32>,
    hot: bool,
    scale: crate::Scale,
}

impl HBar {
    fn max_offset(&self) -> i32 {
        (self.content - self.viewport).max(0)
    }
    fn set_offset(&mut self, v: i32) -> bool {
        let v = v.clamp(0, self.max_offset());
        let c = v != self.offset;
        self.offset = v;
        c
    }
    fn set_sizes(&mut self, content: i32, viewport: i32) {
        self.content = content.max(0);
        self.viewport = viewport.max(0);
        self.offset = self.offset.clamp(0, self.max_offset());
    }
    fn reveal(&mut self, lo: i32, hi: i32) -> bool {
        let mut o = self.offset;
        if hi > o + self.viewport {
            o = hi - self.viewport;
        }
        if lo < o {
            o = lo;
        }
        self.set_offset(o)
    }
    fn track(&self, r: Rect, left: i32) -> Rect {
        let (w, m) = (self.scale.px(BAR_W), self.scale.px(3));
        Rect::new(left + m, r.bottom() - w, (r.right() - w - left - 2 * m).max(0), w)
    }
    fn thumb(&self, r: Rect, left: i32) -> Option<Rect> {
        if self.content <= self.viewport || self.viewport <= 0 {
            return None;
        }
        let tr = self.track(r, left);
        let tw = ((tr.w as i64 * self.viewport as i64 / self.content as i64) as i32).clamp(self.scale.px(28).min(tr.w), tr.w);
        let tx = tr.x + ((tr.w - tw) as i64 * self.offset as i64 / self.max_offset().max(1) as i64) as i32;
        Some(Rect::new(tx, tr.y, tw, tr.h))
    }
    fn paint(&self, p: &mut Painter<'_, '_>, r: Rect, left: i32) {
        let Some(th) = self.thumb(r, left) else { return };
        let h = self.scale.px(if self.hot || self.grab.is_some() { 8 } else { 6 });
        let tr = Rect::new(th.x, th.bottom() - h - self.scale.px(3), th.w, h);
        let mut col = p.t.colors.scrollbar;
        if self.grab.is_some() {
            col = col.lerp(p.t.colors.text_dim, 120);
        }
        p.c.fill_rounded_rect(tr, h as f32 * 0.5, col);
    }
    fn drag(&mut self, r: Rect, left: i32, x: i32) -> bool {
        let (Some(g), Some(th)) = (self.grab, self.thumb(r, left)) else { return false };
        let tr = self.track(r, left);
        let range = (tr.w - th.w).max(1);
        let tx = (x - g - tr.x).clamp(0, range);
        self.set_offset((tx as i64 * self.max_offset() as i64 / range as i64) as i32)
    }
}

pub(crate) struct TextArea {
    pub buf: EditBuffer,
    pub placeholder: String,
    pub role: TextRole,
    pub blink_start: u64,
    pub bar: ScrollBar,
    pub opts: TextAreaOptions,
    pub autoscroll: Option<Point>,
    hbar: HBar,
    rows: RowIndex,
    scratch: Vec<Row>,
    kern: KernCache,
    /// Search highlights (sorted, disjoint byte ranges) and the emphasized one.
    hl: Vec<(u32, u32)>,
    hl_cur: Option<usize>,
    m: Metrics,
    wrap_w: i32,
    content_w: i32,
    want_x: Option<f32>,
    drag: Option<DragMode>,
    valid: bool,
    rect: Rect,
    /// Damage bookkeeping of the event being handled.
    full: bool,
    dirty: Option<(usize, usize, bool)>,
    reveal_pending: bool,
}

fn digits(mut n: usize) -> usize {
    let mut d = 1;
    while n >= 10 {
        n /= 10;
        d += 1;
    }
    d
}

fn line_start(text: &str, pos: usize) -> usize {
    text[..pos].rfind('\n').map_or(0, |i| i + 1)
}

fn line_end(text: &str, pos: usize) -> usize {
    memchr_nl(text.as_bytes(), pos, text.len()).unwrap_or(text.len())
}

/// First `\n` in `b[from..to]`.
#[inline]
fn memchr_nl(b: &[u8], from: usize, to: usize) -> Option<usize> {
    b[from..to].iter().position(|&c| c == b'\n').map(|i| from + i)
}

impl TextArea {
    pub fn new(text: &str, mono: bool) -> TextArea {
        TextArea {
            buf: EditBuffer::new(text, true),
            placeholder: String::new(),
            role: if mono { TextRole::Mono } else { TextRole::Body },
            blink_start: 0,
            bar: ScrollBar::default(),
            opts: TextAreaOptions::default(),
            autoscroll: None,
            hbar: HBar::default(),
            rows: RowIndex::default(),
            scratch: Vec::new(),
            kern: KernCache::default(),
            hl: Vec::new(),
            hl_cur: None,
            m: Metrics::default(),
            wrap_w: -1,
            content_w: 0,
            want_x: None,
            drag: None,
            valid: false,
            rect: Rect::EMPTY,
            full: false,
            dirty: None,
            reveal_pending: false,
        }
    }

    // ---- metrics and geometry --------------------------------------------------------------

    fn font(&self, t: &Theme) -> (&'static Font<'static>, f32) {
        let (f, s) = self.role.font(t);
        (f, self.opts.font_size.map_or(s, |v| t.pxf(v)))
    }

    fn style(&self, t: &Theme, c: Color) -> TextStyle<'static> {
        let (f, s) = self.font(t);
        TextStyle::new(f, s, c)
    }

    fn line_height(&self, t: &Theme) -> i32 {
        let (f, s) = self.font(t);
        let m = f.line_metrics(s);
        ceil(m.ascent + m.descent + m.line_gap).max(1.0) as i32
    }

    pub fn measure(&self, t: &Theme) -> Size {
        let (px, py) = if self.opts.plain { (8, 4) } else { (PAD_X, PAD_Y) };
        Size::new(t.px(320 + 2 * px - 2 * PAD_X), 6 * self.line_height(t) + 2 * t.px(py))
    }

    fn metrics(&self, t: &Theme, lines: usize) -> Metrics {
        let (f, s) = self.font(t);
        let lm = f.line_metrics(s);
        let lh = self.line_height(t);
        let st = TextStyle::new(f, s, Color::BLACK);
        let digit = measure(&st, "0");
        let gutter_pad = t.px(GUTTER_PAD);
        let gutter = if self.opts.line_numbers { ceil(digits(lines).max(3) as f32 * digit) as i32 + 2 * gutter_pad } else { 0 };
        let (wi, wm) = (measure(&st, "i"), measure(&st, "M"));
        let (pad_x, pad_y) = if self.opts.plain { (8, 4) } else { (PAD_X, PAD_Y) };
        Metrics {
            lh,
            base: iround((lh as f32 - (lm.ascent + lm.descent)) * 0.5 + lm.ascent),
            gutter,
            pad_x: t.px(pad_x),
            pad_y: t.px(pad_y),
            digit,
            mono: if wi == wm { wm } else { 0.0 },
            bar_w: t.px(BAR_W),
            room: t.px(SCROLL_ROOM),
            caret_w: t.px(2),
            gutter_pad,
            inset: t.px(2),
        }
    }

    /// Left edge of the text column (right of the gutter).
    fn col_x(&self) -> i32 {
        self.rect.x + self.m.gutter
    }

    /// Unscrolled x of the text start.
    fn text_x(&self) -> i32 {
        self.col_x() + self.m.pad_x
    }

    fn text_w(&self) -> i32 {
        (self.rect.w - self.m.gutter - 2 * self.m.pad_x - self.m.room).max(1)
    }

    fn top(&self) -> i32 {
        self.rect.y + self.m.pad_y - self.bar.offset
    }

    fn row_y(&self, k: usize) -> i32 {
        self.top() + k as i32 * self.m.lh
    }

    fn visible_rows(&self) -> i32 {
        ((self.rect.h - 2 * self.m.pad_y) / self.m.lh.max(1)).max(1)
    }

    pub fn invalidate(&mut self) {
        self.valid = false;
    }

    // ---- rows ------------------------------------------------------------------------------

    /// Rows of the paragraphs in `text[from..to]` (`from` a paragraph start, `to` a
    /// paragraph end), numbered from `line0`, appended to `out`. Returns the content width
    /// of the longest one without wrap (else 0).
    fn build_rows(&mut self, t: &Theme, from: usize, to: usize, line0: u32, out: &mut Vec<Row>) -> i32 {
        let st = self.style(t, Color::BLACK);
        let (wrap, w, mono) = (self.opts.wrap, self.wrap_w as f32, self.m.mono);
        let text = self.buf.text();
        let kern = &mut self.kern;
        let b = text.as_bytes();
        let mut widest = 0;
        let mut p = from;
        let mut line = line0;
        loop {
            let pe = memchr_nl(b, p, to).unwrap_or(to);
            if wrap {
                paragraph_breaks_cached(&st, Some(&mut *kern), &text[p..pe], w, &mut |s, e, n| {
                    out.push(Row { start: (p + s) as u32, end: (p + e) as u32, next: (p + n) as u32, line });
                });
            } else {
                out.push(Row { start: p as u32, end: pe as u32, next: pe as u32, line });
                widest = widest.max(line_w(mono, &st, &text[p..pe]));
            }
            if pe < b.len()
                && b[pe] == b'\n'
                && let Some(l) = out.last_mut()
            {
                l.next = pe as u32 + 1;
            }
            if pe >= to {
                break;
            }
            p = pe + 1;
            line += 1;
        }
        widest
    }

    fn rewrap_all(&mut self, t: &Theme) {
        // Rows are rebuilt from scratch: a pending change (e.g. from `set_text`) is moot.
        self.buf.take_change();
        let text = self.buf.text();
        let lines = text.bytes().filter(|&c| c == b'\n').count() + 1;
        self.m = self.metrics(t, lines);
        self.wrap_w = self.text_w();
        let mut v = core::mem::take(&mut self.scratch);
        v.clear();
        // Some slack so that the first new lines do not double the index.
        v.reserve(lines + lines / 16 + 16);
        let len = self.buf.text().len();
        self.content_w = self.build_rows(t, 0, len, 0, &mut v);
        self.rows.set(&mut v);
        self.scratch = v;
        self.valid = true;
        self.full = true;
        self.update_bars();
    }

    fn update_bars(&mut self) {
        let hroom = if self.opts.wrap { 0 } else { self.m.bar_w };
        self.bar.set_sizes(self.rows.len() as i32 * self.m.lh + 2 * self.m.pad_y + hroom, self.rect.h);
        if self.opts.wrap {
            self.hbar.set_sizes(0, 0);
        } else {
            let slack = self.bar.scale.px(16);
            self.hbar.set_sizes(self.content_w + 2 * self.m.pad_x + slack, self.rect.w - self.m.gutter - self.m.room);
        }
    }

    /// Scales the scroll offsets after a UI scale change (`k` maps old to new pixels).
    pub fn rescale_offsets(&mut self, k: impl Fn(i32) -> i32) {
        self.bar.offset = k(self.bar.offset);
        self.hbar.offset = k(self.hbar.offset);
    }

    pub fn arranged(&mut self, t: &Theme, r: Rect) {
        self.bar.scale = t.scale;
        self.hbar.scale = t.scale;
        let size_changed = r.size() != self.rect.size();
        self.rect = r;
        if !self.valid || self.rows.is_empty() {
            self.rewrap_all(t);
        } else {
            let m = self.metrics(t, self.rows.lines());
            if m != self.m || (self.opts.wrap && self.text_w() != self.wrap_w) {
                self.rewrap_all(t);
            } else {
                self.update_bars();
            }
        }
        if size_changed {
            self.full = true;
        }
        if self.reveal_pending {
            self.reveal_pending = false;
            self.reveal_caret(t);
        }
    }

    /// Brings the rows up to date with the buffer's last change (re-wrapping only the
    /// paragraphs it touched) and records the rows to repaint.
    fn sync(&mut self, t: &Theme) {
        let Some((s, oe, ne)) = self.buf.take_change() else { return };
        self.adjust_highlights(s, oe, ne);
        if !self.valid || self.rows.is_empty() || self.rect.is_empty() {
            self.valid = false;
            self.full = true;
            return;
        }
        let text = self.buf.text();
        let delta = ne as i64 - oe as i64;
        let ps = line_start(text, s.min(text.len()));
        let new_pe = line_end(text, ne.min(text.len()));
        let old_pe = (new_pe as i64 - delta) as usize;
        let first = self.rows.row_of_offset(ps);
        let last = self.rows.row_of_offset(old_pe) + 1;
        let line0 = self.rows.get(first).line;
        let old_lines = (self.rows.get(last - 1).line - line0) as i64;
        let old_count = self.rows.len();
        let old_total = self.rows.lines();
        let mut v = core::mem::take(&mut self.scratch);
        v.clear();
        let w = self.build_rows(t, ps, new_pe, line0, &mut v);
        let new_lines = (v.last().map_or(line0, |r| r.line) - line0) as i64;
        self.rows.replace(first, last, &v, delta, new_lines - old_lines);
        let n = v.len();
        self.scratch = v;
        self.content_w = self.content_w.max(w);
        if digits(self.rows.lines()).max(3) != digits(old_total).max(3) {
            // The gutter changed width (and with it the wrap width): start over.
            self.rewrap_all(t);
            return;
        }
        let moved = self.rows.len() != old_count || new_lines != old_lines;
        let d = (first, first + n, moved);
        self.dirty = Some(match self.dirty {
            None => d,
            Some((a, b, m)) => (a.min(d.0), b.max(d.1), m || d.2),
        });
        self.update_bars();
    }

    fn adjust_highlights(&mut self, s: usize, oe: usize, ne: usize) {
        if self.hl.is_empty() {
            return;
        }
        let (s, oe) = (s as u32, oe as u32);
        let delta = ne as i64 - oe as i64;
        let cur = self.hl_cur.and_then(|k| self.hl.get(k).copied());
        let mut out = 0;
        let mut new_cur = None;
        for k in 0..self.hl.len() {
            let (a, b) = self.hl[k];
            let h = if b <= s {
                Some((a, b))
            } else if a >= oe {
                Some(((a as i64 + delta) as u32, (b as i64 + delta) as u32))
            } else {
                None
            };
            if let Some(h) = h {
                if Some((a, b)) == cur {
                    new_cur = Some(out);
                }
                self.hl[out] = h;
                out += 1;
            }
        }
        self.hl.truncate(out);
        self.hl_cur = new_cur;
    }

    fn row_of(&self, pos: usize) -> usize {
        self.rows.row_of_offset(pos)
    }

    /// X of byte `pos` (in row `k`) from the text start, in pixels.
    fn x_in_row(&self, t: &Theme, k: usize, pos: usize) -> f32 {
        let r = self.rows.get(k);
        let end = pos.clamp(r.start as usize, r.next as usize);
        let s = &self.buf.text()[r.start as usize..end];
        measure(&self.style(t, Color::BLACK), s.trim_end_matches('\n'))
    }

    fn pos_in_row(&self, t: &Theme, k: usize, x: f32) -> usize {
        let r = self.rows.get(k);
        let s = &self.buf.text()[r.start as usize..r.end as usize];
        r.start as usize + index_at(&self.style(t, Color::BLACK), s, x)
    }

    fn pos_at(&self, t: &Theme, p: Point) -> usize {
        if self.rows.is_empty() {
            return 0;
        }
        let y = p.y - self.top();
        if y < 0 {
            return 0;
        }
        let k = (y / self.m.lh.max(1)) as usize;
        if k >= self.rows.len() {
            return self.buf.text().len();
        }
        self.pos_in_row(t, k, (p.x - self.text_x() + self.hbar.offset) as f32)
    }

    fn reveal_caret(&mut self, t: &Theme) {
        if !self.valid || self.rows.is_empty() {
            self.reveal_pending = true;
            return;
        }
        let lh = self.m.lh;
        let caret = self.buf.caret();
        let k = self.row_of(caret) as i32;
        let hroom = if self.opts.wrap { 0 } else { self.m.bar_w };
        self.bar.reveal(k * lh, (k + 1) * lh + 2 * self.m.pad_y + hroom);
        if !self.opts.wrap {
            let x = iround(self.x_in_row(t, k as usize, caret));
            let margin = (4.0 * self.m.digit.max(4.0)) as i32;
            let lo = (x - margin).max(0);
            self.hbar.reveal(lo, x + self.m.pad_x + 2 * margin.min(self.hbar.viewport / 3));
        }
    }

    // ---- painting --------------------------------------------------------------------------

    /// The caret's rectangle (what a blink changes).
    pub fn caret_rect(&self, t: &Theme) -> Option<Rect> {
        if !self.valid || self.rows.is_empty() {
            return None;
        }
        let caret = self.buf.caret();
        let k = self.row_of(caret);
        let x = self.text_x() - self.hbar.offset + iround(self.x_in_row(t, k, caret));
        Some(Rect::new(x, self.row_y(k), self.m.caret_w, self.m.lh).intersect(&self.text_clip(self.rect)))
    }

    fn text_clip(&self, r: Rect) -> Rect {
        let i = self.m.inset;
        let inner = if self.opts.plain { r } else { r.inset(i, i) };
        Rect::new(r.x + self.m.gutter, inner.y, (r.right() - self.m.gutter - r.x).max(0), inner.h).intersect(&inner)
    }

    pub fn paint(&self, p: &mut Painter<'_, '_>, r: Rect, s: State) {
        let c = p.t.colors;
        let active = s.focused && s.active;
        if self.opts.plain {
            p.c.fill_rect(r, if s.enabled { c.input } else { c.bg });
        } else if active {
            let i = p.t.px(2);
            p.c.fill_rounded_rect(r, p.t.radius, c.accent);
            p.c.fill_rounded_rect(r.inset(i, i), p.t.radius - p.t.pxf(1.5), c.input);
        } else {
            let border = if s.enabled { hover_mix(c.border_strong, c.text_dim, s.hover) } else { c.border };
            p.panel(r, p.t.radius, if s.enabled { c.input } else { c.bg }, border);
        }
        let saved = p.c.clip();
        let m = self.m;
        let inner = if self.opts.plain { r } else { r.inset(m.inset, m.inset) };
        p.c.intersect_clip(inner);
        let lh = m.lh.max(1);
        let gx = r.x + m.gutter;
        let l = p.t.line();
        if m.gutter > 0 {
            p.c.fill_rect(Rect::new(r.x, r.y, m.gutter - l, r.h), c.bg);
            p.c.fill_rect(Rect::new(gx - l, r.y, l, r.h), c.border);
        }
        let clip = p.c.clip();
        let tclip = self.text_clip(r).intersect(&clip);
        let top = r.y + m.pad_y - self.bar.offset;
        let tx = gx + m.pad_x - self.hbar.offset;
        let text = self.buf.text();
        let col = if s.enabled { c.text } else { c.text_disabled };
        let st = self.style(p.t, col);
        if text.is_empty() && !self.placeholder.is_empty() {
            p.c.set_clip(tclip);
            draw_text(p.c, p.glyphs, &self.style(p.t, c.text_dim), Point::new(tx, top + m.base), &self.placeholder);
        }
        if !self.valid || self.rows.is_empty() {
            p.c.set_clip(saved);
            return;
        }
        // One row of slack on each side: glyphs that overhang their row are redrawn too.
        let k1 = (((clip.bottom() - top + lh) / lh).max(0) as usize + 1).min(self.rows.len());
        let k0 = (((clip.y - top - lh).max(0) / lh) as usize).min(k1);
        let sel = self.buf.selection();
        let caret = self.buf.caret();
        let caret_row = self.row_of(caret);
        let caret_line = self.rows.get(caret_row).line;
        let line_tint = self.opts.highlight_line && sel.is_empty();
        let tint = c.text.fade(if p.t.dark { 16 } else { 11 });
        let (hl_all, hl_cur) = (c.warning.fade(if p.t.dark { 90 } else { 75 }), c.warning.fade(if p.t.dark { 190 } else { 170 }));
        let sel_fill = if active { c.accent_soft } else { c.control };
        let num_st = self.style(p.t, c.text_dim);
        let num_cur = self.style(p.t, c.text);
        let mut prev_line = if k0 > 0 { self.rows.get(k0 - 1).line as i64 } else { -1 };
        let mut hi = if k0 < k1 { self.hl.partition_point(|h| h.1 <= self.rows.get(k0).start) } else { 0 };
        for k in k0..k1 {
            let row = self.rows.get(k);
            let y = top + k as i32 * lh;
            let base = y + m.base;
            if m.gutter > 0 && row.line as i64 != prev_line {
                let mut buf = [0u8; 12];
                let num = fmt_u32(row.line + 1, &mut buf);
                let nst = if row.line == caret_line { &num_cur } else { &num_st };
                let w = measure(nst, num);
                p.c.set_clip(Rect::new(r.x, clip.y, m.gutter - l, clip.h).intersect(&clip));
                draw_text(p.c, p.glyphs, nst, Point::new(gx - m.gutter_pad - ceil(w) as i32, base), num);
            }
            prev_line = row.line as i64;
            p.c.set_clip(tclip);
            if line_tint && k == caret_row {
                p.c.fill_rect(Rect::new(gx, y, r.right() - gx, lh), tint);
            }
            let line = &text[row.start as usize..row.end as usize];
            let xa = |a: usize| measure(&st, &text[row.start as usize..a]);
            // Search highlights.
            let mut j = hi;
            while j < self.hl.len() && self.hl[j].0 < row.next.max(row.end + 1) {
                let (a, b) = self.hl[j];
                let (a, b) = (a.max(row.start) as usize, b.min(row.end) as usize);
                if a < b || (a == b && self.hl[j].1 > row.end) {
                    let (x0, x1) = (floor(xa(a)) as i32, ceil(xa(b)) as i32 + if self.hl[j].1 > row.end { p.t.px(5) } else { 0 });
                    let fill = if Some(j) == self.hl_cur { hl_cur } else { hl_all };
                    p.c.fill_rect(Rect::new(tx + x0, y, x1 - x0, lh), fill);
                }
                j += 1;
            }
            while hi < self.hl.len() && self.hl[hi].1 <= row.next {
                hi += 1;
            }
            // Selection.
            let a = sel.start.max(row.start as usize);
            let e = sel.end.min(row.end as usize);
            // The selection runs on past this row's break (newline or wrap spaces).
            let cont = sel.end > row.end as usize && sel.start <= row.end as usize && row.next > row.end;
            if a < e || cont {
                let x0 = floor(xa(a.min(row.end as usize))) as i32;
                let mut x1 = ceil(xa(e.max(a).min(row.end as usize))) as i32;
                if cont {
                    x1 += p.t.px(5);
                }
                p.c.fill_rect(Rect::new(tx + x0, y, x1 - x0, lh), sel_fill);
            }
            if !self.opts.wrap && line.len() > LONG_LINE {
                let sx = self.hbar.offset as f32;
                let slack = p.t.pxf(32.0);
                let (a, ax, b) = visible_span(&st, line, sx - slack, sx + r.w as f32 + slack);
                draw_text_at(p.c, p.glyphs, &st, (gx + m.pad_x) as f32 - sx + ax, base, &line[a..b]);
            } else {
                draw_text(p.c, p.glyphs, &st, Point::new(tx, base), line);
            }
        }
        p.c.set_clip(tclip);
        if active && blink_on(self.blink_start, p.now) {
            let x = iround(self.x_in_row(p.t, caret_row, caret));
            p.c.fill_rect(Rect::new(tx + x, top + caret_row as i32 * lh, m.caret_w, lh), c.accent);
        }
        p.c.set_clip(clip);
        self.bar.paint(p, r);
        self.hbar.paint(p, r, gx);
        p.c.set_clip(saved);
    }

    // ---- events ----------------------------------------------------------------------------

    fn snap(&self) -> Option<Snap> {
        if !self.valid || self.rows.is_empty() {
            return None;
        }
        let caret_row = self.row_of(self.buf.caret());
        Some(Snap {
            sy: self.bar.offset,
            sx: self.hbar.offset,
            caret: self.buf.caret(),
            anchor: self.buf.anchor(),
            caret_row,
            anchor_row: self.row_of(self.buf.anchor()),
            line_row: self.rows.row_of_line(self.rows.get(caret_row).line as usize),
            rows: self.rows.len(),
            gutter: self.m.gutter,
            content_w: self.content_w,
            blink: self.blink_start,
        })
    }

    /// Damages what changed between `s0` and now (rows, caret, selection, bars), or the
    /// whole widget when the view scrolled or was re-laid out.
    fn flush(&mut self, cx: &mut WCx<'_>, s0: Option<Snap>) {
        let full = core::mem::take(&mut self.full);
        let dirty = self.dirty.take();
        let (Some(s0), Some(s1)) = (s0, self.snap()) else {
            if self.valid {
                cx.repaint();
            } else {
                // Rows must be rebuilt: have the core lay this widget out again.
                cx.out.rearrange();
            }
            return;
        };
        if full || s0.sy != s1.sy || s0.sx != s1.sx || s0.gutter != s1.gutter {
            cx.repaint();
            return;
        }
        let r = self.rect;
        let lh = self.m.lh;
        let rows = |cx: &mut WCx<'_>, a: usize, b: usize| {
            let (a, b) = (a.min(b), a.max(b));
            let y0 = self.row_y(a).max(r.y);
            let y1 = if b == usize::MAX { r.bottom() } else { (self.row_y(b) + lh).min(r.bottom()) };
            if y1 > y0 {
                cx.damage(Rect::new(r.x, y0, r.w, y1 - y0));
            }
        };
        if let Some((a, b, moved)) = dirty {
            rows(cx, a, if moved { usize::MAX } else { b.saturating_sub(1).max(a) });
        }
        if dirty.is_some() || (s0.caret, s0.anchor, s0.blink) != (s1.caret, s1.anchor, s1.blink) {
            rows(cx, s0.caret_row, s1.caret_row);
            rows(cx, s0.anchor_row, s1.anchor_row);
            rows(cx, s0.line_row, s0.line_row);
            rows(cx, s1.line_row, s1.line_row);
        }
        if s0.rows != s1.rows || dirty.is_some_and(|d| d.2) {
            cx.damage(self.bar.track(r));
        }
        if s0.content_w != s1.content_w {
            cx.damage(self.hbar.track(r, r.x + self.m.gutter));
        }
    }

    fn touched(&mut self, cx: &mut WCx<'_>, keep_x: bool) {
        if !keep_x {
            self.want_x = None;
        }
        self.reveal_caret(cx.t);
        self.blink_start = cx.now;
        cx.out.reset_blink = true;
    }

    fn vertical(&mut self, t: &Theme, lines: isize, extend: bool) {
        if self.rows.is_empty() {
            return;
        }
        let k = self.row_of(self.buf.caret());
        let x = match self.want_x {
            Some(x) => x,
            None => self.x_in_row(t, k, self.buf.caret()),
        };
        self.want_x = Some(x);
        let target = k as isize + lines;
        let pos = if target < 0 {
            0
        } else if target as usize >= self.rows.len() {
            self.buf.text().len()
        } else {
            self.pos_in_row(t, target as usize, x)
        };
        self.buf.set_caret(pos, extend);
    }

    /// Applies an edit to the buffer and brings the rows up to date.
    fn edit(&mut self, t: &Theme, f: impl FnOnce(&mut EditBuffer) -> bool) -> bool {
        if self.opts.read_only {
            return false;
        }
        let changed = f(&mut self.buf);
        self.sync(t);
        changed
    }

    fn home(&mut self, extend: bool) {
        let caret = self.buf.caret();
        let k = self.row_of(caret);
        let row = self.rows.get(k);
        let first_of_line = k == 0 || self.rows.get(k - 1).line != row.line;
        let p = if first_of_line { indent::smart_home(self.buf.text(), caret) } else { row.start as usize };
        self.buf.set_caret(p, extend);
    }

    fn tab(&mut self, t: &Theme, outdent: bool) -> bool {
        let w = self.opts.indent_width;
        let (a, c) = (self.buf.anchor(), self.buf.caret());
        let sel = self.buf.selection();
        let text = self.buf.text();
        if outdent || indent::is_multiline(text, &sel) {
            let (edits, after) = if outdent { indent::outdent(text, a, c, w) } else { indent::indent(text, a, c, w) };
            let mut e: Vec<(Range<usize>, &str)> = edits.iter().map(|(r, s)| (r.clone(), s.as_str())).collect();
            self.edit(t, |b| b.edit_many(&mut e, after))
        } else {
            let s = indent::soft_tab(text, sel.start, w);
            self.edit(t, |b| b.insert(&s))
        }
    }

    fn key(&mut self, key: Key, mods: Modifiers, cx: &mut WCx<'_>) -> bool {
        let t = cx.t;
        let ext = mods.shift;
        let ro = self.opts.read_only;
        let page = (self.visible_rows() - 1).max(1) as isize;
        let mut keep_x = false;
        let edited = match key {
            Key::Left => {
                self.buf.move_left(mods.word(), ext);
                false
            }
            Key::Right => {
                self.buf.move_right(mods.word(), ext);
                false
            }
            Key::Up | Key::Down if mods.ctrl => {
                let d = if key == Key::Up { -self.m.lh } else { self.m.lh };
                self.bar.set_offset(self.bar.offset + d);
                return true;
            }
            Key::Up | Key::Down => {
                self.vertical(t, if key == Key::Up { -1 } else { 1 }, ext);
                keep_x = true;
                false
            }
            Key::PageUp | Key::PageDown => {
                let n = if key == Key::PageUp { -page } else { page };
                self.vertical(t, n, ext);
                self.bar.set_offset(self.bar.offset + n as i32 * self.m.lh);
                keep_x = true;
                false
            }
            Key::Home if mods.ctrl => {
                self.buf.set_caret(0, ext);
                false
            }
            Key::End if mods.ctrl => {
                self.buf.set_caret(self.buf.text().len(), ext);
                false
            }
            Key::Home => {
                if !self.rows.is_empty() {
                    self.home(ext);
                }
                false
            }
            Key::End => {
                if !self.rows.is_empty() {
                    let p = self.rows.get(self.row_of(self.buf.caret())).end;
                    self.buf.set_caret(p as usize, ext);
                }
                false
            }
            Key::Backspace => self.edit(t, |b| b.backspace(mods.word())),
            Key::Delete => self.edit(t, |b| b.delete(mods.word())),
            Key::Enter if !mods.ctrl && !mods.alt => {
                if ro {
                    return true;
                }
                let mut s = String::from("\n");
                if self.opts.tab_indents {
                    s.push_str(indent::auto_indent(self.buf.text(), self.buf.selection().start));
                }
                self.edit(t, |b| b.insert(&s))
            }
            Key::Tab if self.opts.tab_indents && !mods.ctrl && !mods.alt => {
                if ro {
                    return true;
                }
                self.tab(t, mods.shift)
            }
            Key::Char(ch) if mods.ctrl && !mods.alt => match ch {
                'a' => {
                    self.buf.select_all();
                    false
                }
                'c' | 'x' => {
                    if self.buf.has_selection() {
                        cx.request(Request::SetClipboard(String::from(self.buf.selected_text())));
                        ch == 'x' && self.edit(t, |b| b.delete_selection())
                    } else {
                        false
                    }
                }
                'v' => {
                    if !ro {
                        cx.request(Request::GetClipboard);
                    }
                    false
                }
                'z' | 'y' => {
                    let redo = ch == 'y' || mods.shift;
                    self.edit(t, |b| if redo { b.redo() } else { b.undo() })
                }
                _ => return false,
            },
            _ => return false,
        };
        if edited {
            cx.action(Action::Changed);
        }
        self.touched(cx, keep_x);
        true
    }

    fn extend_drag(&mut self, t: &Theme, pos: Point) {
        let i = self.pos_at(t, pos);
        match self.drag {
            Some(DragMode::Char) => self.buf.set_caret(i, true),
            Some(DragMode::Word(a, b)) => {
                let w = self.buf.word_at(i);
                if i < a {
                    self.buf.select(b..w.start)
                } else {
                    self.buf.select(a..w.end.max(b))
                }
            }
            Some(DragMode::Line(a, b)) => {
                let text = self.buf.text();
                let ls = line_start(text, i);
                let le = (line_end(text, i) + 1).min(text.len());
                if i < a {
                    self.buf.select(b..ls)
                } else {
                    self.buf.select(a..le.max(b))
                }
            }
            None => {}
        }
    }

    /// One autoscroll step while a drag selection is held outside the text (called every
    /// animation frame).
    pub fn tick(&mut self, t: &Theme) {
        let Some(p) = self.autoscroll else { return };
        let r = self.rect;
        let (lo, hi) = (t.px(4), t.px(80));
        let step = |d: i32| (d / 2).clamp(lo, hi);
        if p.y < r.y {
            self.bar.set_offset(self.bar.offset - step(r.y - p.y));
        } else if p.y >= r.bottom() {
            self.bar.set_offset(self.bar.offset + step(p.y - r.bottom() + 1));
        }
        if !self.opts.wrap {
            if p.x < self.col_x() {
                self.hbar.set_offset(self.hbar.offset - step(self.col_x() - p.x));
            } else if p.x >= r.right() {
                self.hbar.set_offset(self.hbar.offset + step(p.x - r.right() + 1));
            }
        }
        self.extend_drag(t, p);
    }

    pub fn event(&mut self, e: &WEvent<'_>, cx: &mut WCx<'_>) -> bool {
        let s0 = self.snap();
        self.full = false;
        self.dirty = None;
        let sel0 = (self.buf.caret(), self.buf.anchor());
        let handled = self.event_inner(e, cx);
        if (self.buf.caret(), self.buf.anchor()) != sel0 {
            cx.action(Action::Select(self.buf.caret()));
        }
        self.flush(cx, s0);
        handled
    }

    fn event_inner(&mut self, e: &WEvent<'_>, cx: &mut WCx<'_>) -> bool {
        let gx = self.rect.x + self.m.gutter;
        match *e {
            WEvent::Scroll { dx, dy } => {
                let mut used = false;
                if dy != 0 {
                    used |= self.bar.set_offset(self.bar.offset + dy);
                }
                if dx != 0 && !self.opts.wrap {
                    used |= self.hbar.set_offset(self.hbar.offset + dx);
                }
                return used;
            }
            WEvent::Down { pos, button: MouseButton::Left, .. }
                if self.hbar.thumb(cx.rect, gx).is_some() && self.hbar.track(cx.rect, gx).contains(pos) =>
            {
                let th = self.hbar.thumb(cx.rect, gx).unwrap_or(Rect::EMPTY);
                if th.contains(pos) {
                    self.hbar.grab = Some(pos.x - th.x);
                } else {
                    self.hbar.grab = Some(th.w / 2);
                    self.hbar.drag(cx.rect, gx, pos.x);
                }
                cx.damage(self.hbar.track(cx.rect, gx));
                return true;
            }
            WEvent::Move { pos, captured: true } if self.hbar.grab.is_some() => {
                self.hbar.drag(cx.rect, gx, pos.x);
                return true;
            }
            WEvent::Up { .. } if self.hbar.grab.is_some() => {
                self.hbar.grab = None;
                cx.damage(self.hbar.track(cx.rect, gx));
                return true;
            }
            _ => {}
        }
        if self.bar.event(e, cx.rect, cx).is_some() {
            return true;
        }
        if let WEvent::Move { pos, captured: false } = *e {
            let hot = self.hbar.thumb(cx.rect, gx).is_some() && self.hbar.track(cx.rect, gx).contains(pos);
            if hot != self.hbar.hot {
                self.hbar.hot = hot;
                cx.damage(self.hbar.track(cx.rect, gx));
            }
        }
        let t = cx.t;
        match *e {
            WEvent::Down { pos, button: MouseButton::Left, mods, clicks } => {
                let i = self.pos_at(t, pos);
                match clicks {
                    1 => {
                        self.buf.set_caret(i, mods.shift);
                        self.drag = Some(DragMode::Char);
                    }
                    2 => {
                        let w = self.buf.word_at(i);
                        self.buf.select(w.clone());
                        self.drag = Some(DragMode::Word(w.start, w.end));
                    }
                    _ => {
                        let text = self.buf.text();
                        let (a, b) = (line_start(text, i), (line_end(text, i) + 1).min(text.len()));
                        self.buf.select(a..b);
                        self.drag = Some(DragMode::Line(a, b));
                    }
                }
                self.touched(cx, false);
                true
            }
            WEvent::Down { pos, button: MouseButton::Right, .. } => {
                let i = self.pos_at(t, pos);
                if !self.buf.selection().contains(&i) {
                    self.buf.set_caret(i, false);
                    self.touched(cx, false);
                }
                cx.action(Action::Context(self.buf.caret()));
                true
            }
            WEvent::Move { pos, captured: true } if self.drag.is_some() => {
                let r = cx.rect;
                let outside = pos.y < r.y || pos.y >= r.bottom() || (!self.opts.wrap && (pos.x < gx || pos.x >= r.right()));
                if outside {
                    if self.autoscroll.is_none() {
                        cx.animate();
                    }
                    self.autoscroll = Some(pos);
                } else {
                    self.autoscroll = None;
                }
                self.extend_drag(t, pos);
                self.blink_start = cx.now;
                cx.out.reset_blink = true;
                if !outside {
                    self.reveal_caret(t);
                }
                true
            }
            WEvent::Up { .. } => {
                self.drag = None;
                self.autoscroll = None;
                true
            }
            WEvent::Key { key, mods } => self.key(key, mods, cx),
            WEvent::Text(ch) => {
                let mut s = [0u8; 4];
                let s = ch.encode_utf8(&mut s);
                if self.edit(t, |b| b.insert(s)) {
                    cx.action(Action::Changed);
                }
                self.touched(cx, false);
                true
            }
            WEvent::Paste(s) => {
                if self.edit(t, |b| b.insert(s)) {
                    cx.action(Action::Changed);
                }
                self.touched(cx, false);
                true
            }
            WEvent::Focus(on) => {
                if on {
                    self.blink_start = cx.now;
                    cx.out.reset_blink = true;
                } else {
                    // A dialog took over mid-drag: the release will not come here.
                    self.drag = None;
                    self.autoscroll = None;
                }
                self.full = true;
                true
            }
            WEvent::Leave => {
                if self.hbar.hot {
                    self.hbar.hot = false;
                    cx.damage(self.hbar.track(cx.rect, gx));
                }
                false
            }
            _ => false,
        }
    }

    // ---- app-facing operations (through `Ui`) ---------------------------------------------

    /// Selects `range` (anchor at its start, caret at its end) and scrolls to the caret; true
    /// if the rows must be laid out first (the reveal then happens at layout).
    pub(crate) fn select_and_reveal(&mut self, t: &Theme, range: Range<usize>) -> bool {
        self.buf.select(range);
        self.want_x = None;
        self.reveal_caret(t);
        !self.valid
    }

    fn position(&self) -> TextPosition {
        let text = self.buf.text();
        let caret = self.buf.caret();
        let ls = line_start(text, caret);
        let line = if self.valid && !self.rows.is_empty() {
            self.rows.get(self.row_of(caret)).line as usize
        } else {
            text[..caret].bytes().filter(|&c| c == b'\n').count()
        };
        let lines = if self.valid && !self.rows.is_empty() { self.rows.lines() } else { text.bytes().filter(|&c| c == b'\n').count() + 1 };
        TextPosition { line, column: text[ls..caret].chars().count(), lines, selected_chars: self.buf.selected_text().chars().count(), offset: caret }
    }

    fn line_offset(&self, line: usize) -> usize {
        if self.valid && !self.rows.is_empty() {
            let k = self.rows.row_of_line(line);
            let r = self.rows.get(k);
            if (r.line as usize) < line {
                return self.buf.text().len();
            }
            return r.start as usize;
        }
        let text = self.buf.text();
        let mut p = 0;
        for _ in 0..line {
            match memchr_nl(text.as_bytes(), p, text.len()) {
                Some(i) => p = i + 1,
                None => return text.len(),
            }
        }
        p
    }
}

/// Width of an unwrapped line (estimated from the character count for monospaced fonts:
/// it only sizes the horizontal scroll range).
fn line_w(mono: f32, st: &TextStyle<'_>, s: &str) -> i32 {
    if mono > 0.0 {
        let tabs = s.bytes().filter(|&c| c == b'\t').count();
        ceil((s.chars().count() + 3 * tabs) as f32 * mono) as i32
    } else {
        ceil(measure(st, s)) as i32
    }
}

/// Formats `n` in decimal into `buf` without the formatting machinery.
fn fmt_u32(mut n: u32, buf: &mut [u8; 12]) -> &str {
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    core::str::from_utf8(&buf[i..]).unwrap_or("")
}

impl<M: Clone + 'static> Ui<M> {
    fn area(&self, id: WidgetId) -> Option<&TextArea> {
        match &self.core.nodes[self.core.index(id)?].kind {
            crate::widgets::Kind::TextArea(a) => Some(a),
            _ => None,
        }
    }

    /// Runs `f` on a text area and repaints it (whole) if `f` returns true.
    fn with_area<R>(&mut self, id: WidgetId, f: impl FnOnce(&mut TextArea, &Theme) -> (R, bool)) -> Option<R> {
        let i = self.core.index(id)?;
        let t = self.core.theme;
        let crate::widgets::Kind::TextArea(a) = &mut self.core.nodes[i].kind else { return None };
        let (r, changed) = f(a, &t);
        let relayout = !a.valid;
        if relayout {
            self.core.rearrange(i);
        } else if changed {
            self.core.repaint(i);
        }
        Some(r)
    }

    /// Options of a text area (defaults for other widgets).
    pub fn text_options(&self, id: WidgetId) -> TextAreaOptions {
        self.area(id).map(|a| a.opts).unwrap_or_default()
    }

    /// Changes the options of a text area (wrap, line numbers, font size, ...); the text is
    /// laid out again if needed.
    pub fn set_text_options(&mut self, id: WidgetId, o: TextAreaOptions) {
        self.with_area(id, |a, _| {
            if a.opts == o {
                return ((), false);
            }
            let relayout =
                a.opts.wrap != o.wrap || a.opts.line_numbers != o.line_numbers || a.opts.font_size != o.font_size || a.opts.plain != o.plain;
            a.opts = o;
            if relayout {
                a.valid = false;
                a.hbar.offset = 0;
                a.reveal_pending = true;
            }
            ((), true)
        });
    }

    /// Replaces the text of a text area with `text` **verbatim** (control characters such as
    /// `\r` are kept, unlike [`Ui::set_text`]), caret at the start, undo history cleared,
    /// view scrolled to the top. Takes the string to avoid copying large documents.
    pub fn load_text(&mut self, id: WidgetId, text: String) {
        self.with_area(id, |a, _| {
            a.buf.load(text);
            a.buf.take_change();
            a.hl.clear();
            a.hl_cur = None;
            a.valid = false;
            a.bar.offset = 0;
            a.hbar.offset = 0;
            a.content_w = 0;
            ((), true)
        });
    }

    /// The selected byte range of a text area or text field (empty at the caret).
    pub fn text_selection(&self, id: WidgetId) -> Range<usize> {
        match self.core.index(id).map(|i| &self.core.nodes[i].kind) {
            Some(crate::widgets::Kind::TextArea(a)) => a.buf.selection(),
            Some(crate::widgets::Kind::TextField(f)) => f.buf.selection(),
            _ => 0..0,
        }
    }

    /// Replaces `range` of a text area with `text` as one undoable step (caret after it).
    pub fn replace_text(&mut self, id: WidgetId, range: Range<usize>, text: &str) -> bool {
        self.with_area(id, |a, t| {
            let c = a.buf.replace(range, text);
            a.sync(t);
            a.reveal_caret(t);
            (c, c)
        })
        .unwrap_or(false)
    }

    /// Replaces every range (sorted, disjoint) with `text` as **one** undoable step; the
    /// caret goes after the last replacement. Returns how many were replaced.
    pub fn replace_ranges(&mut self, id: WidgetId, ranges: &[Range<usize>], text: &str) -> usize {
        self.with_area(id, |a, t| {
            let mut edits: Vec<(Range<usize>, &str)> = ranges.iter().map(|r| (r.clone(), text)).collect();
            let shift: i64 = ranges.iter().map(|r| text.len() as i64 - r.len() as i64).sum();
            let end = ranges.last().map_or(0, |r| (r.end as i64 + shift) as usize);
            let c = a.buf.edit_many(&mut edits, end..end);
            a.sync(t);
            a.reveal_caret(t);
            (if c { ranges.len() } else { 0 }, c)
        })
        .unwrap_or(0)
    }

    /// Undoes (or with `redo`, redoes) the last edit of a text area. Returns false if there
    /// was nothing to do.
    pub fn text_undo(&mut self, id: WidgetId, redo: bool) -> bool {
        self.with_area(id, |a, t| {
            let c = if redo { a.buf.redo() } else { a.buf.undo() };
            a.sync(t);
            a.reveal_caret(t);
            (c, c)
        })
        .unwrap_or(false)
    }

    /// `(can undo, can redo)` for a text area.
    pub fn text_history(&self, id: WidgetId) -> (bool, bool) {
        self.area(id).map_or((false, false), |a| (a.buf.can_undo(), a.buf.can_redo()))
    }

    /// The text revision of a text area: changes with every edit, and undo/redo restore it.
    /// Store it when saving; the text is modified while it differs.
    pub fn text_revision(&self, id: WidgetId) -> u64 {
        self.area(id).map_or(0, |a| a.buf.revision())
    }

    /// Ends the current typing group, so that the next edit is a separate undo step (call it
    /// after saving).
    pub fn text_break_undo(&mut self, id: WidgetId) {
        self.with_area(id, |a, _| {
            a.buf.break_group();
            ((), false)
        });
    }

    /// Caret line/column, line count and selection size of a text area.
    pub fn text_position(&self, id: WidgetId) -> TextPosition {
        self.area(id).map(TextArea::position).unwrap_or_default()
    }

    /// Byte offset where logical line `line` (0-based) starts (the text length past the end).
    pub fn line_offset(&self, id: WidgetId, line: usize) -> usize {
        self.area(id).map_or(0, |a| a.line_offset(line))
    }

    /// Highlights byte ranges of a text area (search matches: sorted, disjoint); `current`
    /// (an index into `ranges`) is emphasized. Edits keep them in place (ranges touched by an
    /// edit disappear). An empty vector clears them.
    pub fn set_highlights(&mut self, id: WidgetId, ranges: &[Range<usize>], current: Option<usize>) {
        self.with_area(id, |a, _| {
            a.hl.clear();
            a.hl.extend(ranges.iter().map(|r| (r.start as u32, r.end as u32)));
            a.hl_cur = current.filter(|&c| c < ranges.len());
            ((), true)
        });
    }

    /// Size and memory counters of a text area.
    pub fn text_stats(&self, id: WidgetId) -> TextStats {
        self.area(id).map_or(TextStats::default(), |a| TextStats {
            bytes: a.buf.text().len(),
            capacity: a.buf.capacity(),
            rows: a.rows.len(),
            index_bytes: a.rows.heap_bytes() + a.scratch.capacity() * core::mem::size_of::<Row>(),
            history_bytes: a.buf.history_bytes(),
        })
    }
}
