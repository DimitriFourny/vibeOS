//! Damage-driven painting of the widget tree and the overlay layer.

use vibe_gfx::{Canvas, GlyphCache, Rect, Region, ShadowCache};

use crate::core::{Core, Stats};
use crate::icons::IconCache;
use crate::node::{flag, Node};
use crate::paint::Painter;
use crate::theme::Theme;
use crate::widgets::State;

struct Refs<'a> {
    nodes: &'a [Node],
    theme: &'a Theme,
    glyphs: &'a mut GlyphCache,
    icons: &'a mut IconCache,
    shadows: &'a mut ShadowCache,
    now: u64,
    ring: bool,
    active: bool,
    stats: &'a mut Stats,
}

impl Core {
    /// Lays out what is dirty, repaints the damaged area into `canvas` (window-content
    /// coordinates, origin at the canvas origin) and returns the repainted region.
    pub fn paint(&mut self, canvas: &mut Canvas<'_>) -> Region {
        self.layout();
        let win = self.win_rect();
        let mut damage = core::mem::take(&mut self.damage);
        if self.full {
            damage.clear();
            damage.add(win);
            self.full = false;
        }
        damage.clip_to(&win);
        let saved = canvas.clip();
        let mut refs = Refs {
            nodes: &self.nodes,
            theme: &self.theme,
            glyphs: &mut self.glyphs,
            icons: &mut self.icons,
            shadows: &mut self.shadows,
            now: self.now,
            ring: self.ring && self.active,
            active: self.active,
            stats: &mut self.stats,
        };
        for d in damage.iter() {
            canvas.set_clip(*d);
            paint_rec(&mut refs, canvas, self.root as usize, *d, true);
            if self.modal != crate::node::NIL {
                canvas.set_clip(*d);
                paint_rec(&mut refs, canvas, self.modal as usize, *d, true);
            }
            canvas.set_clip(*d);
            let mut p = Painter {
                c: canvas,
                t: refs.theme,
                glyphs: refs.glyphs,
                icons: refs.icons,
                shadows: refs.shadows,
                now: refs.now,
            };
            if let Some(t) = &self.tooltip
                && t.paint_bounds().intersects(d)
            {
                t.paint(&mut p);
            }
            if let Some(pop) = &self.popup
                && pop.paint_bounds().intersects(d)
            {
                pop.paint(&mut p);
            }
        }
        canvas.set_clip(saved);
        damage
    }
}

fn paint_rec(r: &mut Refs<'_>, canvas: &mut Canvas<'_>, i: usize, d: Rect, parent_enabled: bool) {
    let n = &r.nodes[i];
    if !n.has(flag::VISIBLE) || !n.bounds.intersects(&d) {
        return;
    }
    let enabled = parent_enabled && n.has(flag::ENABLED);
    let state = State {
        hover: if enabled { n.hover.value(r.now) } else { 0 },
        pressed: n.has(flag::PRESSED) && n.has(flag::HOVER),
        focused: n.has(flag::FOCUSED),
        ring: r.ring,
        enabled,
        active: r.active,
    };
    let clip = d.intersect(&n.clip);
    if n.paint_rect(crate::node::overdraw(r.theme)).intersects(&clip) {
        r.stats.painted += 1;
        canvas.set_clip(clip);
        let mut p = Painter { c: canvas, t: r.theme, glyphs: r.glyphs, icons: r.icons, shadows: r.shadows, now: r.now };
        n.kind.paint(&mut p, n.rect, state);
    }
    for &c in &n.children {
        paint_rec(r, canvas, c as usize, d, enabled);
    }
    if !n.children.is_empty() {
        canvas.set_clip(clip);
        let mut p = Painter { c: canvas, t: r.theme, glyphs: r.glyphs, icons: r.icons, shadows: r.shadows, now: r.now };
        n.kind.paint_over(&mut p, n.rect);
    }
}
