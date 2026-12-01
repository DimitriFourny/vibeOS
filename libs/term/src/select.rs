//! Text selection over the scrollback and the screen: character, word and line selection,
//! and text extraction for the clipboard.
//!
//! Positions are `(line id, column)`: line ids are stable while lines scroll into the
//! scrollback, so a selection stays on its text as output arrives.

use alloc::borrow::Cow;
use alloc::string::String;

use crate::Terminal;
use crate::cell::Row;
use crate::screen::row_text;

/// Granularity of a selection (single, double, triple click).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SelectionKind {
    /// Character by character.
    #[default]
    Char,
    /// Whole words (double click).
    Word,
    /// Whole logical lines, including their wrapped continuations (triple click).
    Line,
}

/// `(line id, column)`.
pub(crate) type Pos = (u64, usize);

#[derive(Clone, Copy, Debug)]
pub(crate) struct Selection {
    pub anchor: Pos,
    pub head: Pos,
    pub kind: SelectionKind,
    /// A character selection only shows once the pointer moved.
    pub active: bool,
}

/// Characters that belong to a word besides letters and digits (paths, URLs, options).
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || "_-./~:@+%#?&=".contains(c)
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Class {
    Space,
    Word,
    Other(char),
}

fn class(c: Option<char>) -> Class {
    match c {
        None | Some(' ') => Class::Space,
        Some(c) if is_word(c) => Class::Word,
        Some(c) => Class::Other(c),
    }
}

impl Terminal {
    /// Id of the first line still available (oldest scrollback line).
    pub(crate) fn first_id(&self) -> u64 {
        let s = &self.screen;
        s.history.pushed - if s.alt { 0 } else { s.history.len() as u64 }
    }

    /// Id of view row `row` (with the current scroll offset).
    pub(crate) fn view_id(&self, row: usize) -> u64 {
        self.screen.history.pushed - self.offset as u64 + row as u64
    }

    /// The line with id `id`, decoded if it lives in the scrollback.
    pub(crate) fn line(&self, id: u64) -> Option<Cow<'_, Row>> {
        let s = &self.screen;
        let pushed = s.history.pushed;
        if id >= pushed {
            let y = (id - pushed) as usize;
            return (y < s.rows).then(|| Cow::Borrowed(s.grid().row(y)));
        }
        if s.alt || id < self.first_id() {
            return None;
        }
        let i = (id - self.first_id()) as usize;
        let mut r = Row::default();
        crate::history::decode(s.history.get(i), s.cols, &mut r);
        Some(Cow::Owned(r))
    }

    fn char_at(&self, p: Pos) -> Option<char> {
        let l = self.line(p.0)?;
        let cell = l.cells.get(p.1)?;
        if cell.c & crate::cell::SPACER != 0 && p.1 > 0 {
            return l.cells[p.1 - 1].ch();
        }
        cell.ch()
    }

    fn wrapped(&self, id: u64) -> bool {
        self.line(id).is_some_and(|l| l.wrapped)
    }

    /// Previous cell position, following wrapped lines.
    fn prev(&self, p: Pos) -> Option<Pos> {
        if p.1 > 0 {
            Some((p.0, p.1 - 1))
        } else if p.0 > self.first_id() && self.wrapped(p.0 - 1) {
            Some((p.0 - 1, self.screen.cols - 1))
        } else {
            None
        }
    }

    fn next(&self, p: Pos) -> Option<Pos> {
        if p.1 + 1 < self.screen.cols {
            Some((p.0, p.1 + 1))
        } else if self.wrapped(p.0) {
            Some((p.0 + 1, 0))
        } else {
            None
        }
    }

    fn word_bounds(&self, p: Pos) -> (Pos, Pos) {
        let k = class(self.char_at(p));
        let (mut a, mut b) = (p, p);
        if matches!(k, Class::Other(_)) {
            return (a, b);
        }
        let limit = 4 * self.screen.cols;
        for _ in 0..limit {
            match self.prev(a) {
                Some(q) if class(self.char_at(q)) == k => a = q,
                _ => break,
            }
        }
        for _ in 0..limit {
            match self.next(b) {
                Some(q) if class(self.char_at(q)) == k => b = q,
                _ => break,
            }
        }
        (a, b)
    }

    fn line_bounds(&self, p: Pos) -> (Pos, Pos) {
        let (mut a, mut b) = (p.0, p.0);
        let first = self.first_id();
        while a > first && self.wrapped(a - 1) && p.0 - a < 1000 {
            a -= 1;
        }
        while self.wrapped(b) && b - p.0 < 1000 {
            b += 1;
        }
        ((a, 0), (b, self.screen.cols - 1))
    }

    /// The selected range, expanded to words/lines, inclusive and ordered.
    pub(crate) fn sel_range(&self) -> Option<(Pos, Pos)> {
        let s = self.selection?;
        if !s.active {
            return None;
        }
        let (lo, hi) = if s.anchor <= s.head {
            (s.anchor, s.head)
        } else {
            (s.head, s.anchor)
        };
        let r = match s.kind {
            SelectionKind::Char => (lo, hi),
            SelectionKind::Word => (self.word_bounds(lo).0, self.word_bounds(hi).1),
            SelectionKind::Line => (self.line_bounds(lo).0, self.line_bounds(hi).1),
        };
        // Clamp to lines that still exist.
        let first = self.first_id();
        if r.1.0 < first {
            return None;
        }
        Some((if r.0.0 < first { (first, 0) } else { r.0 }, r.1))
    }

    /// Selected text with wrapped lines joined and trailing blanks of each line removed.
    pub(crate) fn sel_text(&self) -> Option<String> {
        let ((a, ax), (b, bx)) = self.sel_range()?;
        let mut out = String::new();
        let cols = self.screen.cols;
        for id in a..=b {
            let Some(l) = self.line(id) else { break };
            let x0 = if id == a { ax } else { 0 };
            let mut x1 = if id == b { bx + 1 } else { cols };
            if !l.wrapped {
                // Blanks after the end of the line's content are not text.
                let end = l
                    .cells
                    .iter()
                    .rposition(|c| c.ch().is_some_and(|c| c != ' '))
                    .map_or(0, |i| i + 1);
                x1 = x1.min(end);
            }
            if x0 < x1 {
                out.push_str(&row_text(&l, x0, x1, false));
            }
            if id != b && !l.wrapped {
                out.push('\n');
            }
        }
        Some(out)
    }
}
