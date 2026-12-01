//! Resize with reflow: rows joined by autowrap are re-wrapped at the new width, in the
//! primary screen and in the scrollback, and the cursor keeps its place in the text.

use alloc::vec::Vec;

use crate::cell::*;
use crate::grid::Grid;
use crate::history::{self, History};

/// A logical line: the cells of rows joined by autowrap, without wide-character spacers.
#[derive(Default)]
struct Line {
    cells: Vec<Cell>,
    /// `(cell index, mark)`.
    extras: Vec<(usize, char)>,
}

/// Joins physical rows into logical lines.
#[derive(Default)]
struct Joiner {
    lines: Vec<Line>,
    cur: Line,
    /// `(line index, cell offset)` of the cursor.
    cursor: Option<(usize, usize)>,
}

impl Joiner {
    /// Adds a row; `cursor_x` is the cursor column if it is on this row (one past the last
    /// column when a wrap is pending).
    fn add(&mut self, row: &Row, cursor_x: Option<usize>) {
        let mut n = if row.wrapped {
            row.cells.len()
        } else {
            row.used_len()
        };
        // A spacer at the margin not belonging to a wide character is wrap padding.
        if row.wrapped
            && n > 0
            && row.cells[n - 1].c & SPACER != 0
            && (n < 2 || row.cells[n - 2].c & WIDE == 0)
        {
            n -= 1;
        }
        for x in 0..n {
            if cursor_x == Some(x) {
                self.cursor = Some((self.lines.len(), self.cur.cells.len()));
            }
            let cell = row.cells[x];
            if cell.c & SPACER != 0 {
                continue;
            }
            self.cur.cells.push(cell);
            if cell.c & EXTRA != 0 {
                let i = self.cur.cells.len() - 1;
                self.cur.extras.extend(row.extras_at(x).map(|m| (i, m)));
            }
        }
        if let Some(cx) = cursor_x
            && cx >= n
        {
            self.cursor = Some((self.lines.len(), self.cur.cells.len() + (cx - n)));
        }
        if !row.wrapped {
            self.finish();
        }
    }

    fn finish(&mut self) {
        let l = core::mem::take(&mut self.cur);
        self.lines.push(l);
    }
}

/// Wraps a logical line into rows of `cols` cells, appended to `out`. If `cursor` (a cell
/// offset) is given, returns its `(row index in out, x, pending)`.
fn wrap(
    line: &Line,
    cols: usize,
    out: &mut Vec<Row>,
    cursor: Option<usize>,
) -> Option<(usize, usize, bool)> {
    let mut row = Row::new(cols);
    let mut x = 0;
    let mut found = None;
    let mut extras = line.extras.iter().peekable();
    for (i, &cell) in line.cells.iter().enumerate() {
        let w = if cell.c & WIDE != 0 { 2 } else { 1 };
        if x + w > cols {
            if x < cols {
                row.cells[x] = Cell {
                    c: SPACER,
                    fg: 0,
                    bg: 0,
                };
            }
            row.wrapped = true;
            out.push(core::mem::replace(&mut row, Row::new(cols)));
            x = 0;
        }
        if cursor == Some(i) {
            found = Some((out.len(), x, false));
        }
        row.cells[x] = cell;
        if w == 2 {
            row.cells[x + 1] = Cell {
                c: (cell.c & SGR_MASK) | SPACER,
                fg: cell.fg,
                bg: cell.bg,
            };
        }
        while let Some(&&(ei, m)) = extras.peek() {
            if ei > i {
                break;
            }
            if ei == i {
                row.extras.push((x as u16, m));
            }
            extras.next();
        }
        x += w;
    }
    if found.is_none()
        && let Some(off) = cursor
    {
        let cx = x + off.saturating_sub(line.cells.len());
        found = Some(if cx < cols {
            (out.len(), cx, false)
        } else {
            (out.len(), cols - 1, true)
        });
    }
    out.push(row);
    found
}

/// Re-wraps every scrollback line at `cols` (lines that fit and were not wrapped are copied
/// as they are).
fn rewrap_history(h: &mut History, old_cols: usize, cols: usize) {
    let mut new = History::new(h.max());
    new.pushed = h.pushed;
    let mut join = Joiner::default();
    let mut row = Row::new(old_cols);
    let mut rows = Vec::new();
    let mut buf = Vec::new();
    let mut in_group = false;
    h.drain(|line| {
        let wrapped = history::line_wrapped(line);
        if !in_group && !wrapped && history::line_len(line) <= cols {
            new.push_raw(line);
            return;
        }
        history::decode(line, old_cols, &mut row);
        join.add(&row, None);
        in_group = wrapped;
        if !wrapped {
            for l in join.lines.drain(..) {
                rows.clear();
                wrap(&l, cols, &mut rows, None);
                for r in &rows {
                    buf.clear();
                    history::encode(r, &mut buf);
                    new.push_raw(&buf);
                }
            }
        }
    });
    // A trailing unfinished group cannot happen (the caller pulled it back to the screen).
    new.pushed = new.pushed.max(h.pushed);
    *h = new;
}

/// Resizes the primary screen `grid` from `old` to `new` `(cols, rows)`, moving lines
/// between it and `hist` as needed. Returns the new grid and cursor `(x, y, pending)`.
pub(crate) fn reflow(
    grid: Grid,
    hist: &mut History,
    old: (usize, usize),
    new: (usize, usize),
    cursor: (usize, usize, bool),
) -> (Grid, (usize, usize, bool)) {
    let (old_cols, old_rows) = old;
    let (cols, rows) = new;
    let rows_in = grid.into_rows();
    let (cx, cy, pending) = (
        cursor.0.min(old_cols - 1),
        cursor.1.min(old_rows - 1),
        cursor.2,
    );

    // Rows that matter: up to the cursor or the last row with content.
    let last = (0..rows_in.len())
        .rev()
        .find(|&y| rows_in[y].wrapped || rows_in[y].used_len() > 0)
        .map_or(cy, |y| y.max(cy));

    let mut join = Joiner::default();
    // A line that started in the scrollback and continues on screen is reflowed as a whole.
    let mut tail = Vec::new();
    let mut buf = Vec::new();
    while hist.len() > 0 && history::line_wrapped(hist.get(hist.len() - 1)) {
        hist.pop_into(&mut buf);
        let mut r = Row::new(old_cols);
        history::decode(&buf, old_cols, &mut r);
        tail.push(r);
    }
    for r in tail.iter().rev() {
        join.add(r, None);
    }
    for (y, r) in rows_in.iter().enumerate().take(last + 1) {
        join.add(r, (y == cy).then_some(cx + pending as usize));
    }
    if !join.cur.cells.is_empty() || join.cursor.is_some_and(|(l, _)| l == join.lines.len()) {
        join.finish();
    }

    if cols != old_cols {
        rewrap_history(hist, old_cols, cols);
    }

    let mut phys: Vec<Row> = Vec::new();
    let mut cur = None;
    for (i, l) in join.lines.iter().enumerate() {
        let c = join.cursor.filter(|&(li, _)| li == i).map(|(_, off)| off);
        if let Some(found) = wrap(l, cols, &mut phys, c) {
            cur = Some(found);
        }
    }
    if phys.is_empty() {
        phys.push(Row::new(cols));
    }
    let (mut ny, nx, npend) = cur.unwrap_or((phys.len() - 1, 0, false));

    if phys.len() > rows {
        let start = (phys.len() - rows).min(ny);
        for r in phys.drain(..start) {
            hist.push_row(&r);
        }
        phys.truncate(rows);
        ny -= start;
    } else {
        // Lines come back from the scrollback only when the cursor was on the last row (a
        // shell prompt at the bottom stays at the bottom); otherwise blank rows are added
        // below, so e.g. a cleared screen does not get old output pulled above the prompt.
        let room = rows - phys.len();
        let k = if cy + 1 == old_rows {
            room.min(hist.len())
        } else {
            0
        };
        let mut pulled = Vec::with_capacity(k);
        for _ in 0..k {
            hist.pop_into(&mut buf);
            let mut r = Row::new(cols);
            history::decode(&buf, cols, &mut r);
            pulled.push(r);
        }
        pulled.reverse();
        ny += k;
        pulled.append(&mut phys);
        phys = pulled;
    }
    phys.resize_with(rows, || Row::new(cols));
    for r in &mut phys {
        r.dirty = true;
    }
    (
        Grid::from_rows(phys),
        (nx.min(cols - 1), ny.min(rows - 1), npend),
    )
}
