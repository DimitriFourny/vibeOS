//! Layout: intrinsic-size measurement (cached per node) and arrangement of rows, columns,
//! stacks and scroll views.
//!
//! `measure(node, avail_w)` returns the size a node would like given at most `avail_w`
//! pixels of width (the width matters for wrapping text). `arrange(node, rect)` gives a node
//! its final rectangle and positions its children. Arrangement skips any subtree whose rect
//! and clip are unchanged and that holds no dirty node, so a local change only touches the
//! path from the change up to the first node whose size did not change.

use vibe_gfx::{Rect, Size};

use crate::core::Core;
use crate::node::{flag, Align, Justify};
use crate::widgets::{Axis, Kind, Panel};

/// Scratch entries per child during distribution: node, main size, cross size, frozen.
const STRIDE: usize = 4;

impl Core {
    /// Lays out whatever is dirty.
    pub fn layout(&mut self) {
        let root = self.root as usize;
        let win = self.win_rect();
        if self.nodes[root].has(flag::DIRTY) || self.nodes[root].rect != win {
            self.arrange(root, win, win);
        }
        let modal = self.modal as usize;
        if self.modal != crate::node::NIL && (self.nodes[modal].has(flag::DIRTY) || self.nodes[modal].rect != win) {
            self.arrange(modal, win, win);
        }
        while let Some(i) = self.pending.pop() {
            let n = &self.nodes[i as usize];
            if n.alive && n.has(flag::DIRTY) && !n.has(flag::FRESH) && self.shown(i as usize) {
                let (r, c) = (n.rect, n.clip);
                self.arrange(i as usize, r, c);
            }
        }
    }

    /// Intrinsic size of node `i` given at most `avail` width.
    pub fn measure(&mut self, i: usize, avail: i32) -> Size {
        // Most leaves do not depend on the available width: cache them under one key.
        let avail = match &self.nodes[i].kind {
            Kind::Panel(_) | Kind::Scroll(_) => avail,
            Kind::Label(l) if l.wrap => avail,
            _ => -1,
        };
        if let Some(s) = self.nodes[i].cache.get(avail) {
            return s;
        }
        self.stats.measured += 1;
        let lp = self.lp(i);
        let inner = lp.content_avail(avail);
        let s = match &self.nodes[i].kind {
            Kind::Panel(p) => {
                let p = *p;
                self.measure_panel(i, &p, inner)
            }
            Kind::Scroll(sv) => {
                let p = sv.panel;
                self.measure_panel(i, &p, inner)
            }
            _ => {
                let t = self.theme;
                self.nodes[i].kind.measure(&t, inner)
            }
        };
        let s = lp.constrain(s);
        self.nodes[i].cache.put(avail, s);
        s
    }

    /// Layout properties of node `i` in pixels.
    #[inline]
    pub(crate) fn lp(&self, i: usize) -> crate::node::LayoutProps {
        self.nodes[i].lp.scaled(self.theme.scale)
    }

    fn child_align(&self, c: usize, p: &Panel) -> Align {
        if matches!(self.nodes[c].kind, Kind::Separator) {
            return Align::Stretch;
        }
        self.nodes[c].lp.align.unwrap_or(p.align)
    }

    fn visible_children(&self, i: usize) -> usize {
        self.nodes[i].children.iter().filter(|&&c| self.nodes[c as usize].has(flag::VISIBLE)).count()
    }

    fn measure_panel(&mut self, i: usize, p: &Panel, avail: i32) -> Size {
        let p = &p.scaled(self.theme.scale);
        let inner = (avail - p.padding.h()).max(0);
        let n = self.visible_children(i);
        let gaps = p.spacing * (n as i32 - 1).max(0);
        let (mut w, mut h) = (0i32, 0i32);
        match p.axis {
            Axis::Column => {
                // Preferred width first, then heights at the width children will really get.
                for k in 0..self.nodes[i].children.len() {
                    let c = self.nodes[i].children[k] as usize;
                    if self.nodes[c].has(flag::VISIBLE) {
                        w = w.max(self.measure(c, inner).w);
                    }
                }
                let cw_max = w.min(inner);
                for k in 0..self.nodes[i].children.len() {
                    let c = self.nodes[i].children[k] as usize;
                    if self.nodes[c].has(flag::VISIBLE) {
                        let cw = if self.child_align(c, p) == Align::Stretch { cw_max } else { self.measure(c, inner).w.min(cw_max) };
                        h += self.measure(c, cw).h;
                    }
                }
                h += gaps;
            }
            Axis::Row => {
                let base = self.scratch.len();
                let mut sum = gaps;
                for k in 0..self.nodes[i].children.len() {
                    let c = self.nodes[i].children[k] as usize;
                    if self.nodes[c].has(flag::VISIBLE) {
                        let pw = self.measure(c, inner).w;
                        sum += pw;
                        self.scratch.extend_from_slice(&[c as i32, pw, 0, 0]);
                    }
                }
                if sum > inner {
                    self.distribute(base, inner - gaps, true);
                }
                for k in 0..n {
                    let (c, cw) = (self.scratch[base + k * STRIDE] as usize, self.scratch[base + k * STRIDE + 1]);
                    h = h.max(self.measure(c, cw).h);
                    w += cw;
                }
                w += gaps;
                self.scratch.truncate(base);
            }
            Axis::Stack => {
                for k in 0..self.nodes[i].children.len() {
                    let c = self.nodes[i].children[k] as usize;
                    if self.nodes[c].has(flag::VISIBLE) {
                        let s = self.measure(c, inner);
                        w = w.max(s.w);
                        h = h.max(s.h);
                    }
                }
            }
        }
        Size::new(w + p.padding.h(), h + p.padding.v())
    }

    /// Distributes `avail` main-axis pixels among the children recorded in
    /// `scratch[base..]`: inflexible children keep their size, flexible ones share the rest
    /// by weight, respecting their min/max (frozen and redistributed when clamped).
    fn distribute(&mut self, base: usize, avail: i32, row: bool) {
        let n = (self.scratch.len() - base) / STRIDE;
        let mut free = avail;
        let mut flex_total = 0i32;
        for k in 0..n {
            let c = self.scratch[base + k * STRIDE] as usize;
            let f = self.nodes[c].lp.flex as i32;
            if f == 0 {
                free -= self.scratch[base + k * STRIDE + 1];
            } else {
                flex_total += f;
                self.scratch[base + k * STRIDE + 3] = 0;
            }
        }
        if flex_total == 0 {
            return;
        }
        // Iteratively freeze children whose share violates their min/max.
        for _ in 0..=n {
            let (mut acc, mut prev) = (0i64, 0i64);
            let mut violated = false;
            let free_now = free.max(0) as i64;
            let flex_now = flex_total.max(1) as i64;
            for k in 0..n {
                let o = base + k * STRIDE;
                let c = self.scratch[o] as usize;
                let f = self.nodes[c].lp.flex as i64;
                if f == 0 || self.scratch[o + 3] != 0 {
                    continue;
                }
                acc += f;
                let end = acc * free_now / flex_now;
                let share = (end - prev) as i32;
                prev = end;
                let lp = self.lp(c);
                let (lo, hi) = if row { (lp.min.w, lp.max.w) } else { (lp.min.h, lp.max.h) };
                let clamped = share.max(lo).min(hi);
                self.scratch[o + 1] = clamped;
                if clamped != share {
                    violated = true;
                }
            }
            if !violated {
                return;
            }
            // Freeze the violators and redistribute what is left.
            for k in 0..n {
                let o = base + k * STRIDE;
                let c = self.scratch[o] as usize;
                let f = self.nodes[c].lp.flex as i32;
                if f == 0 || self.scratch[o + 3] != 0 {
                    continue;
                }
                let lp = self.lp(c);
                let (lo, hi) = if row { (lp.min.w, lp.max.w) } else { (lp.min.h, lp.max.h) };
                let v = self.scratch[o + 1];
                if v == lo || v == hi {
                    self.scratch[o + 3] = 1;
                    free -= v;
                    flex_total -= f;
                }
            }
            if flex_total <= 0 {
                return;
            }
        }
    }

    /// Gives node `i` its rect and clip and lays out its subtree if needed.
    pub fn arrange(&mut self, i: usize, rect: Rect, clip: Rect) {
        let n = &self.nodes[i];
        if !n.has(flag::DIRTY) && n.rect == rect && n.clip == clip {
            return;
        }
        self.stats.arranged += 1;
        // FRESH: never laid out, or just shown again — its pixels are not on screen.
        let fresh = n.has(flag::FRESH);
        let moved = fresh || n.rect != rect || n.clip != clip;
        if moved && !fresh {
            let old = n.bounds;
            self.damage(old);
        }
        let n = &mut self.nodes[i];
        n.rect = rect;
        n.clip = clip;
        n.flags &= !(flag::DIRTY | flag::FRESH);
        let od = crate::node::overdraw(&self.theme);
        let own = n.paint_rect(od);
        if moved {
            self.damage(own);
        }
        let id = self.id(i as u32);
        match &mut self.nodes[i].kind {
            Kind::Panel(p) => {
                let p = *p;
                self.arrange_panel(i, &p, rect, clip);
            }
            Kind::Scroll(sv) => {
                let p = sv.panel;
                let content = self.measure_panel(i, &p, rect.w).h;
                let (off, bar_changed) = match &mut self.nodes[i].kind {
                    Kind::Scroll(sv) => {
                        sv.bar.scale = self.theme.scale;
                        let before = (sv.bar.content, sv.bar.viewport, sv.bar.offset);
                        sv.bar.set_sizes(content, rect.h);
                        (sv.bar.offset, before != (sv.bar.content, sv.bar.viewport, sv.bar.offset))
                    }
                    _ => (0, false),
                };
                if bar_changed {
                    // The overlay scrollbar may sit outside every child's paint area.
                    let tr = match &self.nodes[i].kind {
                        Kind::Scroll(sv) => sv.bar.track(rect),
                        _ => Rect::EMPTY,
                    };
                    self.damage(tr.outset(self.theme.px(2)).intersect(&clip));
                }
                let inner_clip = rect.intersect(&clip);
                let content_rect = Rect::new(rect.x, rect.y - off, rect.w, content.max(rect.h));
                self.arrange_panel(i, &p, content_rect, inner_clip);
            }
            k => {
                let t = self.theme;
                k.arranged(&t, rect, &mut self.out, id);
            }
        }
        // Subtree paint bounds.
        let mut b = self.nodes[i].paint_rect(od);
        for k in 0..self.nodes[i].children.len() {
            let c = &self.nodes[self.nodes[i].children[k] as usize];
            if c.has(flag::VISIBLE) {
                b = b.union(&c.bounds);
            }
        }
        self.nodes[i].bounds = b.intersect(&clip.outset(od));
        if moved && self.nodes[i].bounds != own {
            let b = self.nodes[i].bounds;
            self.damage(b);
        }
    }

    fn arrange_panel(&mut self, i: usize, p: &Panel, rect: Rect, clip: Rect) {
        let p = &p.scaled(self.theme.scale);
        let inner = p.padding.shrink(rect);
        let n = self.visible_children(i);
        if n == 0 {
            return;
        }
        let gaps = p.spacing * (n as i32 - 1);
        let base = self.scratch.len();
        match p.axis {
            Axis::Column => {
                for k in 0..self.nodes[i].children.len() {
                    let c = self.nodes[i].children[k] as usize;
                    if !self.nodes[c].has(flag::VISIBLE) {
                        continue;
                    }
                    let cw = self.cross_size(c, p, inner.w);
                    let ch = self.measure(c, cw).h;
                    self.scratch.extend_from_slice(&[c as i32, ch, cw, 0]);
                }
                self.distribute(base, inner.h - gaps, false);
                let used: i32 = (0..n).map(|k| self.scratch[base + k * STRIDE + 1]).sum::<i32>() + gaps;
                let (mut y, extra) = justify(p.justify, inner.y, inner.h - used, n, self.has_flex(base, n));
                for k in 0..n {
                    let o = base + k * STRIDE;
                    let (c, ch, cw) = (self.scratch[o] as usize, self.scratch[o + 1], self.scratch[o + 2]);
                    let x = align_pos(self.child_align(c, p), inner.x, inner.w, cw);
                    self.arrange(c, Rect::new(x, y, cw, ch), clip);
                    y += ch + p.spacing + extra;
                }
            }
            Axis::Row => {
                for k in 0..self.nodes[i].children.len() {
                    let c = self.nodes[i].children[k] as usize;
                    if !self.nodes[c].has(flag::VISIBLE) {
                        continue;
                    }
                    let pw = self.measure(c, inner.w).w;
                    self.scratch.extend_from_slice(&[c as i32, pw, 0, 0]);
                }
                self.distribute(base, inner.w - gaps, true);
                let used: i32 = (0..n).map(|k| self.scratch[base + k * STRIDE + 1]).sum::<i32>() + gaps;
                let (mut x, extra) = justify(p.justify, inner.x, inner.w - used, n, self.has_flex(base, n));
                for k in 0..n {
                    let o = base + k * STRIDE;
                    let (c, cw) = (self.scratch[o] as usize, self.scratch[o + 1]);
                    let al = self.child_align(c, p);
                    let ch = if al == Align::Stretch {
                        self.lp(c).constrain(Size::new(cw, inner.h)).h
                    } else {
                        self.measure(c, cw).h.min(inner.h.max(0))
                    };
                    let y = align_pos(al, inner.y, inner.h, ch);
                    self.arrange(c, Rect::new(x, y, cw, ch), clip);
                    x += cw + p.spacing + extra;
                }
            }
            Axis::Stack => {
                for k in 0..self.nodes[i].children.len() {
                    let c = self.nodes[i].children[k] as usize;
                    if !self.nodes[c].has(flag::VISIBLE) {
                        continue;
                    }
                    let al = self.nodes[c].lp.align.unwrap_or(Align::Stretch);
                    let r = if al == Align::Stretch {
                        let s = self.lp(c).constrain(inner.size());
                        Rect::new(inner.x, inner.y, s.w, s.h)
                    } else {
                        let s = self.measure(c, inner.w);
                        let (w, h) = (s.w.min(inner.w), s.h.min(inner.h));
                        Rect::new(align_pos(al, inner.x, inner.w, w), align_pos(al, inner.y, inner.h, h), w, h)
                    };
                    self.arrange(c, r, clip);
                }
            }
        }
        self.scratch.truncate(base);
    }

    fn has_flex(&self, base: usize, n: usize) -> bool {
        (0..n).any(|k| self.nodes[self.scratch[base + k * STRIDE] as usize].lp.flex > 0)
    }

    /// Cross-axis size of child `c` in a column of inner width `avail`.
    fn cross_size(&mut self, c: usize, p: &Panel, avail: i32) -> i32 {
        if self.child_align(c, p) == Align::Stretch {
            self.lp(c).constrain(Size::new(avail, 0)).w
        } else {
            self.measure(c, avail).w.min(avail.max(0))
        }
    }
}

fn align_pos(a: Align, start: i32, avail: i32, size: i32) -> i32 {
    match a {
        Align::Start | Align::Stretch => start,
        Align::Center => start + (avail - size) / 2,
        Align::End => start + avail - size,
    }
}

/// Start position and extra per-gap spacing for the main axis.
fn justify(j: Justify, start: i32, free: i32, n: usize, flex: bool) -> (i32, i32) {
    if flex || free <= 0 {
        return (start, 0);
    }
    match j {
        Justify::Start => (start, 0),
        Justify::Center => (start + free / 2, 0),
        Justify::End => (start + free, 0),
        Justify::SpaceBetween if n > 1 => (start, free / (n as i32 - 1)),
        Justify::SpaceBetween => (start, 0),
    }
}
