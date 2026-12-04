//! Window state, frame geometry, hit testing and the cached title bar.

use alloc::string::String;

use vibe_gfx::{draw_text_elided, Color, GlyphCache, Point, Radii, Rect, Size, Surface, TextStyle};
use vibe_proto::{CursorShape, Edges, WindowKind, WindowStates};
use vibe_ui::{Icon, IconCache};

use crate::look::Look;
use crate::ClientId;

/// Geometry state of a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mode {
    /// Free-floating, rounded, resizable from its edges.
    Normal,
    /// Fills the work area.
    Maximized,
    /// Fills the left half of the work area.
    TiledLeft,
    /// Fills the right half of the work area.
    TiledRight,
    /// Fills the screen, no decorations, above the panel.
    Fullscreen,
}

/// A title-bar button.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Ctl {
    Minimize,
    Maximize,
    Close,
}

/// What part of a window a point is over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Zone {
    Content(Point),
    Title,
    Button(Ctl),
    Edge(u8),
}

/// Kind of a window animation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnimKind {
    Open,
    Close,
    Minimize,
    Unminimize,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Anim {
    pub kind: AnimKind,
    pub start: u64,
    pub dur: u32,
    /// Minimize/unminimize: the taskbar button the window shrinks into.
    pub target: Rect,
}

/// A frame tween (maximize, restore, tiling).
#[derive(Clone, Copy, Debug)]
pub(crate) struct GeoAnim {
    pub from: Rect,
    pub to: Rect,
    pub start: u64,
    pub dur: u32,
}

/// The client buffer attached to a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Buffer {
    pub handle: u32,
    pub w: i32,
    pub h: i32,
    pub stride: usize,
}

/// Frame metrics in a given mode.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Decor {
    pub title: i32,
    pub border: i32,
    pub radius: i32,
}

pub(crate) struct Window {
    pub id: u32,
    pub client: ClientId,
    pub cid: u32,
    pub kind: WindowKind,
    pub parent: Option<u32>,
    pub resizable: bool,
    pub skip_taskbar: bool,
    pub title: String,
    pub icon: Icon,
    pub frame: Rect,
    pub restore: Rect,
    pub mode: Mode,
    pub minimized: bool,
    /// Has shown content (first commit done).
    pub mapped: bool,
    pub min: Size,
    pub max: Size,
    pub buffer: Option<Buffer>,
    /// The next commit copies the whole buffer (a new buffer was attached).
    pub full_copy: bool,
    /// Compositor-private copy of the client's pixels (opaque).
    pub pixels: Surface<'static>,
    pub cursor: CursorShape,
    pub sent_size: Size,
    pub sent_states: u8,
    pub configure_wait: bool,
    pub configure_at: u64,
    pub configure_pending: bool,
    pub resizing: bool,
    pub frame_cb: bool,
    pub anim: Option<Anim>,
    pub geo: Option<GeoAnim>,
    /// Area the running animation painted last frame (damaged again next frame).
    pub anim_rect: Rect,
    pub hover: Option<Ctl>,
    pub pressed: Option<Ctl>,
    pub title_cache: Surface<'static>,
    pub title_dirty: bool,
    /// Snapshot of the decorated window for scale/fade animations.
    pub snap: Option<Surface<'static>>,
    pub snap_dirty: bool,
    /// The snapshot scaled to the current animation size.
    pub scaled: Option<Surface<'static>>,
    /// Destroyed by its client: only its close animation remains.
    pub dying: bool,
    /// Taskbar order (creation sequence).
    pub seq: u32,
    /// How far its shadow reaches beyond the frame ([`Look::reach`]).
    pub reach: i32,
}

/// Inner resize band (inside the frame) and outer band (in the shadow), in pixels.
const EDGE_IN: i32 = 4;
const EDGE_OUT: i32 = 7;
/// Corner hot zone length along each edge.
const CORNER: i32 = 18;
/// Title bar button size.
pub(crate) const BTN_W: i32 = 34;
pub(crate) const BTN_H: i32 = 28;
const BTN_GAP: i32 = 2;
const BTN_MARGIN: i32 = 6;

impl Window {
    pub fn decor(&self, look: &Look) -> Decor {
        decor_for(self.mode, look)
    }

    pub fn content_rect(&self, look: &Look) -> Rect {
        content_of(self.frame, self.decor(look))
    }

    pub fn content_size(&self, look: &Look) -> Size {
        self.content_rect(look).size()
    }

    /// Everything the window may paint (frame + shadow), conservatively.
    pub fn visual_bounds(&self) -> Rect {
        if self.mode == Mode::Fullscreen {
            return self.frame;
        }
        self.frame.outset(self.reach)
    }

    /// Visible on screen (or animating)?
    pub fn drawn(&self) -> bool {
        self.mapped && (!self.minimized || self.anim.is_some())
    }

    /// Takes part in input and focus?
    pub fn interactive(&self) -> bool {
        self.mapped && !self.minimized && !self.dying
    }

    pub fn in_taskbar(&self) -> bool {
        self.mapped && !self.dying && !self.skip_taskbar && self.kind != WindowKind::Utility
    }

    pub fn states(&self, focused: bool) -> WindowStates {
        let mut s = 0;
        if focused {
            s |= WindowStates::FOCUSED;
        }
        match self.mode {
            Mode::Maximized => s |= WindowStates::MAXIMIZED,
            Mode::Fullscreen => s |= WindowStates::FULLSCREEN,
            Mode::TiledLeft | Mode::TiledRight => s |= WindowStates::TILED,
            Mode::Normal => {}
        }
        if self.minimized {
            s |= WindowStates::MINIMIZED;
        }
        if self.resizing {
            s |= WindowStates::RESIZING;
        }
        WindowStates(s)
    }

    /// Clamps a content size to this window's limits.
    pub fn clamp_content(&self, s: Size) -> Size {
        let maxw = if self.max.w > 0 { self.max.w } else { i32::MAX };
        let maxh = if self.max.h > 0 { self.max.h } else { i32::MAX };
        Size::new(s.w.min(maxw).max(self.min.w).max(1), s.h.min(maxh).max(self.min.h).max(1))
    }

    /// The title bar buttons, in title-bar coordinates.
    pub fn buttons(&self, look: &Look) -> ([(Ctl, Rect); 3], usize) {
        let d = self.decor(look);
        let mut out = [(Ctl::Close, Rect::EMPTY); 3];
        if d.title == 0 {
            return (out, 0);
        }
        let mut list = [Ctl::Close; 3];
        let mut n = 1;
        if self.resizable && self.kind == WindowKind::Normal {
            list[n] = Ctl::Maximize;
            n += 1;
        }
        if self.kind == WindowKind::Normal {
            list[n] = Ctl::Minimize;
            n += 1;
        }
        let (bw, bh) = (look.px(BTN_W), look.px(BTN_H));
        let y = (d.title - bh) / 2;
        let mut x = self.frame.w - look.px(BTN_MARGIN) - bw;
        for (i, c) in list[..n].iter().enumerate() {
            out[i] = (*c, Rect::new(x, y, bw, bh));
            x -= bw + look.px(BTN_GAP);
        }
        (out, n)
    }

    /// What part of the window `p` (screen coordinates) is over, if any.
    pub fn hit(&self, p: Point, look: &Look) -> Option<Zone> {
        let f = self.frame;
        let d = self.decor(look);
        let can_resize = self.resizable && self.mode == Mode::Normal;
        let (edge_in, edge_out, corner) = (look.px(EDGE_IN), look.px(EDGE_OUT), look.px(CORNER));
        if can_resize && f.outset(edge_out).contains(p) && !f.inset(edge_in, edge_in).contains(p) {
            let mut e = 0;
            let (l, r) = (p.x < f.x + edge_in, p.x >= f.right() - edge_in);
            let (t, b) = (p.y < f.y + edge_in, p.y >= f.bottom() - edge_in);
            if l {
                e |= Edges::LEFT;
            }
            if r {
                e |= Edges::RIGHT;
            }
            if t {
                e |= Edges::TOP;
            }
            if b {
                e |= Edges::BOTTOM;
            }
            if l || r {
                if p.y < f.y + corner {
                    e |= Edges::TOP;
                } else if p.y >= f.bottom() - corner {
                    e |= Edges::BOTTOM;
                }
            }
            if t || b {
                if p.x < f.x + corner {
                    e |= Edges::LEFT;
                } else if p.x >= f.right() - corner {
                    e |= Edges::RIGHT;
                }
            }
            // The rounded corners are not part of the window: only resize there.
            return Some(Zone::Edge(e));
        }
        if !f.contains(p) {
            return None;
        }
        if p.y < f.y + d.title {
            let local = Point::new(p.x - f.x, p.y - f.y);
            let (btns, n) = self.buttons(look);
            for (c, r) in &btns[..n] {
                if r.contains(local) {
                    return Some(Zone::Button(*c));
                }
            }
            return Some(Zone::Title);
        }
        let c = self.content_rect(look);
        let x = (p.x - c.x).clamp(0, (c.w - 1).max(0));
        let y = (p.y - c.y).clamp(0, (c.h - 1).max(0));
        Some(Zone::Content(Point::new(x, y)))
    }

    /// Opaque parts of the window (screen coordinates), for occlusion culling: up to two
    /// rectangles avoiding the rounded corners.
    pub fn opaque(&self, look: &Look) -> [Rect; 2] {
        let d = self.decor(look);
        let r = d.radius;
        let f = self.frame;
        if r == 0 {
            return [f, Rect::EMPTY];
        }
        // The hairline border (left, right, bottom) is translucent: not part of the core.
        let b = d.border;
        [Rect::new(f.x + b, f.y + r, f.w - 2 * b, f.h - 2 * r), Rect::new(f.x + r, f.y, f.w - 2 * r, f.h - b)]
    }

    /// Re-renders the title bar cache if needed (which also invalidates the animation
    /// snapshot, drawn from it).
    pub fn refresh_title(&mut self, look: &Look, focused: bool, glyphs: &mut GlyphCache, icons: &mut IconCache) {
        let d = self.decor(look);
        let size = Size::new(self.frame.w.max(0), d.title);
        if !self.title_dirty && self.title_cache.size() == size {
            return;
        }
        self.title_dirty = false;
        self.snap_dirty = true;
        if self.title_cache.size() != size {
            self.title_cache = Surface::new(size.w, size.h);
        }
        let (btns, n) = self.buttons(look);
        let title = &self.title;
        let maximized = self.mode != Mode::Normal;
        let (hover, pressed, icon) = (self.hover, self.pressed, self.icon);
        let mut c = self.title_cache.canvas();
        c.clear(Color::TRANSPARENT);
        if size.h == 0 {
            return;
        }
        let r = d.radius as f32;
        let bg = if focused { look.title_bg } else { look.title_bg_idle };
        let full = Rect::new(0, 0, size.w, size.h);
        c.fill_rounded_rect(full, Radii::top(r), bg);
        let px = |v: i32| look.px(v);
        let l = look.line;
        if d.border > 0 {
            // The frame hairline: a rounded outline taller than the bar, clipped to it.
            c.stroke_rounded_rect(Rect::new(0, 0, size.w, size.h + 2 * d.radius + 2 * l), Radii::all(r), l as f32, look.border);
        }
        c.fill_rect(Rect::new(d.border, size.h - l, size.w - 2 * d.border, l), look.title_sep);
        let colors = &look.ui.colors;
        // App badge: the app icon on a soft accent tile.
        let bs = px(24);
        let badge = Rect::new(px(12), (size.h - bs) / 2, bs, bs);
        let (badge_bg, badge_fg) = if focused {
            (colors.accent_soft, colors.accent)
        } else {
            (Color::rgba(128, 140, 140, 30), look.title_fg_idle)
        };
        c.fill_rounded_rect(badge, look.pxf(7.0), badge_bg);
        icons.draw_centered(&mut c, icon, badge, px(16), badge_fg);
        // Title.
        let fg = if focused { look.title_fg } else { look.title_fg_idle };
        let style = TextStyle::new(look.ui.fonts.ui, look.pxf(14.0), fg);
        let lm = style.line_metrics();
        let baseline = ((size.h as f32 + lm.ascent - lm.descent) / 2.0) as i32;
        let left = badge.right() + px(10);
        let right = if n > 0 { btns[n - 1].1.x - px(8) } else { size.w - px(12) };
        draw_text_elided(&mut c, glyphs, &style, Point::new(left, baseline), title, (right - left).max(0) as f32);
        // Buttons.
        for (ctl, rect) in &btns[..n] {
            let hot = hover == Some(*ctl);
            let down = pressed == Some(*ctl);
            let mut ic = if focused { colors.text_dim } else { look.title_fg_idle };
            if hot || down {
                let fill = match (ctl, down) {
                    (Ctl::Close, false) => colors.danger,
                    (Ctl::Close, true) => colors.danger_hover,
                    (_, false) => look.btn_hover,
                    (_, true) => look.btn_press,
                };
                c.fill_rounded_rect(*rect, look.pxf(7.0), fill);
                ic = if *ctl == Ctl::Close { colors.on_danger } else { colors.text };
            }
            match ctl {
                Ctl::Maximize if maximized => {
                    // "Restore": two stacked squares.
                    let cx = rect.x + rect.w / 2;
                    let cy = rect.y + rect.h / 2;
                    let (a, b, n9) = (px(3), px(6), px(9));
                    let (rr, sw) = (look.pxf(2.0), look.pxf(1.4));
                    c.stroke_rounded_rect(Rect::new(cx - a, cy - b, n9, n9), rr, sw, ic);
                    c.fill_rounded_rect(Rect::new(cx - b, cy - a, n9, n9), rr, bg);
                    c.stroke_rounded_rect(Rect::new(cx - b, cy - a, n9, n9), rr, sw, ic);
                }
                Ctl::Maximize => icons.draw_centered(&mut c, Icon::Maximize, *rect, px(16), ic),
                Ctl::Minimize => icons.draw_centered(&mut c, Icon::Minimize, *rect, px(16), ic),
                Ctl::Close => icons.draw_centered(&mut c, Icon::Close, *rect, px(16), ic),
            }
        }
    }
}

pub(crate) fn decor_for(mode: Mode, look: &Look) -> Decor {
    match mode {
        Mode::Fullscreen => Decor { title: 0, border: 0, radius: 0 },
        Mode::Maximized if look.phone => Decor { title: 0, border: 0, radius: 0 },
        Mode::Maximized | Mode::TiledLeft | Mode::TiledRight => Decor { title: look.title_h, border: 0, radius: 0 },
        Mode::Normal => Decor { title: look.title_h, border: look.line, radius: look.radius },
    }
}

pub(crate) fn content_of(frame: Rect, d: Decor) -> Rect {
    Rect::new(frame.x + d.border, frame.y + d.title, frame.w - 2 * d.border, frame.h - d.title - d.border)
}

pub(crate) fn frame_for(content: Size, d: Decor) -> Size {
    Size::new(content.w + 2 * d.border, content.h + d.title + d.border)
}
