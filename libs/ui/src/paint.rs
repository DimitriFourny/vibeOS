//! Painting helpers shared by all widgets: text roles, vertical centring, icons, focus rings.

use vibe_gfx::{
    draw_text, draw_text_elided, measure, Canvas, Color, Font, GlyphCache, Point, Radii, Rect, ShadowCache, TextStyle,
};

use crate::icons::{Icon, IconCache};
use crate::math::{ceil, iround};
use crate::theme::Theme;

/// Which of the theme's text styles a piece of text uses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextRole {
    /// Body text ([`Theme::font_size`]).
    #[default]
    Body,
    /// Small text ([`Theme::small_size`]).
    Small,
    /// Section heading ([`Theme::heading_size`]).
    Heading,
    /// Page title ([`Theme::title_size`], light font).
    Title,
    /// Monospace ([`Theme::mono_size`]).
    Mono,
}

impl TextRole {
    /// Font and pixel size of this role in `t`.
    pub fn font(self, t: &Theme) -> (&'static Font<'static>, f32) {
        match self {
            TextRole::Body => (t.fonts.ui, t.font_size),
            TextRole::Small => (t.fonts.ui, t.small_size),
            TextRole::Heading => (t.fonts.ui, t.heading_size),
            TextRole::Title => (t.fonts.light, t.title_size),
            TextRole::Mono => (t.fonts.mono, t.mono_size),
        }
    }

    /// A text style of this role with colour `c`.
    pub fn style(self, t: &Theme, c: Color) -> TextStyle<'static> {
        let (f, s) = self.font(t);
        TextStyle::new(f, s, c)
    }

    /// Height of one line in pixels (ascent + descent + gap, rounded up).
    pub fn line_height(self, t: &Theme) -> i32 {
        let (f, s) = self.font(t);
        let m = f.line_metrics(s);
        ceil(m.ascent + m.descent + m.line_gap) as i32
    }

    /// Baseline that visually centres capital letters in a box from `y` of height `h`.
    pub fn baseline_in(self, t: &Theme, y: i32, h: i32) -> i32 {
        let (f, s) = self.font(t);
        let cap = f.cap_height() as f32 * f.scale(s);
        y + iround((h as f32 + cap) * 0.5)
    }

    /// Baseline of the first line of a text block whose line box starts at `y`.
    pub fn first_baseline(self, t: &Theme, y: i32) -> i32 {
        let (f, s) = self.font(t);
        let m = f.line_metrics(s);
        let lh = self.line_height(t) as f32;
        // Centre the ascent+descent box in the (rounded-up) line box.
        y + iround((lh - (m.ascent + m.descent)) * 0.5 + m.ascent)
    }

    /// Width of `s` in pixels.
    pub fn measure(self, t: &Theme, s: &str) -> f32 {
        measure(&self.style(t, Color::BLACK), s)
    }
}

/// Drawing context handed to widget paint functions. Coordinates are absolute window
/// coordinates; the canvas clip is already set to (damaged area ∩ widget clip).
pub(crate) struct Painter<'a, 'c> {
    pub c: &'a mut Canvas<'c>,
    pub t: &'a Theme,
    pub glyphs: &'a mut GlyphCache,
    pub icons: &'a mut IconCache,
    pub shadows: &'a mut ShadowCache,
    pub now: u64,
}

impl Painter<'_, '_> {
    pub fn text(&mut self, role: TextRole, x: i32, baseline: i32, s: &str, color: Color) -> f32 {
        let st = role.style(self.t, color);
        draw_text(self.c, self.glyphs, &st, Point::new(x, baseline), s)
    }

    pub fn text_elided(&mut self, role: TextRole, x: i32, baseline: i32, s: &str, max_w: i32, color: Color) -> f32 {
        let st = role.style(self.t, color);
        draw_text_elided(self.c, self.glyphs, &st, Point::new(x, baseline), s, max_w.max(0) as f32)
    }

    /// Draws `s` centred both ways in `r`.
    pub fn text_centered(&mut self, role: TextRole, r: Rect, s: &str, color: Color) {
        let w = role.measure(self.t, s);
        let x = r.x + iround((r.w as f32 - w) * 0.5).max(0);
        let b = role.baseline_in(self.t, r.y, r.h);
        self.text_elided(role, x, b, s, r.w, color);
    }

    pub fn icon(&mut self, icon: Icon, r: Rect, size: i32, color: Color) {
        self.icons.draw_centered(self.c, icon, r, size, color);
    }

    /// The focus indicator: a 2-unit accent ring separated from the control by a 1-unit gap.
    pub fn focus_ring(&mut self, r: Rect, radius: f32) {
        let o = self.t.px(3);
        let ring = r.outset(o);
        let col = self.t.colors.accent.fade(if self.t.dark { 200 } else { 170 });
        self.c.stroke_rounded_rect(ring, Radii::all(radius + o as f32), self.t.px(2) as f32, col);
    }

    /// A filled rounded rectangle with a hairline border ([`Theme::line`]) drawn inside it.
    pub fn panel(&mut self, r: Rect, radius: f32, fill: Color, border: Color) {
        if border.0 == 0 || border == fill {
            self.c.fill_rounded_rect(r, radius, fill);
            return;
        }
        let l = self.t.line();
        if fill.is_opaque() {
            // Border colour underneath, fill inset by the line width: crisper than a stroke.
            self.c.fill_rounded_rect(r, radius, border);
            self.c.fill_rounded_rect(r.inset(l, l), (radius - l as f32).max(0.0), fill);
        } else {
            self.c.fill_rounded_rect(r, radius, fill);
            self.c.stroke_rounded_rect(r, radius, l as f32, border);
        }
    }
}
