//! [`Grid`]: the rows of one screen buffer, stored as a ring so a full-screen scroll is O(1).

use alloc::vec::Vec;

use crate::cell::Row;

pub(crate) struct Grid {
    rows: Vec<Row>,
    /// Storage index of screen row 0.
    base: usize,
}

impl Grid {
    pub fn new(cols: usize, rows: usize) -> Grid {
        Grid {
            rows: (0..rows).map(|_| Row::new(cols)).collect(),
            base: 0,
        }
    }

    /// A grid made of `rows` (top to bottom).
    pub fn from_rows(rows: Vec<Row>) -> Grid {
        Grid { rows, base: 0 }
    }

    /// Takes the rows out in screen order.
    pub fn into_rows(mut self) -> Vec<Row> {
        self.rows.rotate_left(self.base);
        self.rows
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    #[inline]
    fn idx(&self, y: usize) -> usize {
        let i = self.base + y;
        if i >= self.rows.len() {
            i - self.rows.len()
        } else {
            i
        }
    }

    #[inline]
    pub fn row(&self, y: usize) -> &Row {
        &self.rows[self.idx(y)]
    }

    /// Mutable access; marks the row dirty.
    #[inline]
    pub fn row_mut(&mut self, y: usize) -> &mut Row {
        let i = self.idx(y);
        let r = &mut self.rows[i];
        r.dirty = true;
        r
    }

    /// Moves row 0 to the bottom (a one-line scroll of the whole grid). The caller clears it.
    pub fn rotate_up(&mut self) {
        self.base = self.idx(1 % self.rows.len().max(1));
    }

    pub fn swap(&mut self, a: usize, b: usize) {
        let (ia, ib) = (self.idx(a), self.idx(b));
        self.rows.swap(ia, ib);
    }

    pub fn set_all_dirty(&mut self) {
        for r in &mut self.rows {
            r.dirty = true;
        }
    }

    pub fn clear_dirty(&mut self) {
        for r in &mut self.rows {
            r.dirty = false;
        }
    }

    pub fn heap_bytes(&self) -> usize {
        self.rows.capacity() * core::mem::size_of::<Row>()
            + self
                .rows
                .iter()
                .map(|r| r.cells.capacity() * 12 + r.extras.capacity() * 8)
                .sum::<usize>()
    }
}
