//! [`Region`]: a small, allocation-free set of damage rectangles.

use crate::geom::{Point, Rect};

/// Maximum number of rectangles a [`Region`] keeps before it starts merging aggressively.
pub const REGION_CAPACITY: usize = 16;

/// A bounded list of rectangles used for damage tracking.
///
/// The region never allocates and holds at most [`REGION_CAPACITY`] rectangles. Adding a
/// rectangle drops it if it is already covered, removes stored rectangles it covers, merges it
/// with a neighbour when the union wastes few pixels, and — when full — merges it with the
/// neighbour whose union grows the least. The result always *covers* everything added (it may
/// cover a bit more), which is what damage tracking needs. Rectangles may still overlap slightly.
#[derive(Clone, Debug)]
pub struct Region {
    rects: [Rect; REGION_CAPACITY],
    len: usize,
}

impl Default for Region {
    fn default() -> Self {
        Region::new()
    }
}

/// Pixels a merge may add beyond the two inputs and still count as "cheap".
fn merge_waste_ok(a: &Rect, b: &Rect, u: &Rect) -> bool {
    let overlap = a.intersect(b).area();
    let covered = a.area() + b.area() - overlap;
    let waste = u.area() - covered;
    // Merging is worth it when it wastes little relative to the work saved: a fixed slack
    // (per-rect overhead of a blit is roughly a few hundred pixels) plus 1/8 of the union.
    waste <= 1024 || waste * 8 <= u.area()
}

impl Region {
    /// An empty region.
    pub const fn new() -> Region {
        Region { rects: [Rect::EMPTY; REGION_CAPACITY], len: 0 }
    }

    /// A region holding one rectangle.
    pub fn from_rect(r: Rect) -> Region {
        let mut reg = Region::new();
        reg.add(r);
        reg
    }

    /// Removes every rectangle.
    pub fn clear(&mut self) {
        self.len = 0;
    }

    /// True if the region covers nothing.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Number of stored rectangles.
    pub fn len(&self) -> usize {
        self.len
    }

    /// The stored rectangles (non-empty, in no particular order).
    pub fn rects(&self) -> &[Rect] {
        &self.rects[..self.len]
    }

    /// Iterates over the stored rectangles.
    pub fn iter(&self) -> core::slice::Iter<'_, Rect> {
        self.rects().iter()
    }

    /// Bounding box of the whole region (empty if the region is empty).
    pub fn bounds(&self) -> Rect {
        self.rects().iter().fold(Rect::EMPTY, |acc, r| acc.union(r))
    }

    /// Total number of pixels in the stored rectangles (overlaps counted twice).
    pub fn area(&self) -> u64 {
        self.rects().iter().map(Rect::area).sum()
    }

    /// True if `p` is inside any rectangle.
    pub fn contains(&self, p: Point) -> bool {
        self.rects().iter().any(|r| r.contains(p))
    }

    /// True if `r` overlaps any rectangle.
    pub fn intersects(&self, r: &Rect) -> bool {
        self.rects().iter().any(|x| x.intersects(r))
    }

    fn remove(&mut self, i: usize) -> Rect {
        let r = self.rects[i];
        self.len -= 1;
        self.rects[i] = self.rects[self.len];
        r
    }

    /// Adds a rectangle to the region (empty rectangles are ignored).
    pub fn add(&mut self, r: Rect) {
        if r.is_empty() {
            return;
        }
        let mut r = r;
        loop {
            if self.rects().iter().any(|e| e.contains_rect(&r)) {
                return;
            }
            // Drop stored rectangles covered by `r`.
            let mut i = 0;
            while i < self.len {
                if r.contains_rect(&self.rects[i]) {
                    self.remove(i);
                } else {
                    i += 1;
                }
            }
            // Merge with a cheap neighbour, then re-run (the union may swallow others).
            let cheap = (0..self.len).find(|&i| {
                let u = self.rects[i].union(&r);
                merge_waste_ok(&self.rects[i], &r, &u)
            });
            if let Some(i) = cheap {
                let e = self.remove(i);
                r = e.union(&r);
                continue;
            }
            if self.len < REGION_CAPACITY {
                self.rects[self.len] = r;
                self.len += 1;
                return;
            }
            // Full: merge with the neighbour that grows the least.
            let mut best = 0;
            let mut best_growth = u64::MAX;
            for (i, e) in self.rects().iter().enumerate() {
                let g = e.union(&r).area() - e.area();
                if g < best_growth {
                    best_growth = g;
                    best = i;
                }
            }
            let e = self.remove(best);
            r = e.union(&r);
        }
    }

    /// Adds every rectangle of `other`.
    pub fn add_region(&mut self, other: &Region) {
        for r in other.iter() {
            self.add(*r);
        }
    }

    /// Re-runs merging over all stored rectangles until no cheap merge remains.
    pub fn coalesce(&mut self) {
        let old = self.clone();
        self.clear();
        // Larger rectangles first so smaller ones get absorbed.
        let mut tmp = old.rects;
        let n = old.len;
        tmp[..n].sort_unstable_by_key(|r| core::cmp::Reverse(r.area()));
        for r in &tmp[..n] {
            self.add(*r);
        }
    }

    /// Intersects every rectangle with `clip`, dropping those that become empty.
    pub fn clip_to(&mut self, clip: &Rect) {
        let mut i = 0;
        while i < self.len {
            let c = self.rects[i].intersect(clip);
            if c.is_empty() {
                self.remove(i);
            } else {
                self.rects[i] = c;
                i += 1;
            }
        }
    }

    /// Moves every rectangle by `(dx, dy)`.
    pub fn translate(&mut self, dx: i32, dy: i32) {
        for r in &mut self.rects[..self.len] {
            *r = r.translate(dx, dy);
        }
    }
}

impl<'a> IntoIterator for &'a Region {
    type Item = &'a Rect;
    type IntoIter = core::slice::Iter<'a, Rect>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn covered(reg: &Region, r: &Rect) -> bool {
        (r.y..r.bottom()).all(|y| (r.x..r.right()).all(|x| reg.contains(Point::new(x, y))))
    }

    #[test]
    fn add_contained_and_containing() {
        let mut reg = Region::new();
        reg.add(Rect::new(0, 0, 100, 100));
        reg.add(Rect::new(10, 10, 5, 5));
        assert_eq!(reg.len(), 1);
        reg.add(Rect::new(-10, -10, 200, 200));
        assert_eq!(reg.rects(), &[Rect::new(-10, -10, 200, 200)]);
        reg.add(Rect::EMPTY);
        reg.add(Rect::new(0, 0, -5, 5));
        assert_eq!(reg.len(), 1);
    }

    #[test]
    fn adjacent_merge_and_far_apart() {
        let mut reg = Region::new();
        reg.add(Rect::new(0, 0, 100, 20));
        reg.add(Rect::new(100, 0, 100, 20));
        assert_eq!(reg.rects(), &[Rect::new(0, 0, 200, 20)]);
        reg.add(Rect::new(1000, 1000, 50, 50));
        assert_eq!(reg.len(), 2);
        assert_eq!(reg.bounds(), Rect::new(0, 0, 1050, 1050));
        reg.clear();
        assert!(reg.is_empty());
        assert!(reg.bounds().is_empty());
    }

    #[test]
    fn capacity_overflow_still_covers_everything() {
        let mut reg = Region::new();
        let mut added = alloc::vec::Vec::new();
        for i in 0..100 {
            let r = Rect::new((i * 97) % 1500, (i * 61) % 900, 20, 20);
            reg.add(r);
            added.push(r);
            assert!(reg.len() <= REGION_CAPACITY);
        }
        for r in &added {
            assert!(covered(&reg, r));
        }
        let before = reg.area();
        reg.coalesce();
        assert!(reg.area() <= before + 1_000_000);
        for r in &added {
            assert!(covered(&reg, r));
        }
    }

    #[test]
    fn clip_and_translate() {
        let mut reg = Region::new();
        reg.add(Rect::new(0, 0, 10, 10));
        reg.add(Rect::new(500, 500, 10, 10));
        reg.clip_to(&Rect::new(5, 5, 100, 100));
        assert_eq!(reg.rects(), &[Rect::new(5, 5, 5, 5)]);
        reg.translate(-5, -5);
        assert_eq!(reg.rects(), &[Rect::new(0, 0, 5, 5)]);
        assert!(reg.intersects(&Rect::new(4, 4, 1, 1)));
        assert!(!reg.intersects(&Rect::new(5, 5, 1, 1)));
    }
}
