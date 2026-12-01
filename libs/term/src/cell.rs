//! Grid cells and rows: the packed 12-byte [`Cell`] and a screen [`Row`].
//!
//! A cell is three `u32`s: the character (21 bits) with eleven attribute flags packed above it,
//! and the foreground/background colours in a tagged form (default / palette index / RGB) that
//! is resolved against the colour scheme only when painting.

use alloc::vec;
use alloc::vec::Vec;

/// Bits of [`Cell::c`] holding the character (`0` = an empty, never-written cell).
pub(crate) const CHAR_MASK: u32 = 0x001F_FFFF;
/// Bold (bright font weight; optionally brightens palette colours 0–7).
pub(crate) const BOLD: u32 = 1 << 21;
/// Faint / dim.
pub(crate) const DIM: u32 = 1 << 22;
/// Italic (drawn as synthetic oblique).
pub(crate) const ITALIC: u32 = 1 << 23;
/// Underline style, two bits: single, double, curly (both bits).
pub(crate) const UL_SINGLE: u32 = 1 << 24;
pub(crate) const UL_DOUBLE: u32 = 1 << 25;
pub(crate) const UL_MASK: u32 = UL_SINGLE | UL_DOUBLE;
/// Reverse video.
pub(crate) const INVERSE: u32 = 1 << 26;
/// Concealed.
pub(crate) const HIDDEN: u32 = 1 << 27;
/// Crossed out.
pub(crate) const STRIKE: u32 = 1 << 28;
/// First cell of a double-width character.
pub(crate) const WIDE: u32 = 1 << 29;
/// Second cell of a double-width character, or (at the right margin, not preceded by a wide
/// head) the padding left when a wide character wrapped early to the next line.
pub(crate) const SPACER: u32 = 1 << 30;
/// The row's `extras` list holds combining marks for this cell.
pub(crate) const EXTRA: u32 = 1 << 31;
/// Attribute bits set by SGR (everything except the structural bits).
pub(crate) const SGR_MASK: u32 = BOLD | DIM | ITALIC | UL_MASK | INVERSE | HIDDEN | STRIKE;

/// Packed colour tags: `0` is the default colour of the role (fg or bg).
pub(crate) const COLOR_DEFAULT: u32 = 0;
const TAG_INDEXED: u32 = 0x0100_0000;
const TAG_RGB: u32 = 0x0200_0000;

/// A palette index as a packed colour.
#[inline]
pub(crate) const fn indexed(i: u8) -> u32 {
    TAG_INDEXED | i as u32
}

/// A truecolour value as a packed colour.
#[inline]
pub(crate) const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    TAG_RGB | (r as u32) << 16 | (g as u32) << 8 | b as u32
}

/// Decoded form of a packed colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PColor {
    Default,
    Indexed(u8),
    Rgb(u32),
}

#[inline]
pub(crate) fn unpack(c: u32) -> PColor {
    match c & 0xFF00_0000 {
        TAG_INDEXED => PColor::Indexed(c as u8),
        TAG_RGB => PColor::Rgb(c & 0x00FF_FFFF),
        _ => PColor::Default,
    }
}

/// One character cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) struct Cell {
    /// Character (low 21 bits) and flags.
    pub c: u32,
    /// Packed foreground colour.
    pub fg: u32,
    /// Packed background colour.
    pub bg: u32,
}

impl Cell {
    /// An empty cell with the given background (erase uses the current background, as xterm).
    #[inline]
    pub const fn blank(bg: u32) -> Cell {
        Cell { c: 0, fg: 0, bg }
    }

    /// The character, `None` for an empty cell.
    #[inline]
    pub fn ch(&self) -> Option<char> {
        match self.c & CHAR_MASK {
            0 => None,
            v => char::from_u32(v),
        }
    }

    /// True for a cell nobody wrote to, with default colours and no attributes.
    #[inline]
    pub fn is_pristine(&self) -> bool {
        self.c == 0 && self.fg == 0 && self.bg == 0
    }
}

/// One screen line.
#[derive(Clone, Debug, Default)]
pub(crate) struct Row {
    pub cells: Vec<Cell>,
    /// The line continues on the next row (it was wrapped by autowrap, not by a newline).
    pub wrapped: bool,
    /// Changed since the renderer last looked at it.
    pub dirty: bool,
    /// Combining marks: `(column, mark)` for cells flagged [`EXTRA`]. Bounded per row.
    pub extras: Vec<(u16, char)>,
}

/// Combining marks kept per row at most (more are dropped).
pub(crate) const MAX_EXTRAS_PER_ROW: usize = 64;
/// Combining marks kept per cell at most.
pub(crate) const MAX_EXTRAS_PER_CELL: usize = 3;

impl Row {
    pub fn new(cols: usize) -> Row {
        Row {
            cells: vec![Cell::default(); cols],
            wrapped: false,
            dirty: true,
            extras: Vec::new(),
        }
    }

    /// Clears the row to blank cells of background `bg`, keeping its width.
    pub fn reset(&mut self, bg: u32) {
        self.cells.fill(Cell::blank(bg));
        self.wrapped = false;
        self.dirty = true;
        self.extras.clear();
    }

    /// Resizes to `cols` cells (new cells blank, cut cells dropped).
    pub fn set_width(&mut self, cols: usize) {
        self.cells.resize(cols, Cell::default());
        if let Some(last) = self.cells.last_mut()
            && last.c & WIDE != 0
        {
            *last = Cell::blank(last.bg);
        }
        self.extras.retain(|&(x, _)| (x as usize) < cols);
        self.dirty = true;
    }

    /// Drops combining marks of columns `x0..x1` (called before cells there are rewritten).
    #[inline]
    pub fn drop_extras(&mut self, x0: usize, x1: usize) {
        if !self.extras.is_empty() {
            self.extras
                .retain(|&(x, _)| (x as usize) < x0 || (x as usize) >= x1);
        }
    }

    /// Number of cells up to and including the last one that is not pristine.
    pub fn used_len(&self) -> usize {
        self.cells
            .iter()
            .rposition(|c| !c.is_pristine())
            .map_or(0, |i| i + 1)
    }

    /// Combining marks of column `x`.
    pub fn extras_at(&self, x: usize) -> impl Iterator<Item = char> + '_ {
        self.extras
            .iter()
            .filter(move |&&(c, _)| c as usize == x)
            .map(|&(_, m)| m)
    }
}
