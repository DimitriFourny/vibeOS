//! Integer geometry: [`Point`], [`Size`], [`Rect`], plus the float [`PointF`] used by paths.
//!
//! Every operation saturates instead of overflowing, so arbitrary (even hostile) coordinates
//! are safe to pass anywhere in the crate.

/// A point in integer pixel coordinates (y grows downwards).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Point {
    /// Horizontal coordinate.
    pub x: i32,
    /// Vertical coordinate (down is positive).
    pub y: i32,
}

impl Point {
    /// The origin `(0, 0)`.
    pub const ZERO: Point = Point { x: 0, y: 0 };

    /// Creates a point.
    pub const fn new(x: i32, y: i32) -> Point {
        Point { x, y }
    }

    /// Returns the point moved by `(dx, dy)`.
    pub const fn offset(self, dx: i32, dy: i32) -> Point {
        Point { x: self.x.saturating_add(dx), y: self.y.saturating_add(dy) }
    }
}

/// A width/height pair. Negative values are treated as zero by consumers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Size {
    /// Width in pixels.
    pub w: i32,
    /// Height in pixels.
    pub h: i32,
}

impl Size {
    /// Creates a size.
    pub const fn new(w: i32, h: i32) -> Size {
        Size { w, h }
    }

    /// True if either dimension is `<= 0`.
    pub const fn is_empty(self) -> bool {
        self.w <= 0 || self.h <= 0
    }
}

/// A point with `f32` coordinates, used by paths and anti-aliased shapes.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PointF {
    /// Horizontal coordinate.
    pub x: f32,
    /// Vertical coordinate (down is positive).
    pub y: f32,
}

impl PointF {
    /// Creates a point.
    pub const fn new(x: f32, y: f32) -> PointF {
        PointF { x, y }
    }
}

/// An axis-aligned rectangle: `x..x+w` × `y..y+h` (right/bottom edges exclusive).
///
/// A rectangle with `w <= 0` or `h <= 0` is empty; empty rectangles never draw anything.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    /// Left edge.
    pub x: i32,
    /// Top edge.
    pub y: i32,
    /// Width.
    pub w: i32,
    /// Height.
    pub h: i32,
}

#[inline]
fn clamp_i64(v: i64) -> i32 {
    v.clamp(i32::MIN as i64, i32::MAX as i64) as i32
}

impl Rect {
    /// The empty rectangle at the origin.
    pub const EMPTY: Rect = Rect { x: 0, y: 0, w: 0, h: 0 };

    /// Creates a rectangle from its top-left corner and size.
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }

    /// Creates a rectangle from two corners (`x1`/`y1` exclusive). Inverted corners give an
    /// empty rectangle.
    pub fn from_ltrb(x0: i32, y0: i32, x1: i32, y1: i32) -> Rect {
        Rect {
            x: x0,
            y: y0,
            w: clamp_i64((x1 as i64 - x0 as i64).max(0)),
            h: clamp_i64((y1 as i64 - y0 as i64).max(0)),
        }
    }

    /// Creates a rectangle at `origin` with `size`.
    pub const fn from_origin_size(origin: Point, size: Size) -> Rect {
        Rect { x: origin.x, y: origin.y, w: size.w, h: size.h }
    }

    /// Right edge (exclusive), saturating.
    #[inline]
    pub const fn right(&self) -> i32 {
        self.x.saturating_add(if self.w > 0 { self.w } else { 0 })
    }

    /// Bottom edge (exclusive), saturating.
    #[inline]
    pub const fn bottom(&self) -> i32 {
        self.y.saturating_add(if self.h > 0 { self.h } else { 0 })
    }

    /// Top-left corner.
    pub const fn origin(&self) -> Point {
        Point { x: self.x, y: self.y }
    }

    /// Width and height.
    pub const fn size(&self) -> Size {
        Size { w: self.w, h: self.h }
    }

    /// True if the rectangle covers no pixel.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    /// Number of pixels covered (0 for empty rectangles).
    pub fn area(&self) -> u64 {
        if self.is_empty() { 0 } else { self.w as u64 * self.h as u64 }
    }

    /// True if `p` lies inside the rectangle.
    pub fn contains(&self, p: Point) -> bool {
        p.x >= self.x && p.y >= self.y && p.x < self.right() && p.y < self.bottom()
    }

    /// True if `other` lies entirely inside `self`. An empty `other` is contained in anything.
    pub fn contains_rect(&self, other: &Rect) -> bool {
        other.is_empty()
            || (!self.is_empty()
                && other.x >= self.x
                && other.y >= self.y
                && other.right() <= self.right()
                && other.bottom() <= self.bottom())
    }

    /// The overlapping part of both rectangles (empty if they do not overlap).
    pub fn intersect(&self, other: &Rect) -> Rect {
        if self.is_empty() || other.is_empty() {
            return Rect::EMPTY;
        }
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = self.right().min(other.right());
        let y1 = self.bottom().min(other.bottom());
        if x1 <= x0 || y1 <= y0 { Rect::EMPTY } else { Rect::from_ltrb(x0, y0, x1, y1) }
    }

    /// True if the rectangles share at least one pixel.
    pub fn intersects(&self, other: &Rect) -> bool {
        !self.intersect(other).is_empty()
    }

    /// The smallest rectangle containing both. Empty inputs are ignored.
    pub fn union(&self, other: &Rect) -> Rect {
        if self.is_empty() {
            return *other;
        }
        if other.is_empty() {
            return *self;
        }
        Rect::from_ltrb(
            self.x.min(other.x),
            self.y.min(other.y),
            self.right().max(other.right()),
            self.bottom().max(other.bottom()),
        )
    }

    /// Shrinks the rectangle by `dx` on the left and right and `dy` on top and bottom
    /// (negative values grow it). Over-shrinking yields an empty rectangle.
    pub fn inset(&self, dx: i32, dy: i32) -> Rect {
        let w = self.w as i64 - 2 * dx as i64;
        let h = self.h as i64 - 2 * dy as i64;
        Rect {
            x: self.x.saturating_add(dx),
            y: self.y.saturating_add(dy),
            w: clamp_i64(w.max(0)),
            h: clamp_i64(h.max(0)),
        }
    }

    /// Grows the rectangle by `n` pixels on every side.
    pub fn outset(&self, n: i32) -> Rect {
        self.inset(n.saturating_neg(), n.saturating_neg())
    }

    /// Returns the rectangle moved by `(dx, dy)`.
    pub const fn translate(&self, dx: i32, dy: i32) -> Rect {
        Rect { x: self.x.saturating_add(dx), y: self.y.saturating_add(dy), w: self.w, h: self.h }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intersect_union() {
        let a = Rect::new(0, 0, 10, 10);
        let b = Rect::new(5, 5, 10, 10);
        assert_eq!(a.intersect(&b), Rect::new(5, 5, 5, 5));
        assert_eq!(a.union(&b), Rect::new(0, 0, 15, 15));
        assert!(a.intersect(&Rect::new(10, 0, 5, 5)).is_empty());
        assert_eq!(a.union(&Rect::EMPTY), a);
        assert_eq!(Rect::EMPTY.union(&a), a);
        assert!(a.intersect(&Rect::new(3, 3, -4, 5)).is_empty());
    }

    #[test]
    fn contains() {
        let a = Rect::new(-5, -5, 10, 10);
        assert!(a.contains(Point::new(-5, -5)));
        assert!(a.contains(Point::new(4, 4)));
        assert!(!a.contains(Point::new(5, 4)));
        assert!(a.contains_rect(&Rect::new(0, 0, 5, 5)));
        assert!(!a.contains_rect(&Rect::new(0, 0, 6, 5)));
        assert!(a.contains_rect(&Rect::EMPTY));
        assert!(!Rect::EMPTY.contains(Point::ZERO));
    }

    #[test]
    fn inset_translate_saturate() {
        let a = Rect::new(0, 0, 10, 10);
        assert_eq!(a.inset(2, 3), Rect::new(2, 3, 6, 4));
        assert!(a.inset(6, 0).is_empty());
        assert_eq!(a.outset(1), Rect::new(-1, -1, 12, 12));
        let huge = Rect::new(i32::MAX - 5, i32::MIN, i32::MAX, i32::MAX);
        assert_eq!(huge.right(), i32::MAX);
        let t = huge.translate(100, -100);
        assert_eq!(t.x, i32::MAX);
        assert_eq!(t.y, i32::MIN);
        let big = Rect::new(i32::MIN, i32::MIN, i32::MAX, i32::MAX).outset(i32::MAX);
        assert!(!big.is_empty());
        assert_eq!(Rect::from_ltrb(5, 5, 0, 0), Rect::new(5, 5, 0, 0));
        assert_eq!(Rect::from_ltrb(i32::MIN, 0, i32::MAX, 1).w, i32::MAX);
    }
}
