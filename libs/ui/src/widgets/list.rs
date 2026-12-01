//! Virtualized list view: only the visible rows are ever asked for or painted, so a list of
//! a million rows costs the same as one of twenty.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::any::Any;

use vibe_gfx::{Canvas, GlyphCache, Point, Rect, Size};

use super::{Action, ScrollBar, State, TextAlign, Tone, WCx, WEvent};
use crate::event::{Key, Modifiers, MouseButton};
use crate::icons::{Icon, IconCache};
use crate::math::ceil;
use crate::paint::{Painter, TextRole};
use crate::theme::Theme;

/// Maximum number of cells per row.
pub const MAX_CELLS: usize = 8;

/// The content of one row, filled by [`ListModel::row`]. Cells map to the list's columns in
/// order; the optional icon is drawn at the start of the first column.
pub struct Row<'a> {
    icon: Option<(Icon, Tone)>,
    cells: [(&'a str, Tone); MAX_CELLS],
    n: usize,
}

impl<'a> Row<'a> {
    fn new() -> Row<'a> {
        Row { icon: None, cells: [("", Tone::Normal); MAX_CELLS], n: 0 }
    }

    /// Sets the leading icon.
    pub fn icon(&mut self, icon: Icon, tone: Tone) -> &mut Self {
        self.icon = Some((icon, tone));
        self
    }

    /// Appends a cell in the normal text colour (first column) or dimmed (others).
    pub fn cell(&mut self, text: &'a str) -> &mut Self {
        let tone = if self.n == 0 { Tone::Normal } else { Tone::Dim };
        self.cell_tone(text, tone)
    }

    /// Appends a cell with an explicit tone.
    pub fn cell_tone(&mut self, text: &'a str, tone: Tone) -> &mut Self {
        if self.n < MAX_CELLS {
            self.cells[self.n] = (text, tone);
            self.n += 1;
        }
        self
    }
}

impl Default for Row<'_> {
    /// An empty row (to call [`ListModel::row`] outside a list, e.g. in model tests).
    fn default() -> Self {
        Row::new()
    }
}

/// Everything a custom row painter needs ([`ListModel::paint_row`]).
pub struct RowPaint<'p, 'c> {
    /// The window canvas (absolute coordinates, clipped to the row's visible part).
    pub canvas: &'p mut Canvas<'c>,
    /// The row rectangle.
    pub rect: Rect,
    /// The row is selected.
    pub selected: bool,
    /// The pointer is over the row.
    pub hovered: bool,
    /// The theme.
    pub theme: &'p Theme,
    /// Glyph cache for [`vibe_gfx::draw_text`].
    pub glyphs: &'p mut GlyphCache,
    /// Icon cache.
    pub icons: &'p mut IconCache,
}

/// The data behind a [`list`](crate::Builder::list). The list owns its model; get it back
/// with [`Ui::list_model`](crate::Ui::list_model) / [`Ui::list_model_mut`](crate::Ui::list_model_mut).
pub trait ListModel: Any {
    /// Number of rows.
    fn len(&self) -> usize;

    /// True if there are no rows.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Fills the cells of row `index` (only called for visible rows, while painting).
    fn row<'a>(&'a self, index: usize, row: &mut Row<'a>);

    /// Paints row `index` entirely by itself; return `false` (the default) to use
    /// [`ListModel::row`]'s cells. Selection and hover backgrounds are already drawn.
    fn paint_row(&self, _index: usize, _cx: &mut RowPaint<'_, '_>) -> bool {
        false
    }
}

impl ListModel for Vec<String> {
    fn len(&self) -> usize {
        Vec::len(self)
    }
    fn row<'a>(&'a self, index: usize, row: &mut Row<'a>) {
        row.cell(&self[index]);
    }
}

/// A column of a list view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    /// Header title.
    pub title: String,
    /// Fixed width in logical units (used when `flex == 0`).
    pub width: i32,
    /// Share of the remaining width.
    pub flex: u16,
    /// Text alignment of the cells.
    pub align: TextAlign,
}

impl Column {
    /// A column taking a share of the free width.
    pub fn flex(title: &str, weight: u16) -> Column {
        Column { title: String::from(title), width: 0, flex: weight.max(1), align: TextAlign::Left }
    }

    /// A fixed-width column.
    pub fn fixed(title: &str, width: i32) -> Column {
        Column { title: String::from(title), width, flex: 0, align: TextAlign::Left }
    }

    /// Right-aligns the cells (numbers, sizes).
    pub fn right(mut self) -> Column {
        self.align = TextAlign::Right;
        self
    }
}

const HEADER_H: i32 = 30;
const CELL_PAD: i32 = 12;

pub(crate) struct ListView {
    pub model: Box<dyn ListModel>,
    pub columns: Vec<Column>,
    pub header: bool,
    pub row_h: i32,
    /// Paint the surface colour behind the rows (off for lists inside sidebars).
    pub background: bool,
    pub bar: ScrollBar,
    /// Single selection; in multi-select mode, the cursor row (keyboard focus row).
    pub selected: Option<usize>,
    /// Multi-selection (Ctrl/Shift-click, Shift+arrows, Ctrl+A) enabled.
    pub multi: bool,
    /// Multi-select mode: bitset of the selected rows.
    marks: Vec<u64>,
    /// Multi-select mode: fixed end of Shift ranges.
    anchor: Option<usize>,
    /// Sort indicator: (column, descending), drawn in the header.
    pub sort: Option<(usize, bool)>,
    /// Header titles are clickable (`on_header_click`).
    pub header_clicks: bool,
    hovered: Option<usize>,
    hovered_header: Option<usize>,
    len: usize,
    rect: Rect,
    spans: Vec<(i32, i32)>,
    /// The UI scale of the last layout (geometry helpers without a theme use it).
    scale: crate::Scale,
}

impl ListView {
    pub fn new(model: Box<dyn ListModel>) -> ListView {
        let len = model.len();
        ListView {
            model,
            columns: alloc::vec![Column::flex("", 1)],
            header: false,
            row_h: 0,
            background: true,
            bar: ScrollBar::default(),
            selected: None,
            multi: false,
            marks: Vec::new(),
            anchor: None,
            sort: None,
            header_clicks: false,
            hovered: None,
            hovered_header: None,
            len,
            rect: Rect::EMPTY,
            spans: Vec::new(),
            scale: crate::Scale::ONE,
        }
    }

    pub fn measure(&self, t: &Theme) -> Size {
        Size::new(t.px(240), 6 * self.rh(t) + if self.header { t.px(HEADER_H) } else { 0 })
    }

    fn rh(&self, t: &Theme) -> i32 {
        if self.row_h > 0 { t.px(self.row_h) } else { t.row_height }
    }

    fn header_h(&self) -> i32 {
        self.scale.px(HEADER_H)
    }

    fn body(&self) -> Rect {
        let h = if self.header { self.header_h() } else { 0 };
        Rect::new(self.rect.x, self.rect.y + h, self.rect.w, (self.rect.h - h).max(0))
    }

    /// Called after the model changed (length, contents).
    pub fn model_changed(&mut self, t: &Theme) {
        self.sync_len();
        if self.selected.is_some_and(|s| s >= self.len) {
            self.selected = if self.len > 0 { Some(self.len - 1) } else { None };
        }
        self.hovered = None;
        let rh = self.rh(t);
        self.bar.set_sizes(self.len as i32 * rh, self.body().h);
    }

    pub fn arranged(&mut self, t: &Theme, r: Rect) {
        self.rect = r;
        self.scale = t.scale;
        self.bar.scale = t.scale;
        self.model_changed(t);
        // Column spans over the body width minus room for the scrollbar.
        let w = r.w - t.px(8);
        let fixed: i32 = self.columns.iter().filter(|c| c.flex == 0).map(|c| t.px(c.width)).sum();
        let flex: i32 = self.columns.iter().map(|c| c.flex as i32).sum();
        let free = (w - fixed).max(0);
        self.spans.clear();
        let (mut x, mut acc) = (0, 0);
        for c in &self.columns {
            let cw = if c.flex == 0 {
                t.px(c.width)
            } else {
                let prev = acc * free / flex.max(1);
                acc += c.flex as i32;
                acc * free / flex.max(1) - prev
            };
            self.spans.push((x, x + cw));
            x += cw;
        }
    }

    fn row_rect(&self, t: &Theme, i: usize) -> Rect {
        let b = self.body();
        let rh = self.rh(t);
        Rect::new(b.x, b.y + i as i32 * rh - self.bar.offset, b.w, rh)
    }

    fn row_at(&self, t: &Theme, p: Point) -> Option<usize> {
        let b = self.body();
        if !b.contains(p) {
            return None;
        }
        let i = ((p.y - b.y + self.bar.offset) / self.rh(t).max(1)) as usize;
        (i < self.len).then_some(i)
    }

    pub fn paint(&self, p: &mut Painter<'_, '_>, r: Rect, s: State) {
        let t = p.t;
        let c = t.colors;
        if self.background {
            p.c.fill_rect(r, c.surface);
        }
        let px = |v: i32| t.px(v);
        let (l, cp) = (t.line(), px(CELL_PAD));
        if self.header {
            let hr = Rect::new(r.x, r.y, r.w, px(HEADER_H));
            p.c.fill_rect(Rect::new(hr.x, hr.bottom() - l, hr.w, l), c.border);
            for (k, col) in self.columns.iter().enumerate() {
                let Some(&(a, b)) = self.spans.get(k) else { break };
                if self.hovered_header == Some(k) && s.enabled {
                    p.c.fill_rect(Rect::new(r.x + a, hr.y, b - a, hr.h - l), c.hover);
                }
                let mut cr = Rect::new(r.x + a + cp, hr.y, b - a - 2 * cp, hr.h - l);
                let sorted = self.sort.filter(|&(sk, _)| sk == k);
                let color = if sorted.is_some() { c.text } else { c.text_dim };
                if let Some((_, desc)) = sorted {
                    // The arrow sits on the side the cells are aligned to, the title next to it.
                    let icon = if desc { Icon::ChevronDown } else { Icon::ChevronUp };
                    let (iw, gap) = (px(12), px(4));
                    let tw = ceil(TextRole::Small.measure(t, &col.title)) as i32;
                    let ix = if col.align == TextAlign::Right {
                        let x = cr.right() - iw;
                        cr.w -= iw + gap;
                        x
                    } else {
                        (cr.x + tw + gap).min(cr.right() - iw)
                    };
                    p.icon(icon, Rect::new(ix, cr.y, iw, cr.h), iw, c.text_dim);
                }
                draw_cell(p, cr, &col.title, TextRole::Small, color, col.align);
            }
        }
        let body = self.body();
        let saved = p.c.clip();
        p.c.intersect_clip(body);
        let clip = p.c.clip();
        let rh = self.rh(t).max(1);
        let first = ((clip.y - body.y + self.bar.offset).max(0) / rh) as usize;
        let last = ((clip.bottom() - body.y + self.bar.offset + rh - 1) / rh).max(0) as usize;
        for i in first..last.min(self.len) {
            let rr = self.row_rect(t, i);
            let sel = self.is_selected(i);
            let hov = self.hovered == Some(i) && s.enabled;
            if sel {
                p.c.fill_rect(rr, c.accent_soft);
                let (three, six) = (px(3), px(6));
                p.c.fill_rounded_rect(Rect::new(rr.x + three, rr.y + six, three, rr.h - 2 * six), three as f32 * 0.5, c.accent);
            } else if hov {
                p.c.fill_rect(rr, c.hover);
            }
            if self.selected == Some(i) && s.focused && s.ring {
                p.c.stroke_rounded_rect(rr.inset(l, l), t.pxf(3.0), t.pxf(1.5), c.accent);
            }
            let mut rp = RowPaint { canvas: p.c, rect: rr, selected: sel, hovered: hov, theme: t, glyphs: p.glyphs, icons: p.icons };
            if self.model.paint_row(i, &mut rp) {
                continue;
            }
            let mut row = Row::new();
            self.model.row(i, &mut row);
            for k in 0..row.n.min(self.spans.len()) {
                let (a, b) = self.spans[k];
                let mut cr = Rect::new(rr.x + a + cp, rr.y, b - a - 2 * cp, rr.h);
                if k == 0
                    && let Some((icon, tone)) = row.icon
                {
                    let col = if s.enabled { tone.color(t) } else { c.text_disabled };
                    p.icon(icon, Rect::new(cr.x, cr.y, t.icon_size, cr.h), t.icon_size, col);
                    let g = t.icon_size + px(9);
                    cr = Rect::new(cr.x + g, cr.y, cr.w - g, cr.h);
                }
                let (text, tone) = row.cells[k];
                let col = if s.enabled { tone.color(t) } else { c.text_disabled };
                draw_cell(p, cr, text, TextRole::Body, col, self.columns[k].align);
            }
        }
        p.c.set_clip(saved);
        self.bar.paint(p, body);
    }

    /// The header cell under `p`, if titles are clickable.
    fn header_at(&self, p: Point) -> Option<usize> {
        let hr = Rect::new(self.rect.x, self.rect.y, self.rect.w, self.header_h());
        if !self.header || !self.header_clicks || !hr.contains(p) {
            return None;
        }
        self.spans.iter().position(|&(a, b)| p.x >= hr.x + a && p.x < hr.x + b)
    }

    fn damage_header(&self, cx: &mut WCx<'_>) {
        cx.damage(Rect::new(self.rect.x, self.rect.y, self.rect.w, self.header_h()));
    }

    /// On-screen rectangle of row `i` (clipped to the body), for damage.
    pub(crate) fn row_damage(&self, t: &Theme, i: usize) -> Rect {
        let r = self.row_rect(t, i).intersect(&self.body());
        // Off screen: nothing (an empty rect grown by one pixel is not empty).
        if r.is_empty() { Rect::EMPTY } else { r.outset(t.line()) }
    }

    /// Selects `index` without a message. Returns the damage: both rows, or `None` when
    /// the list scrolled (repaint all of it).
    pub(crate) fn set_selected(&mut self, t: &Theme, index: Option<usize>) -> Option<[Rect; 2]> {
        let old = self.selected;
        if self.multi {
            // Two-row damage holds only if at most the old cursor row was selected.
            let simple = self.single_mark().is_some_and(|m| m.is_none() || m == old);
            self.set_selection(index.as_slice());
            if !simple {
                return None;
            }
        }
        self.selected = index;
        let rh = self.rh(t);
        if let Some(k) = index
            && self.bar.reveal(k as i32 * rh, (k as i32 + 1) * rh)
        {
            return None;
        }
        let r = |i: Option<usize>| i.map_or(Rect::EMPTY, |i| self.row_damage(t, i));
        Some([r(old), r(index)])
    }

    /// Called after the model changed without changing its length; false if it did.
    pub(crate) fn same_len(&self) -> bool {
        self.model.len() == self.len
    }

    fn damage_row(&self, cx: &mut WCx<'_>, i: Option<usize>) {
        if let Some(i) = i {
            let r = self.row_rect(cx.t, i).intersect(&self.body());
            cx.damage(r.outset(cx.t.line()));
        }
    }

    fn select(&mut self, i: usize, cx: &mut WCx<'_>) {
        if self.len == 0 {
            return;
        }
        let i = i.min(self.len - 1);
        if self.selected != Some(i) {
            self.damage_row(cx, self.selected);
            self.selected = Some(i);
            self.damage_row(cx, Some(i));
            cx.action(Action::Select(i));
        }
        let rh = self.rh(cx.t);
        if self.bar.reveal(i as i32 * rh, (i as i32 + 1) * rh) {
            cx.repaint();
        }
    }

    pub fn event(&mut self, e: &WEvent<'_>, cx: &mut WCx<'_>) -> bool {
        let body = self.body();
        if let Some(changed) = self.bar.event(e, body, cx) {
            if changed {
                self.hovered = None;
                cx.repaint();
            }
            return true;
        }
        match *e {
            WEvent::Move { pos, .. } => {
                let hh = self.header_at(pos);
                if hh != self.hovered_header {
                    self.hovered_header = hh;
                    self.damage_header(cx);
                }
                let h = self.row_at(cx.t, pos);
                if h != self.hovered {
                    self.damage_row(cx, self.hovered);
                    self.damage_row(cx, h);
                    self.hovered = h;
                }
                true
            }
            WEvent::Leave => {
                let h = self.hovered.take();
                self.damage_row(cx, h);
                if self.hovered_header.take().is_some() {
                    self.damage_header(cx);
                }
                true
            }
            WEvent::Down { pos, button, mods, clicks } => {
                if button == MouseButton::Left
                    && let Some(k) = self.header_at(pos)
                {
                    cx.action(Action::HeaderClick(k));
                } else if self.multi {
                    self.multi_down(pos, button, mods, clicks, cx);
                } else if let Some(i) = self.row_at(cx.t, pos) {
                    self.select(i, cx);
                    match button {
                        MouseButton::Left if clicks == 2 => cx.action(Action::Activate(i)),
                        MouseButton::Right => cx.action(Action::Context(i)),
                        _ => {}
                    }
                }
                true
            }
            WEvent::Up { .. } => true,
            WEvent::Key { key, mods } => {
                if self.multi && self.multi_key(key, mods, cx) {
                    return true;
                }
                let page = (body.h / self.rh(cx.t).max(1)).max(1) as usize;
                let cur = self.selected;
                let i = match (key, cur) {
                    // Alt/Ctrl+Enter are left to the window (e.g. "Properties").
                    (Key::Enter, Some(i)) if !mods.alt && !mods.ctrl => {
                        cx.action(Action::Activate(i));
                        return true;
                    }
                    (Key::Down, None) | (Key::Home, _) => 0,
                    (Key::Up, None) => 0,
                    (Key::Down, Some(i)) => i + 1,
                    (Key::Up, Some(i)) => i.saturating_sub(1),
                    (Key::PageDown, c) => c.unwrap_or(0) + page,
                    (Key::PageUp, c) => c.unwrap_or(0).saturating_sub(page),
                    (Key::End, _) => self.len.saturating_sub(1),
                    _ => return false,
                };
                if self.multi {
                    self.move_cursor(i, mods, cx);
                } else {
                    self.select(i, cx);
                }
                true
            }
            WEvent::Focus(_) => {
                self.damage_row(cx, self.selected);
                true
            }
            _ => false,
        }
    }

    // --- multi-selection --------------------------------------------------------------------

    /// Keeps the row count and the selection bitset in step with the model.
    pub fn sync_len(&mut self) {
        self.len = self.model.len();
        let words = self.len.div_ceil(64);
        if self.marks.len() != words {
            self.marks.resize(words, 0);
        }
        if let Some(last) = self.marks.last_mut()
            && !self.len.is_multiple_of(64)
        {
            *last &= (1u64 << (self.len % 64)) - 1;
        }
        if self.anchor.is_some_and(|a| a >= self.len) {
            self.anchor = None;
        }
    }

    /// Whether row `i` is drawn selected.
    pub fn is_selected(&self, i: usize) -> bool {
        if self.multi {
            self.marks.get(i / 64).is_some_and(|w| w & (1 << (i % 64)) != 0)
        } else {
            self.selected == Some(i)
        }
    }

    fn mark(&mut self, i: usize, on: bool) {
        if let Some(w) = self.marks.get_mut(i / 64) {
            if on {
                *w |= 1 << (i % 64);
            } else {
                *w &= !(1 << (i % 64));
            }
        }
    }

    /// `Some(None)`: nothing selected; `Some(Some(i))`: only row `i`; `None`: more.
    fn single_mark(&self) -> Option<Option<usize>> {
        let mut found = None;
        for (k, &w) in self.marks.iter().enumerate() {
            if w == 0 {
                continue;
            }
            if found.is_some() || w.count_ones() > 1 {
                return None;
            }
            found = Some(k * 64 + w.trailing_zeros() as usize);
        }
        Some(found)
    }

    /// The selected rows, ascending.
    pub fn selection(&self) -> Vec<usize> {
        if !self.multi {
            return self.selected.into_iter().collect();
        }
        let mut out = Vec::new();
        for (k, &w) in self.marks.iter().enumerate() {
            let mut w = w;
            while w != 0 {
                out.push(k * 64 + w.trailing_zeros() as usize);
                w &= w - 1;
            }
        }
        out
    }

    /// Replaces the selection (multi-select mode); the first row becomes the cursor.
    pub fn set_selection(&mut self, rows: &[usize]) {
        self.sync_len();
        self.marks.fill(0);
        for &r in rows {
            if r < self.len {
                self.mark(r, true);
            }
        }
        self.selected = rows.iter().copied().find(|&r| r < self.len);
        self.anchor = self.selected;
    }

    fn mark_range(&mut self, a: usize, b: usize) {
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        for i in lo..=hi.min(self.len.saturating_sub(1)) {
            self.mark(i, true);
        }
    }

    /// Reports a selection change; `rows` are the only rows whose look changed (`None`:
    /// repaint the whole list).
    fn notify(&mut self, cx: &mut WCx<'_>, rows: Option<&[Option<usize>]>) {
        match rows {
            Some(rows) => {
                for &r in rows {
                    self.damage_row(cx, r);
                }
            }
            None => cx.repaint(),
        }
        cx.action(Action::Select(self.selected.unwrap_or(usize::MAX)));
    }

    /// Scrolls the cursor into view; true if the list moved.
    fn reveal_cursor(&mut self, cx: &mut WCx<'_>) -> bool {
        let Some(i) = self.selected else { return false };
        let rh = self.rh(cx.t);
        self.bar.reveal(i as i32 * rh, (i as i32 + 1) * rh)
    }

    fn select_only(&mut self, i: usize) {
        self.marks.fill(0);
        self.mark(i, true);
        self.selected = Some(i);
        self.anchor = Some(i);
    }

    /// Plain click / plain arrow: only `i` selected. Damages the rows that changed.
    fn select_only_notify(&mut self, i: usize, cx: &mut WCx<'_>) {
        let before = self.single_mark();
        let old = self.selected;
        self.select_only(i);
        let scrolled = self.reveal_cursor(cx);
        match before {
            Some(b) if !scrolled => self.notify(cx, Some(&[b, old, Some(i)])),
            _ => self.notify(cx, None),
        }
    }

    fn multi_down(&mut self, pos: Point, button: MouseButton, mods: Modifiers, clicks: u8, cx: &mut WCx<'_>) {
        let Some(i) = self.row_at(cx.t, pos) else {
            // Empty area below the rows: plain clicks clear the selection; a right click asks
            // for the menu of the empty area.
            if !self.body().contains(pos) {
                return;
            }
            if !mods.ctrl && !mods.shift && (self.marks.iter().any(|&w| w != 0) || self.selected.is_some()) {
                self.marks.fill(0);
                self.selected = None;
                self.anchor = None;
                self.notify(cx, None);
            }
            if button == MouseButton::Right {
                cx.action(Action::Context(usize::MAX));
            }
            return;
        };
        let old = self.selected;
        match button {
            MouseButton::Left if clicks >= 2 => {
                self.select_only_notify(i, cx);
                if clicks == 2 {
                    cx.action(Action::Activate(i));
                }
            }
            MouseButton::Left if mods.ctrl => {
                let on = !self.is_selected(i);
                self.mark(i, on);
                self.selected = Some(i);
                self.anchor = Some(i);
                self.notify(cx, Some(&[old, Some(i)]));
            }
            MouseButton::Left if mods.shift => {
                let a = self.anchor.unwrap_or(i);
                self.marks.fill(0);
                self.mark_range(a, i);
                self.selected = Some(i);
                self.anchor = Some(a);
                self.notify(cx, None);
            }
            MouseButton::Left => self.select_only_notify(i, cx),
            MouseButton::Right => {
                if self.is_selected(i) {
                    self.selected = Some(i);
                    self.notify(cx, Some(&[old, Some(i)]));
                } else {
                    self.select_only_notify(i, cx);
                }
                cx.action(Action::Context(i));
            }
            MouseButton::Middle => {}
        }
    }

    /// Multi-select keys that differ from single selection; false = not handled here.
    fn multi_key(&mut self, key: Key, mods: Modifiers, cx: &mut WCx<'_>) -> bool {
        match key {
            Key::Char('a') if mods.ctrl && !mods.shift && !mods.alt => {
                if self.len > 0 {
                    self.marks.fill(u64::MAX);
                    self.sync_len();
                    if self.selected.is_none() {
                        self.selected = Some(0);
                    }
                    self.notify(cx, None);
                }
                true
            }
            Key::Char(' ') if mods.ctrl => {
                if let Some(i) = self.selected {
                    let on = !self.is_selected(i);
                    self.mark(i, on);
                    self.anchor = Some(i);
                    self.notify(cx, Some(&[Some(i)]));
                }
                true
            }
            _ => false,
        }
    }

    /// Keyboard cursor movement: plain = select only that row, Shift = extend from the
    /// anchor, Ctrl = move the cursor without changing the selection.
    fn move_cursor(&mut self, i: usize, mods: Modifiers, cx: &mut WCx<'_>) {
        if self.len == 0 {
            return;
        }
        let i = i.min(self.len - 1);
        let old = self.selected;
        if mods.shift {
            let a = self.anchor.or(self.selected).unwrap_or(i);
            self.marks.fill(0);
            self.mark_range(a, i);
            self.selected = Some(i);
            self.anchor = Some(a);
            self.reveal_cursor(cx);
            self.notify(cx, None);
        } else if mods.ctrl {
            self.selected = Some(i);
            let scrolled = self.reveal_cursor(cx);
            let rows = [old, Some(i)];
            self.notify(cx, (!scrolled).then_some(&rows[..]));
        } else {
            self.select_only_notify(i, cx);
        }
    }
}

fn draw_cell(p: &mut Painter<'_, '_>, r: Rect, text: &str, role: TextRole, col: vibe_gfx::Color, align: TextAlign) {
    if r.w <= 0 {
        return;
    }
    let b = role.baseline_in(p.t, r.y, r.h);
    let x = match align {
        TextAlign::Left => r.x,
        TextAlign::Center | TextAlign::Right => {
            let w = ceil(role.measure(p.t, text)) as i32;
            if align == TextAlign::Right { r.right() - w.min(r.w) } else { r.x + (r.w - w).max(0) / 2 }
        }
    };
    p.text_elided(role, x, b, text, r.right() - x, col);
}

/// A ready-made model: rows of an optional icon plus text cells.
#[derive(Default)]
pub struct VecModel {
    /// The rows.
    pub items: Vec<ListItem>,
}

/// One row of a [`VecModel`].
#[derive(Clone, Debug, Default)]
pub struct ListItem {
    /// Leading icon.
    pub icon: Option<Icon>,
    /// Icon colour.
    pub icon_tone: Tone,
    /// Cell texts, one per column.
    pub cells: Vec<String>,
}

impl ListItem {
    /// A row with one cell.
    pub fn new(text: &str) -> ListItem {
        ListItem { icon: None, icon_tone: Tone::Dim, cells: alloc::vec![String::from(text)] }
    }

    /// Sets the icon.
    pub fn icon(mut self, icon: Icon, tone: Tone) -> ListItem {
        self.icon = Some(icon);
        self.icon_tone = tone;
        self
    }

    /// Appends a cell.
    pub fn cell(mut self, text: &str) -> ListItem {
        self.cells.push(String::from(text));
        self
    }
}

impl VecModel {
    /// An empty model.
    pub fn new() -> VecModel {
        VecModel::default()
    }
}

impl ListModel for VecModel {
    fn len(&self) -> usize {
        self.items.len()
    }
    fn row<'a>(&'a self, index: usize, row: &mut Row<'a>) {
        let it = &self.items[index];
        if let Some(i) = it.icon {
            row.icon(i, it.icon_tone);
        }
        for c in &it.cells {
            row.cell(c);
        }
    }
}
