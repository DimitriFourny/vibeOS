//! Scrollbars and the vertical scroll container.

use vibe_gfx::{Point, Rect};

use super::{Panel, WCx, WEvent};
use crate::event::MouseButton;
use crate::paint::Painter;

/// Width of the scrollbar's hit area at the right edge of a scrolling widget (logical).
pub(crate) const BAR_W: i32 = 12;

/// Vertical scroll state plus an overlay scrollbar (thin thumb at the right edge).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ScrollBar {
    pub offset: i32,
    pub content: i32,
    pub viewport: i32,
    grab: Option<i32>,
    hot: bool,
    /// The UI scale its geometry is drawn at (kept up to date by the owner's layout).
    pub scale: crate::Scale,
}

impl ScrollBar {
    pub fn max_offset(&self) -> i32 {
        (self.content - self.viewport).max(0)
    }

    /// Sets the offset (clamped); true if it changed.
    pub fn set_offset(&mut self, v: i32) -> bool {
        let v = v.clamp(0, self.max_offset());
        let changed = v != self.offset;
        self.offset = v;
        changed
    }

    /// Updates content/viewport sizes, re-clamping the offset.
    pub fn set_sizes(&mut self, content: i32, viewport: i32) {
        self.content = content.max(0);
        self.viewport = viewport.max(0);
        self.offset = self.offset.clamp(0, self.max_offset());
    }

    /// Scrolls the minimum amount so that `top..bottom` (content coordinates) is visible.
    pub fn reveal(&mut self, top: i32, bottom: i32) -> bool {
        let mut o = self.offset;
        if bottom > o + self.viewport {
            o = bottom - self.viewport;
        }
        if top < o {
            o = top;
        }
        self.set_offset(o)
    }

    pub fn track(&self, r: Rect) -> Rect {
        let (w, m) = (self.scale.px(BAR_W), self.scale.px(3));
        Rect::new(r.right() - w, r.y + m, w, (r.h - 2 * m).max(0))
    }

    pub fn thumb(&self, r: Rect) -> Option<Rect> {
        if self.content <= self.viewport || self.viewport <= 0 {
            return None;
        }
        let tr = self.track(r);
        let th = ((tr.h as i64 * self.viewport as i64 / self.content as i64) as i32).clamp(self.scale.px(28).min(tr.h), tr.h);
        let range = tr.h - th;
        let ty = tr.y + (range as i64 * self.offset as i64 / self.max_offset().max(1) as i64) as i32;
        Some(Rect::new(tr.x, ty, tr.w, th))
    }

    /// True if `p` is on an active scrollbar (so the bar, not the content, gets the click).
    pub fn claims(&self, r: Rect, p: Point) -> bool {
        self.thumb(r).is_some() && self.track(r).contains(p)
    }

    pub fn paint(&self, p: &mut Painter<'_, '_>, r: Rect) {
        let Some(th) = self.thumb(r) else { return };
        let w = self.scale.px(if self.hot || self.grab.is_some() { 8 } else { 6 });
        let tr = Rect::new(th.right() - w - self.scale.px(3), th.y, w, th.h);
        let mut col = p.t.colors.scrollbar;
        if self.grab.is_some() {
            col = col.lerp(p.t.colors.text_dim, 120);
        }
        p.c.fill_rounded_rect(tr, w as f32 * 0.5, col);
    }

    /// Pointer press; true if it hit the bar (a drag starts).
    pub fn down(&mut self, r: Rect, pos: Point) -> bool {
        let Some(th) = self.thumb(r) else { return false };
        if !self.track(r).contains(pos) {
            return false;
        }
        if th.contains(pos) {
            self.grab = Some(pos.y - th.y);
        } else {
            self.grab = Some(th.h / 2);
            self.drag(r, pos);
        }
        true
    }

    /// Drag in progress: true if the offset changed.
    pub fn drag(&mut self, r: Rect, pos: Point) -> bool {
        let (Some(g), Some(th)) = (self.grab, self.thumb(r)) else { return false };
        let tr = self.track(r);
        let range = (tr.h - th.h).max(1);
        let ty = (pos.y - g - tr.y).clamp(0, range);
        self.set_offset((ty as i64 * self.max_offset() as i64 / range as i64) as i32)
    }

    pub fn release(&mut self) -> bool {
        self.grab.take().is_some()
    }

    /// Pointer hover; true if the hot state changed (repaint the track).
    pub fn hover(&mut self, r: Rect, pos: Option<Point>) -> bool {
        let hot = pos.is_some_and(|p| self.claims(r, p));
        let changed = hot != self.hot;
        self.hot = hot;
        changed
    }

    /// Handles the scrollbar part of an event for a widget whose viewport is `r`. Returns
    /// `Some(offset_changed)` if the event was consumed.
    pub fn event(&mut self, e: &WEvent<'_>, r: Rect, cx: &mut WCx<'_>) -> Option<bool> {
        match *e {
            WEvent::Down { pos, button: MouseButton::Left, .. } => {
                if self.down(r, pos) {
                    cx.damage(self.track(r));
                    return Some(true);
                }
                None
            }
            WEvent::Move { pos, captured: true } if self.grab.is_some() => Some(self.drag(r, pos)),
            WEvent::Move { pos, .. } => {
                if self.hover(r, Some(pos)) {
                    cx.damage(self.track(r));
                }
                None
            }
            WEvent::Up { .. } if self.grab.is_some() => {
                self.release();
                cx.damage(self.track(r));
                Some(false)
            }
            WEvent::Leave => {
                if self.hover(r, None) {
                    cx.damage(self.track(r));
                }
                None
            }
            WEvent::Scroll { dy, .. } if dy != 0 => {
                // Unconsumed at the limits, so an outer scroller can take over.
                let o = self.offset;
                self.set_offset(o + dy).then_some(true)
            }
            _ => None,
        }
    }
}

/// A container that lays its children out as a column and scrolls them vertically.
pub(crate) struct ScrollView {
    pub panel: Panel,
    pub bar: ScrollBar,
}

impl ScrollView {
    pub fn event(&mut self, e: &WEvent<'_>, cx: &mut WCx<'_>) -> bool {
        match self.bar.event(e, cx.rect, cx) {
            Some(changed) => {
                if changed {
                    cx.out.rearrange();
                }
                true
            }
            None => false,
        }
    }
}
