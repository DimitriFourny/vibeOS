//! The widget tree's storage: [`WidgetId`] handles, layout properties and the node arena.

use alloc::string::String;
use alloc::vec::Vec;

use vibe_gfx::{Rect, Size};

use crate::anim::Anim;
use crate::widgets::Kind;

/// A handle to a widget in a [`Ui`](crate::Ui). Cheap to copy and store in app structs.
///
/// Handles are generational: after a widget is removed (e.g. by
/// [`Ui::rebuild`](crate::Ui::rebuild)) its old handle is simply ignored by every method.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WidgetId {
    pub(crate) index: u32,
    pub(crate) generation: u32,
}

impl WidgetId {
    /// A handle that refers to nothing (useful as a placeholder in app structs).
    pub const NONE: WidgetId = WidgetId { index: u32::MAX, generation: 0 };
}

impl Default for WidgetId {
    fn default() -> Self {
        WidgetId::NONE
    }
}

/// Cross-axis alignment of a child (and, for stacks, alignment on both axes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Align {
    /// Left / top.
    #[default]
    Start,
    /// Centred.
    Center,
    /// Right / bottom.
    End,
    /// Fill the available space.
    Stretch,
}

/// Main-axis distribution of the children of a row or column (used when no child is
/// flexible and there is free space).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Justify {
    /// Pack at the start.
    #[default]
    Start,
    /// Centre the group.
    Center,
    /// Pack at the end.
    End,
    /// First child at the start, last at the end, equal gaps between.
    SpaceBetween,
}

/// Padding around a container's content, in logical units (see [`Scale`](crate::Scale)).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Insets {
    /// Left.
    pub left: i32,
    /// Top.
    pub top: i32,
    /// Right.
    pub right: i32,
    /// Bottom.
    pub bottom: i32,
}

impl Insets {
    /// The same padding on every side.
    pub const fn all(v: i32) -> Insets {
        Insets { left: v, top: v, right: v, bottom: v }
    }
    /// `x` on the left and right, `y` on top and bottom.
    pub const fn xy(x: i32, y: i32) -> Insets {
        Insets { left: x, top: y, right: x, bottom: y }
    }
    /// Explicit sides.
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Insets {
        Insets { left, top, right, bottom }
    }
    pub(crate) fn h(&self) -> i32 {
        self.left + self.right
    }
    pub(crate) fn v(&self) -> i32 {
        self.top + self.bottom
    }
    pub(crate) fn shrink(&self, r: Rect) -> Rect {
        Rect::new(r.x + self.left, r.y + self.top, (r.w - self.h()).max(0), (r.h - self.v()).max(0))
    }
    /// The same insets in physical pixels at `s`.
    pub fn scaled(&self, s: crate::Scale) -> Insets {
        Insets { left: s.px(self.left), top: s.px(self.top), right: s.px(self.right), bottom: s.px(self.bottom) }
    }
}

/// Per-widget layout properties, set through the builder methods (`width`, `flex`, ...).
/// Sizes are logical units; layout works on [`LayoutProps::scaled`] copies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LayoutProps {
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub min: Size,
    pub max: Size,
    /// Share of the free main-axis space in a row/column (0 = use the intrinsic size).
    pub flex: u16,
    /// Cross-axis alignment override.
    pub align: Option<Align>,
}

impl Default for LayoutProps {
    fn default() -> Self {
        LayoutProps { width: None, height: None, min: Size::new(0, 0), max: Size::new(i32::MAX, i32::MAX), flex: 0, align: None }
    }
}

impl LayoutProps {
    /// The same properties with sizes in physical pixels at `s`.
    #[inline]
    pub fn scaled(&self, s: crate::Scale) -> LayoutProps {
        if s.is_one() {
            return *self;
        }
        LayoutProps {
            width: self.width.map(|v| s.px(v)),
            height: self.height.map(|v| s.px(v)),
            min: Size::new(s.px(self.min.w), s.px(self.min.h)),
            max: Size::new(s.px(self.max.w), s.px(self.max.h)),
            ..*self
        }
    }

    /// Applies fixed/min/max to an intrinsic size.
    pub fn constrain(&self, s: Size) -> Size {
        let w = self.width.unwrap_or(s.w).max(self.min.w).min(self.max.w).max(0);
        let h = self.height.unwrap_or(s.h).max(self.min.h).min(self.max.h).max(0);
        Size::new(w, h)
    }

    /// The width available to the content given `avail` for the whole widget.
    pub fn content_avail(&self, avail: i32) -> i32 {
        let a = self.width.unwrap_or(avail).min(self.max.w);
        a.max(self.min.w).max(0)
    }
}

pub(crate) const NIL: u32 = u32::MAX;

pub(crate) mod flag {
    pub const VISIBLE: u16 = 1;
    pub const ENABLED: u16 = 2;
    pub const HOVER: u16 = 4;
    pub const PRESSED: u16 = 8;
    pub const FOCUSED: u16 = 16;
    /// The node's measured size (or its subtree's layout) must be recomputed.
    pub const DIRTY: u16 = 32;
    /// Never laid out yet (its rect is meaningless).
    pub const FRESH: u16 = 64;
}

/// Two-entry cache of `measure(avail_w) -> size`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct MeasureCache {
    pub entries: [(i32, Size); 2],
    pub len: u8,
}

impl MeasureCache {
    pub fn get(&self, avail: i32) -> Option<Size> {
        self.entries[..self.len as usize].iter().find(|e| e.0 == avail).map(|e| e.1)
    }
    pub fn put(&mut self, avail: i32, s: Size) {
        if (self.len as usize) < 2 {
            self.entries[self.len as usize] = (avail, s);
            self.len += 1;
        } else {
            self.entries[1] = self.entries[0];
            self.entries[0] = (avail, s);
        }
    }
    pub fn clear(&mut self) {
        self.len = 0;
    }
}

pub(crate) struct Node {
    pub generation: u32,
    pub alive: bool,
    pub parent: u32,
    pub children: Vec<u32>,
    pub kind: Kind,
    pub lp: LayoutProps,
    /// Absolute rectangle in window coordinates.
    pub rect: Rect,
    /// Absolute clip inherited from scrolling ancestors (and the window).
    pub clip: Rect,
    /// Union of what this subtree may paint (clipped), for damage/paint culling.
    pub bounds: Rect,
    pub flags: u16,
    pub cache: MeasureCache,
    pub hover: Anim,
    pub tooltip: Option<String>,
}

impl Node {
    pub fn new(kind: Kind, generation: u32) -> Node {
        Node {
            generation,
            alive: true,
            parent: NIL,
            children: Vec::new(),
            kind,
            lp: LayoutProps::default(),
            rect: Rect::EMPTY,
            clip: Rect::EMPTY,
            bounds: Rect::EMPTY,
            flags: flag::VISIBLE | flag::ENABLED | flag::DIRTY | flag::FRESH,
            cache: MeasureCache::default(),
            hover: Anim::new(0),
            tooltip: None,
        }
    }

    #[inline]
    pub fn has(&self, f: u16) -> bool {
        self.flags & f != 0
    }

    #[inline]
    pub fn set(&mut self, f: u16, on: bool) {
        if on {
            self.flags |= f;
        } else {
            self.flags &= !f;
        }
    }

    /// What this node itself may paint: its rect plus `overdraw` pixels of room for focus
    /// rings (see [`overdraw`]).
    pub fn paint_rect(&self, overdraw: i32) -> Rect {
        self.rect.outset(overdraw).intersect(&self.clip)
    }
}

/// Pixels a widget may paint outside its rect at 100 % (focus rings).
pub(crate) const OVERDRAW: i32 = 3;

/// [`OVERDRAW`] at the theme's scale.
pub(crate) fn overdraw(t: &crate::Theme) -> i32 {
    t.px(OVERDRAW)
}
