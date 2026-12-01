//! Display-only widgets: labels, progress bars, icons.

use alloc::string::String;
use alloc::vec::Vec;

use vibe_gfx::{Rect, Size};

use super::{State, TextAlign, Tone};
use crate::icons::Icon;
use crate::math::{ceil, iround};
use crate::paint::{Painter, TextRole};
use crate::textlayout::{elide_line, wrap, Line};
use crate::theme::Theme;

pub(crate) struct Label {
    pub text: String,
    pub role: TextRole,
    pub tone: Tone,
    pub wrap: bool,
    /// Maximum number of lines when wrapping (0 = unlimited); the last one is elided.
    pub max_lines: u16,
    pub align: TextAlign,
    /// Wrapped lines for `lines_w`.
    lines: Vec<Line>,
    lines_w: i32,
    lines_valid: bool,
}

impl Label {
    pub fn new(text: &str) -> Label {
        Label {
            text: String::from(text),
            role: TextRole::Body,
            tone: Tone::Normal,
            wrap: false,
            max_lines: 0,
            align: TextAlign::Left,
            lines: Vec::new(),
            lines_w: -1,
            lines_valid: false,
        }
    }

    pub fn text_changed(&mut self) {
        self.lines_valid = false;
    }

    fn visible_lines(&self, n: usize) -> usize {
        if self.max_lines > 0 { n.min(self.max_lines as usize) } else { n }
    }

    pub fn measure(&mut self, t: &Theme, avail: i32) -> Size {
        let lh = self.role.line_height(t);
        let style = self.role.style(t, t.colors.text);
        if !self.wrap {
            let w = ceil(vibe_gfx::measure(&style, &self.text)) as i32;
            return Size::new(w, lh);
        }
        let mut lines = Vec::new();
        wrap(&style, &self.text, avail as f32, &mut lines);
        let n = self.visible_lines(lines.len());
        let w = lines[..n].iter().fold(0.0f32, |m, l| m.max(l.width));
        Size::new((ceil(w) as i32).min(avail.max(0)), lh * n as i32)
    }

    pub fn arranged(&mut self, t: &Theme, r: Rect) {
        if self.wrap && (!self.lines_valid || self.lines_w != r.w) {
            let style = self.role.style(t, t.colors.text);
            wrap(&style, &self.text, r.w as f32, &mut self.lines);
            self.lines_w = r.w;
            self.lines_valid = true;
        }
    }

    pub fn paint(&self, p: &mut Painter<'_, '_>, r: Rect, s: State) {
        let color = if s.enabled { self.tone.color(p.t) } else { p.t.colors.text_disabled };
        let role = self.role;
        let lh = role.line_height(p.t);
        if !self.wrap || !self.lines_valid {
            let b = role.baseline_in(p.t, r.y, r.h);
            let x = self.align_x(p.t, r, role.measure(p.t, &self.text));
            p.text_elided(role, x, b, &self.text, r.right() - x, color);
            return;
        }
        let n = self.visible_lines(self.lines.len());
        let total = lh * n as i32;
        let mut y = r.y + ((r.h - total) / 2).max(0);
        for (k, l) in self.lines[..n].iter().enumerate() {
            let b = role.first_baseline(p.t, y);
            let last_cut = k + 1 == n && n < self.lines.len();
            if last_cut {
                // Elide the rest of the text into the last visible line.
                let rest = &self.text[l.start as usize..];
                let rest = rest.split('\n').next().unwrap_or("");
                let style = role.style(p.t, color);
                let e = elide_line(&style, rest, r.w as f32);
                let x = self.align_x(p.t, r, e.width);
                p.text_elided(role, x, b, rest, r.right() - x, color);
            } else {
                let x = self.align_x(p.t, r, l.width);
                p.text(role, x, b, l.text(&self.text).trim_end_matches(' '), color);
            }
            y += lh;
        }
    }

    fn align_x(&self, _t: &Theme, r: Rect, w: f32) -> i32 {
        match self.align {
            TextAlign::Left => r.x,
            TextAlign::Center => r.x + iround((r.w as f32 - w) * 0.5).max(0),
            TextAlign::Right => r.x + (r.w - ceil(w) as i32).max(0),
        }
    }
}

pub(crate) struct Progress {
    /// `0.0..=1.0`.
    pub value: f32,
}

impl Progress {
    pub fn paint(&self, p: &mut Painter<'_, '_>, r: Rect) {
        let h = r.h.min(p.t.px(6));
        let track = Rect::new(r.x, r.y + (r.h - h) / 2, r.w, h);
        let rad = h as f32 * 0.5;
        let bg = if p.t.dark { p.t.colors.control } else { p.t.colors.control_pressed };
        p.c.fill_rounded_rect(track, rad, bg);
        let v = self.value.clamp(0.0, 1.0);
        let w = iround(track.w as f32 * v);
        if w > 0 {
            let fill = Rect::new(track.x, track.y, w.max(h), track.h);
            p.c.fill_rounded_rect(fill, rad, p.t.colors.accent);
        }
    }
}

pub(crate) struct IconView {
    pub icon: Icon,
    /// Logical size.
    pub size: i32,
    pub tone: Tone,
}

impl IconView {
    pub fn paint(&self, p: &mut Painter<'_, '_>, r: Rect) {
        let c = self.tone.color(p.t);
        p.icon(self.icon, r, p.t.px(self.size), c);
    }
}
