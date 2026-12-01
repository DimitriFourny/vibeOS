//! The terminal state machine: what every control sequence does to the grid, the cursor and
//! the modes. [`Screen`] implements the parser's [`Handler`].

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::cell::*;
use crate::grid::Grid;
use crate::history::History;
use crate::parser::{Handler, Params};
use crate::reflow;
use crate::width::char_width;

/// Largest accepted grid (bounded memory whatever the host asks for).
pub(crate) const MAX_COLS: usize = 1000;
/// Largest accepted number of rows.
pub(crate) const MAX_ROWS: usize = 500;
/// Pending reply bytes kept if the host never collects them.
const MAX_REPLIES: usize = 16 * 1024;
const MAX_TITLE_STACK: usize = 8;

/// Which pointer events the application asked to receive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum MouseMode {
    /// No reporting: the pointer selects text.
    #[default]
    Off,
    /// Mode 9: button presses only.
    Press,
    /// Mode 1000: presses and releases.
    Click,
    /// Mode 1002: presses, releases and motion while a button is held.
    Drag,
    /// Mode 1003: all of the above plus motion without buttons.
    Motion,
}

/// Cursor shape (DECSCUSR or the configured default).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CursorShape {
    /// A filled cell (hollow when the terminal is unfocused).
    #[default]
    Block,
    /// A line under the cell.
    Underline,
    /// A thin vertical bar at the left of the cell.
    Bar,
}

/// Terminal modes the host may need to know about. Obtained from
/// [`Terminal::modes`](crate::Terminal::modes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Modes {
    /// DECCKM: cursor keys send `ESC O x` instead of `ESC [ x`.
    pub app_cursor: bool,
    /// DECKPAM: the keypad sends application sequences.
    pub app_keypad: bool,
    /// Mode 2004: pasted text is wrapped in `ESC [200~` … `ESC [201~`.
    pub bracketed_paste: bool,
    /// Mouse reporting mode.
    pub mouse: MouseMode,
    /// Mode 1006: mouse reports use the SGR encoding.
    pub mouse_sgr: bool,
    /// Mode 1004: focus changes are reported.
    pub focus_events: bool,
    /// Mode 1007: in the alternate screen the wheel sends cursor keys.
    pub alt_scroll: bool,
    /// The alternate screen is active (no scrollback).
    pub alt_screen: bool,
    /// DECTCEM: the cursor is shown.
    pub cursor_visible: bool,
    /// DECAWM autowrap.
    pub autowrap: bool,
    /// DECOM origin mode.
    pub origin: bool,
    /// IRM insert mode.
    pub insert: bool,
    /// LNM: line feed also returns the carriage; Enter sends CR LF.
    pub newline: bool,
    /// DECSCNM: reverse video (default colours swapped).
    pub reverse_video: bool,
    /// Mode 2026: synchronized output in progress (the host should hold off painting).
    pub synchronized: bool,
}

impl Default for Modes {
    fn default() -> Self {
        Modes {
            app_cursor: false,
            app_keypad: false,
            bracketed_paste: false,
            mouse: MouseMode::Off,
            mouse_sgr: false,
            focus_events: false,
            alt_scroll: true,
            alt_screen: false,
            cursor_visible: true,
            autowrap: true,
            origin: false,
            insert: false,
            newline: false,
            reverse_video: false,
            synchronized: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Cursor {
    pub x: usize,
    pub y: usize,
    /// Template cell: SGR attributes in `c`, colours in `fg`/`bg`.
    pub pen: Cell,
    /// The last column was written: the next printable character wraps first.
    pub pending: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct Saved {
    cur: Cursor,
    origin: bool,
    dec_special: [bool; 2],
    gl: u8,
}

/// Region scrolls (that did not go to the scrollback) since the renderer last looked, so it
/// can move pixels instead of repainting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum ScrollHint {
    #[default]
    None,
    /// Rows `top..=bot` moved up by `n` (down if negative).
    Region { top: usize, bot: usize, n: i32 },
    /// Several different scrolls happened: nothing to reuse.
    Broken,
}

pub(crate) struct Screen {
    pub cols: usize,
    pub rows: usize,
    /// `[primary, alternate]`.
    pub grids: [Grid; 2],
    pub alt: bool,
    pub history: History,
    pub cur: Cursor,
    saved: [Saved; 2],
    pub top: usize,
    pub bot: usize,
    tabs: Vec<bool>,
    pub modes: Modes,
    dec_special: [bool; 2],
    gl: u8,
    pub title: String,
    title_stack: Vec<String>,
    pub replies: Vec<u8>,
    pub bell: bool,
    /// Set by DECSCUSR: shape and blinking (`None`: configured default).
    pub cursor_shape: Option<CursorShape>,
    pub cursor_blink: Option<bool>,
    pub hint: ScrollHint,
    /// Lines pushed to the scrollback since the renderer last looked.
    pub hist_scrolled: bool,
    /// Something not tied to one row changed (screen switch, reverse video, …).
    pub all_dirty: bool,
    /// Erase-display happened: the host's selection should be dropped.
    pub cleared: bool,
    last_char: Option<char>,
    /// Colours reported for OSC 10/11/12 queries: fg, bg, cursor (`0xRRGGBB`).
    pub query_colors: [u32; 3],
}

impl Screen {
    pub fn new(cols: usize, rows: usize, scrollback: usize) -> Screen {
        let cols = cols.clamp(2, MAX_COLS);
        let rows = rows.clamp(1, MAX_ROWS);
        Screen {
            cols,
            rows,
            grids: [Grid::new(cols, rows), Grid::new(cols, rows)],
            alt: false,
            history: History::new(scrollback),
            cur: Cursor::default(),
            saved: [Saved::default(); 2],
            top: 0,
            bot: rows - 1,
            tabs: default_tabs(cols),
            modes: Modes::default(),
            dec_special: [false; 2],
            gl: 0,
            title: String::new(),
            title_stack: Vec::new(),
            replies: Vec::new(),
            bell: false,
            cursor_shape: None,
            cursor_blink: None,
            hint: ScrollHint::None,
            hist_scrolled: false,
            all_dirty: true,
            cleared: false,
            last_char: None,
            query_colors: [0xFFFFFF, 0, 0xFFFFFF],
        }
    }

    #[inline]
    pub fn grid(&self) -> &Grid {
        &self.grids[self.alt as usize]
    }

    #[inline]
    fn grid_mut(&mut self) -> &mut Grid {
        &mut self.grids[self.alt as usize]
    }

    #[inline]
    fn row_mut(&mut self, y: usize) -> &mut Row {
        let a = self.alt as usize;
        self.grids[a].row_mut(y)
    }

    fn reply(&mut self, bytes: &[u8]) {
        if self.replies.len() + bytes.len() <= MAX_REPLIES {
            self.replies.extend_from_slice(bytes);
        }
    }

    fn reply_fmt(&mut self, args: core::fmt::Arguments<'_>) {
        let mut s = String::new();
        let _ = core::fmt::write(&mut s, args);
        self.reply(s.as_bytes());
    }

    /// Blank cell for erasing: current background only (xterm's background colour erase).
    #[inline]
    fn blank(&self) -> Cell {
        Cell::blank(self.cur.pen.bg)
    }

    // ---- printing ----------------------------------------------------------------------

    /// Prepares cells `x0..x1` of row `y` to be overwritten: half of a wide character left
    /// outside the range is blanked, combining marks inside are dropped.
    fn clear_edges(&mut self, y: usize, x0: usize, x1: usize) {
        let row = self.row_mut(y);
        let n = row.cells.len();
        if x0 < n && row.cells[x0].c & SPACER != 0 && x0 > 0 && row.cells[x0 - 1].c & WIDE != 0 {
            row.cells[x0 - 1] = Cell::blank(row.cells[x0 - 1].bg);
        }
        if x1 > 0 && x1 < n && row.cells[x1].c & SPACER != 0 && row.cells[x1 - 1].c & WIDE != 0 {
            row.cells[x1] = Cell::blank(row.cells[x1].bg);
        }
        row.drop_extras(x0, x1);
    }

    fn wrap_line(&mut self) {
        let y = self.cur.y;
        self.row_mut(y).wrapped = true;
        self.linefeed();
        self.cur.x = 0;
        self.cur.pending = false;
    }

    fn put_char(&mut self, c: char) {
        let c = if self.dec_special[self.gl as usize] {
            dec_special(c)
        } else {
            c
        };
        let w = char_width(c);
        if w == 0 {
            self.put_mark(c);
            return;
        }
        if self.cur.pending && self.modes.autowrap {
            self.wrap_line();
        }
        let cols = self.cols;
        if w == 2 && self.cur.x + 1 >= cols {
            if self.modes.autowrap {
                let (x, y) = (self.cur.x, self.cur.y);
                self.clear_edges(y, x, x + 1);
                let bg = self.cur.pen.bg;
                self.row_mut(y).cells[x] = Cell {
                    c: SPACER,
                    fg: 0,
                    bg,
                };
                self.wrap_line();
            } else {
                self.cur.x = cols - 2;
            }
        }
        let (x, y) = (self.cur.x, self.cur.y);
        if self.modes.insert {
            self.insert_blanks(w);
        }
        self.clear_edges(y, x, x + w);
        let pen = self.cur.pen;
        let row = self.row_mut(y);
        row.cells[x] = Cell {
            c: c as u32 | pen.c | if w == 2 { WIDE } else { 0 },
            fg: pen.fg,
            bg: pen.bg,
        };
        if w == 2 {
            row.cells[x + 1] = Cell {
                c: pen.c | SPACER,
                fg: pen.fg,
                bg: pen.bg,
            };
        }
        self.last_char = Some(c);
        self.advance(w);
    }

    /// Moves the cursor right after writing `w` cells.
    #[inline]
    fn advance(&mut self, w: usize) {
        let nx = self.cur.x + w;
        if nx >= self.cols {
            self.cur.x = self.cols - 1;
            self.cur.pending = self.modes.autowrap;
        } else {
            self.cur.x = nx;
        }
    }

    /// Attaches a combining mark to the previous character.
    fn put_mark(&mut self, c: char) {
        let (mut x, y) = (self.cur.x, self.cur.y);
        if !self.cur.pending {
            if x == 0 {
                return;
            }
            x -= 1;
        }
        let row = self.row_mut(y);
        if row.cells[x].c & SPACER != 0 && x > 0 && row.cells[x - 1].c & WIDE != 0 {
            x -= 1;
        }
        if row.cells[x].ch().is_none()
            || row.extras.len() >= MAX_EXTRAS_PER_ROW
            || row.extras_at(x).count() >= MAX_EXTRAS_PER_CELL
        {
            return;
        }
        row.cells[x].c |= EXTRA;
        row.extras.push((x as u16, c));
    }

    fn print_run(&mut self, s: &[u8]) {
        if self.dec_special[self.gl as usize] || self.modes.insert || !self.modes.autowrap {
            for &b in s {
                self.put_char(b as char);
            }
            return;
        }
        let mut s = s;
        let pen = self.cur.pen;
        while !s.is_empty() {
            if self.cur.pending {
                self.wrap_line();
            }
            let (x, y) = (self.cur.x, self.cur.y);
            let n = s.len().min(self.cols - x);
            self.clear_edges(y, x, x + n);
            let row = self.row_mut(y);
            for (cell, &b) in row.cells[x..x + n].iter_mut().zip(&s[..n]) {
                *cell = Cell {
                    c: b as u32 | pen.c,
                    fg: pen.fg,
                    bg: pen.bg,
                };
            }
            self.last_char = Some(s[n - 1] as char);
            s = &s[n..];
            self.advance(n);
        }
    }

    // ---- scrolling ----------------------------------------------------------------------

    fn note_region_scroll(&mut self, top: usize, bot: usize, n: i32) {
        self.hint = match self.hint {
            _ if self.hist_scrolled => ScrollHint::Broken,
            ScrollHint::None => ScrollHint::Region { top, bot, n },
            ScrollHint::Region {
                top: t,
                bot: b,
                n: m,
            } if t == top && b == bot => ScrollHint::Region {
                top,
                bot,
                n: (m + n).clamp(-(MAX_ROWS as i32), MAX_ROWS as i32),
            },
            _ => ScrollHint::Broken,
        };
    }

    /// Scrolls rows `top..=bot` up by `n`; lines leaving the top of a full-screen primary
    /// region go to the scrollback.
    fn scroll_up_in(&mut self, top: usize, bot: usize, n: usize) {
        let h = bot + 1 - top;
        let n = n.min(h);
        if n == 0 {
            return;
        }
        let blank = self.blank();
        let full = top == 0 && bot == self.rows - 1;
        if full && !self.alt {
            if self.hint != ScrollHint::None {
                self.hint = ScrollHint::Broken;
            }
            self.hist_scrolled = true;
            for _ in 0..n {
                let g = &mut self.grids[0];
                self.history.push_row(g.row(0));
                g.rotate_up();
                let last = self.rows - 1;
                let r = g.row_mut(last);
                r.reset(blank.bg);
            }
            return;
        }
        if full {
            let g = self.grid_mut();
            for _ in 0..n {
                g.rotate_up();
                let last = g.len() - 1;
                g.row_mut(last).reset(blank.bg);
            }
        } else {
            let g = self.grid_mut();
            for y in top..bot + 1 - n {
                g.swap(y, y + n);
            }
            for y in bot + 1 - n..=bot {
                g.row_mut(y).reset(blank.bg);
            }
        }
        self.note_region_scroll(top, bot, n as i32);
    }

    fn scroll_down_in(&mut self, top: usize, bot: usize, n: usize) {
        let h = bot + 1 - top;
        let n = n.min(h);
        if n == 0 {
            return;
        }
        let bg = self.cur.pen.bg;
        let g = self.grid_mut();
        for y in (top + n..=bot).rev() {
            g.swap(y, y - n);
        }
        for y in top..top + n {
            g.row_mut(y).reset(bg);
        }
        self.note_region_scroll(top, bot, -(n as i32));
    }

    fn linefeed(&mut self) {
        if self.cur.y == self.bot {
            self.scroll_up_in(self.top, self.bot, 1);
        } else if self.cur.y + 1 < self.rows {
            self.cur.y += 1;
        }
        self.cur.pending = false;
    }

    fn reverse_index(&mut self) {
        if self.cur.y == self.top {
            self.scroll_down_in(self.top, self.bot, 1);
        } else if self.cur.y > 0 {
            self.cur.y -= 1;
        }
        self.cur.pending = false;
    }

    // ---- editing ------------------------------------------------------------------------

    fn insert_blanks(&mut self, n: usize) {
        let (x, y, cols) = (self.cur.x, self.cur.y, self.cols);
        let n = n.min(cols - x);
        self.clear_edges(y, x, x);
        let blank = self.blank();
        let row = self.row_mut(y);
        row.cells.copy_within(x..cols - n, x + n);
        row.cells[x..x + n].fill(blank);
        if row.cells[cols - 1].c & WIDE != 0 {
            row.cells[cols - 1] = Cell::blank(row.cells[cols - 1].bg);
        }
        if !row.extras.is_empty() {
            row.extras.retain_mut(|(c, _)| {
                if *c as usize >= x {
                    *c += n as u16;
                }
                (*c as usize) < cols
            });
        }
        self.cur.pending = false;
    }

    fn delete_chars(&mut self, n: usize) {
        let (x, y, cols) = (self.cur.x, self.cur.y, self.cols);
        let n = n.min(cols - x);
        self.clear_edges(y, x, x + n);
        let blank = self.blank();
        let row = self.row_mut(y);
        row.cells.copy_within(x + n..cols, x);
        row.cells[cols - n..].fill(blank);
        if !row.extras.is_empty() {
            row.extras.retain_mut(|(c, _)| {
                if *c as usize >= x + n {
                    *c -= n as u16;
                }
                true
            });
        }
        self.cur.pending = false;
    }

    /// Blanks cells `x0..x1` of row `y` with the current background.
    fn erase_cells(&mut self, y: usize, x0: usize, x1: usize) {
        let x1 = x1.min(self.cols);
        if x0 >= x1 {
            return;
        }
        self.clear_edges(y, x0, x1);
        let blank = self.blank();
        let row = self.row_mut(y);
        row.cells[x0..x1].fill(blank);
        if x1 == row.cells.len() {
            row.wrapped = false;
        }
    }

    fn erase_line(&mut self, mode: u16) {
        let (x, y) = (self.cur.x, self.cur.y);
        match mode {
            0 => self.erase_cells(y, x, self.cols),
            1 => self.erase_cells(y, 0, x + 1),
            2 => self.erase_cells(y, 0, self.cols),
            _ => {}
        }
        self.cur.pending = false;
    }

    fn erase_display(&mut self, mode: u16) {
        let (x, y) = (self.cur.x, self.cur.y);
        match mode {
            0 => {
                self.erase_cells(y, x, self.cols);
                for r in y + 1..self.rows {
                    self.erase_cells(r, 0, self.cols);
                }
            }
            1 => {
                for r in 0..y {
                    self.erase_cells(r, 0, self.cols);
                }
                self.erase_cells(y, 0, x + 1);
            }
            2 => {
                for r in 0..self.rows {
                    self.erase_cells(r, 0, self.cols);
                }
                self.cleared = true;
            }
            3 => {
                self.history.clear();
                self.all_dirty = true;
                self.cleared = true;
            }
            _ => {}
        }
        self.cur.pending = false;
    }

    fn insert_lines(&mut self, n: usize) {
        let y = self.cur.y;
        if y < self.top || y > self.bot {
            return;
        }
        self.scroll_down_in(y, self.bot, n);
        self.cur.x = 0;
        self.cur.pending = false;
    }

    fn delete_lines(&mut self, n: usize) {
        let y = self.cur.y;
        if y < self.top || y > self.bot {
            return;
        }
        // Never into the scrollback, even for a full-screen region.
        let (top, bot) = (y, self.bot);
        let h = bot + 1 - top;
        let n = n.min(h);
        let bg = self.cur.pen.bg;
        let g = self.grid_mut();
        for r in top..bot + 1 - n {
            g.swap(r, r + n);
        }
        for r in bot + 1 - n..=bot {
            g.row_mut(r).reset(bg);
        }
        self.note_region_scroll(top, bot, n as i32);
        self.cur.x = 0;
        self.cur.pending = false;
    }

    // ---- cursor -------------------------------------------------------------------------

    fn goto(&mut self, x: usize, y: usize) {
        let (y0, y1) = if self.modes.origin {
            (self.top, self.bot)
        } else {
            (0, self.rows - 1)
        };
        self.cur.x = x.min(self.cols - 1);
        self.cur.y = (y0 + y).clamp(y0, y1);
        self.cur.pending = false;
    }

    fn move_up(&mut self, n: usize) {
        let lim = if self.cur.y >= self.top { self.top } else { 0 };
        self.cur.y = self.cur.y.saturating_sub(n).max(lim);
        self.cur.pending = false;
    }

    fn move_down(&mut self, n: usize) {
        let lim = if self.cur.y <= self.bot {
            self.bot
        } else {
            self.rows - 1
        };
        self.cur.y = (self.cur.y + n).min(lim);
        self.cur.pending = false;
    }

    fn tab_forward(&mut self, n: usize) {
        for _ in 0..n {
            let mut x = self.cur.x + 1;
            while x < self.cols - 1 && !self.tabs[x] {
                x += 1;
            }
            self.cur.x = x.min(self.cols - 1);
        }
        self.cur.pending = false;
    }

    fn tab_back(&mut self, n: usize) {
        for _ in 0..n {
            let mut x = self.cur.x.saturating_sub(1);
            while x > 0 && !self.tabs[x] {
                x -= 1;
            }
            self.cur.x = x;
        }
        self.cur.pending = false;
    }

    fn save_cursor(&mut self) {
        self.saved[self.alt as usize] = Saved {
            cur: self.cur,
            origin: self.modes.origin,
            dec_special: self.dec_special,
            gl: self.gl,
        };
    }

    fn restore_cursor(&mut self) {
        let s = self.saved[self.alt as usize];
        self.cur = s.cur;
        self.cur.x = self.cur.x.min(self.cols - 1);
        self.cur.y = self.cur.y.min(self.rows - 1);
        self.modes.origin = s.origin;
        self.dec_special = s.dec_special;
        self.gl = s.gl;
    }

    // ---- screens and resets ------------------------------------------------------------

    fn set_alt(&mut self, on: bool, clear: bool) {
        if on == self.alt {
            if on && clear {
                self.clear_alt();
            }
            return;
        }
        self.alt = on;
        self.modes.alt_screen = on;
        if on && clear {
            self.clear_alt();
        }
        self.grid_mut().set_all_dirty();
        self.all_dirty = true;
        self.cleared = true;
        self.hint = ScrollHint::Broken;
    }

    fn clear_alt(&mut self) {
        let bg = self.cur.pen.bg;
        let g = &mut self.grids[1];
        for y in 0..g.len() {
            g.row_mut(y).reset(bg);
        }
    }

    fn soft_reset(&mut self) {
        self.modes.cursor_visible = true;
        self.modes.origin = false;
        self.modes.insert = false;
        self.modes.autowrap = true;
        self.modes.app_cursor = false;
        self.modes.app_keypad = false;
        self.top = 0;
        self.bot = self.rows - 1;
        self.cur.pen = Cell::default();
        self.cur.pending = false;
        self.dec_special = [false; 2];
        self.gl = 0;
        self.saved = [Saved::default(); 2];
    }

    fn full_reset(&mut self) {
        let alt_scroll = self.modes.alt_scroll;
        self.set_alt(false, false);
        self.soft_reset();
        self.modes = Modes {
            alt_scroll,
            ..Modes::default()
        };
        self.cur = Cursor::default();
        self.tabs = default_tabs(self.cols);
        self.title.clear();
        self.title_stack.clear();
        self.cursor_shape = None;
        self.cursor_blink = None;
        for g in &mut self.grids {
            for y in 0..g.len() {
                g.row_mut(y).reset(0);
            }
        }
        self.all_dirty = true;
        self.cleared = true;
    }

    // ---- modes ----------------------------------------------------------------------------

    fn set_private_mode(&mut self, mode: u16, on: bool) {
        match mode {
            1 => self.modes.app_cursor = on,
            5 => {
                if self.modes.reverse_video != on {
                    self.modes.reverse_video = on;
                    self.all_dirty = true;
                }
            }
            6 => {
                self.modes.origin = on;
                self.goto(0, 0);
            }
            7 => self.modes.autowrap = on,
            12 => self.cursor_blink = Some(on),
            25 => self.modes.cursor_visible = on,
            9 | 1000 | 1002 | 1003 => {
                self.modes.mouse = match (on, mode) {
                    (false, _) => MouseMode::Off,
                    (_, 9) => MouseMode::Press,
                    (_, 1000) => MouseMode::Click,
                    (_, 1002) => MouseMode::Drag,
                    _ => MouseMode::Motion,
                }
            }
            1004 => self.modes.focus_events = on,
            1006 => self.modes.mouse_sgr = on,
            1007 => self.modes.alt_scroll = on,
            47 => self.set_alt(on, false),
            1047 => {
                if !on && self.alt {
                    self.clear_alt();
                }
                self.set_alt(on, false);
            }
            1048 => {
                if on {
                    self.save_cursor()
                } else {
                    self.restore_cursor()
                }
            }
            1049 => {
                if on {
                    if !self.alt {
                        self.save_cursor();
                        self.set_alt(true, true);
                        // DECSC slots are per screen: the alternate one starts from here too.
                        self.saved[1] = self.saved[0];
                    }
                } else if self.alt {
                    self.set_alt(false, false);
                    self.restore_cursor();
                }
            }
            2004 => self.modes.bracketed_paste = on,
            2026 => self.modes.synchronized = on,
            _ => {}
        }
    }

    /// DECRQM answer for a private mode: 1 set, 2 reset, 0 unknown.
    fn private_mode_state(&self, mode: u16) -> u8 {
        let m = &self.modes;
        let v = match mode {
            1 => m.app_cursor,
            5 => m.reverse_video,
            6 => m.origin,
            7 => m.autowrap,
            12 => self.cursor_blink.unwrap_or(false),
            25 => m.cursor_visible,
            9 => m.mouse == MouseMode::Press,
            1000 => m.mouse == MouseMode::Click,
            1002 => m.mouse == MouseMode::Drag,
            1003 => m.mouse == MouseMode::Motion,
            1004 => m.focus_events,
            1006 => m.mouse_sgr,
            1007 => m.alt_scroll,
            47 | 1047 | 1049 => self.alt,
            2004 => m.bracketed_paste,
            2026 => m.synchronized,
            _ => return 0,
        };
        if v { 1 } else { 2 }
    }

    fn sgr(&mut self, p: &Params) {
        if p.is_empty() {
            self.cur.pen = Cell::default();
            return;
        }
        let pen = &mut self.cur.pen;
        let mut i = 0;
        while i < p.len() {
            let v = p.raw(i);
            let subs = p.subs_after(i);
            let mut step = 1 + subs;
            match v {
                0 => *pen = Cell::default(),
                1 => pen.c |= BOLD,
                2 => pen.c |= DIM,
                3 => pen.c |= ITALIC,
                4 => {
                    pen.c &= !UL_MASK;
                    pen.c |= match if subs > 0 { p.raw(i + 1) } else { 1 } {
                        0 => 0,
                        2 => UL_DOUBLE,
                        3 => UL_MASK,
                        _ => UL_SINGLE,
                    };
                }
                7 => pen.c |= INVERSE,
                8 => pen.c |= HIDDEN,
                9 => pen.c |= STRIKE,
                21 => pen.c = (pen.c & !UL_MASK) | UL_DOUBLE,
                22 => pen.c &= !(BOLD | DIM),
                23 => pen.c &= !ITALIC,
                24 => pen.c &= !UL_MASK,
                27 => pen.c &= !INVERSE,
                28 => pen.c &= !HIDDEN,
                29 => pen.c &= !STRIKE,
                30..=37 => pen.fg = indexed((v - 30) as u8),
                39 => pen.fg = COLOR_DEFAULT,
                40..=47 => pen.bg = indexed((v - 40) as u8),
                49 => pen.bg = COLOR_DEFAULT,
                90..=97 => pen.fg = indexed((v - 90 + 8) as u8),
                100..=107 => pen.bg = indexed((v - 100 + 8) as u8),
                38 | 48 | 58 => {
                    let (color, used) = extended_color(p, i, subs);
                    step = used;
                    if let Some(c) = color {
                        match v {
                            38 => pen.fg = c,
                            48 => pen.bg = c,
                            _ => {} // underline colour: parsed, not rendered
                        }
                    }
                }
                _ => {}
            }
            i += step.max(1);
        }
    }

    fn window_op(&mut self, p: &Params) {
        match p.raw(0) {
            18 => {
                let (r, c) = (self.rows, self.cols);
                self.reply_fmt(format_args!("\x1b[8;{r};{c}t"));
            }
            22 => {
                if self.title_stack.len() >= MAX_TITLE_STACK {
                    self.title_stack.remove(0);
                }
                self.title_stack.push(self.title.clone());
            }
            23 => {
                if let Some(t) = self.title_stack.pop() {
                    self.title = t;
                }
            }
            _ => {}
        }
    }

    // ---- resize ---------------------------------------------------------------------------

    /// Resizes the screen, reflowing the primary screen and its scrollback.
    pub fn resize(&mut self, cols: usize, rows: usize) {
        let cols = cols.clamp(2, MAX_COLS);
        let rows = rows.clamp(1, MAX_ROWS);
        if cols == self.cols && rows == self.rows {
            return;
        }
        // Primary screen: reflow with its own cursor (saved while the alternate is active).
        let main_cur = if self.alt {
            self.saved[0].cur
        } else {
            self.cur
        };
        let grid = core::mem::replace(&mut self.grids[0], Grid::new(0, 0));
        let (g, cur) = reflow::reflow(
            grid,
            &mut self.history,
            (self.cols, self.rows),
            (cols, rows),
            (main_cur.x, main_cur.y, main_cur.pending),
        );
        self.grids[0] = g;
        let fix = |c: &mut Cursor| {
            c.x = cur.0;
            c.y = cur.1;
            c.pending = cur.2;
        };
        if self.alt {
            fix(&mut self.saved[0].cur);
        } else {
            fix(&mut self.cur);
        }
        // Alternate screen: plain truncate / extend; applications redraw on SIGWINCH.
        let mut alt_rows = core::mem::replace(&mut self.grids[1], Grid::new(0, 0)).into_rows();
        if self.alt && self.cur.y >= rows {
            alt_rows.drain(..self.cur.y + 1 - rows);
            self.cur.y = rows - 1;
        }
        alt_rows.resize_with(rows, || Row::new(cols));
        for r in &mut alt_rows {
            r.set_width(cols);
        }
        self.grids[1] = Grid::from_rows(alt_rows);
        self.cols = cols;
        self.rows = rows;
        let clamp = |c: &mut Cursor| {
            c.x = c.x.min(cols - 1);
            c.y = c.y.min(rows - 1);
        };
        clamp(&mut self.cur);
        if self.alt {
            self.cur.pending = false;
        }
        clamp(&mut self.saved[0].cur);
        clamp(&mut self.saved[1].cur);
        let old = core::mem::take(&mut self.tabs);
        self.tabs = default_tabs(cols);
        let keep = old.len().min(cols);
        self.tabs[..keep].copy_from_slice(&old[..keep]);
        self.top = 0;
        self.bot = rows - 1;
        self.grids[0].set_all_dirty();
        self.grids[1].set_all_dirty();
        self.all_dirty = true;
        self.hint = ScrollHint::Broken;
    }

    /// Text of screen row `y` (trailing blanks trimmed).
    pub fn row_text(&self, y: usize) -> String {
        row_text(self.grid().row(y), 0, self.cols, true)
    }

    pub fn heap_bytes(&self) -> usize {
        self.grids[0].heap_bytes() + self.grids[1].heap_bytes() + self.history.heap_bytes()
    }

    /// Debug dump of the visible grid (text + attributes), used by tests to compare states.
    #[cfg(test)]
    pub fn dump(&self) -> String {
        use core::fmt::Write;
        let mut s = String::new();
        for y in 0..self.rows {
            let r = self.grid().row(y);
            let _ = write!(s, "{}|", r.wrapped as u8);
            for c in &r.cells {
                let _ = write!(s, "{:x},{:x},{:x};", c.c, c.fg, c.bg);
            }
            let _ = writeln!(s, "{:?}", r.extras);
        }
        let _ = write!(
            s,
            "cur {:?} hist {} title {}",
            (self.cur.x, self.cur.y, self.cur.pending),
            self.history.len(),
            self.title
        );
        s
    }
}

/// Text of `cols x0..x1` of a row; `trim` drops trailing blanks.
pub(crate) fn row_text(row: &Row, x0: usize, x1: usize, trim: bool) -> String {
    let mut s = String::new();
    let x1 = x1.min(row.cells.len());
    for x in x0..x1 {
        let cell = row.cells[x];
        if cell.c & SPACER != 0 {
            continue;
        }
        s.push(cell.ch().unwrap_or(' '));
        if cell.c & EXTRA != 0 {
            s.extend(row.extras_at(x));
        }
    }
    if trim {
        let t = s.trim_end_matches(' ').len();
        s.truncate(t);
    }
    s
}

fn default_tabs(cols: usize) -> Vec<bool> {
    let mut t = vec![false; cols];
    for x in (8..cols).step_by(8) {
        t[x] = true;
    }
    t
}

/// Parses an extended colour (`38;5;n`, `38;2;r;g;b`, `38:5:n`, `38:2::r:g:b`,
/// `38:2:r:g:b`) starting at parameter `i`; returns it and the parameters consumed.
fn extended_color(p: &Params, i: usize, subs: usize) -> (Option<u32>, usize) {
    let c8 = |v: u16| v.min(255) as u8;
    if subs > 0 {
        let c = match p.raw(i + 1) {
            5 if subs >= 2 => Some(indexed(c8(p.raw(i + 2)))),
            2 if subs >= 5 => Some(rgb(c8(p.raw(i + 3)), c8(p.raw(i + 4)), c8(p.raw(i + 5)))),
            2 if subs == 4 => Some(rgb(c8(p.raw(i + 2)), c8(p.raw(i + 3)), c8(p.raw(i + 4)))),
            _ => None,
        };
        return (c, 1 + subs);
    }
    match p.raw(i + 1) {
        5 if i + 2 < p.len() => (Some(indexed(c8(p.raw(i + 2)))), 3),
        2 if i + 4 < p.len() => (
            Some(rgb(c8(p.raw(i + 2)), c8(p.raw(i + 3)), c8(p.raw(i + 4)))),
            5,
        ),
        _ => (None, p.len() - i), // malformed: ignore the rest, like xterm
    }
}

/// DEC Special Graphics (`ESC ( 0`): line drawing for `0x5F..=0x7E`.
fn dec_special(c: char) -> char {
    const MAP: [char; 32] = [
        ' ', '◆', '▒', '␉', '␌', '␍', '␊', '°', '±', '␤', '␋', '┘', '┐', '┌', '└', '┼', '⎺', '⎻',
        '─', '⎼', '⎽', '├', '┤', '┴', '┬', '│', '≤', '≥', 'π', '≠', '£', '·',
    ];
    match c as u32 {
        0x5F..=0x7E => MAP[c as usize - 0x5F],
        _ => c,
    }
}

impl Handler for Screen {
    fn print(&mut self, c: char) {
        // C1 controls arriving as UTF-8 are ignored.
        if !('\u{80}'..='\u{9F}').contains(&c) {
            self.put_char(c);
        }
    }

    fn print_ascii(&mut self, s: &[u8]) {
        self.print_run(s);
    }

    fn execute(&mut self, b: u8) {
        match b {
            0x07 => self.bell = true,
            0x08 => {
                self.cur.x = self.cur.x.saturating_sub(1);
                self.cur.pending = false;
            }
            0x09 => self.tab_forward(1),
            0x0A..=0x0C => {
                self.linefeed();
                if self.modes.newline {
                    self.cur.x = 0;
                }
            }
            0x0D => {
                self.cur.x = 0;
                self.cur.pending = false;
            }
            0x0E => self.gl = 1,
            0x0F => self.gl = 0,
            _ => {}
        }
    }

    fn csi(&mut self, p: &Params, inter: &[u8], prefix: u8, fin: u8) {
        let n = |i: usize| p.get(i, 1) as usize;
        match (prefix, inter, fin) {
            (0, [], b'@') => self.insert_blanks(n(0)),
            (0, [], b'A') => self.move_up(n(0)),
            (0, [], b'B') | (0, [], b'e') => self.move_down(n(0)),
            (0, [], b'C') | (0, [], b'a') => {
                self.cur.x = (self.cur.x + n(0)).min(self.cols - 1);
                self.cur.pending = false;
            }
            (0, [], b'D') => {
                self.cur.x = self.cur.x.saturating_sub(n(0));
                self.cur.pending = false;
            }
            (0, [], b'E') => {
                self.move_down(n(0));
                self.cur.x = 0;
            }
            (0, [], b'F') => {
                self.move_up(n(0));
                self.cur.x = 0;
            }
            (0, [], b'G') | (0, [], b'`') => {
                self.cur.x = (n(0) - 1).min(self.cols - 1);
                self.cur.pending = false;
            }
            (0, [], b'H') | (0, [], b'f') => self.goto(n(1) - 1, n(0) - 1),
            (0, [], b'I') => self.tab_forward(n(0)),
            (0, [], b'J') | (b'?', [], b'J') => self.erase_display(p.raw(0)),
            (0, [], b'K') | (b'?', [], b'K') => self.erase_line(p.raw(0)),
            (0, [], b'L') => self.insert_lines(n(0)),
            (0, [], b'M') => self.delete_lines(n(0)),
            (0, [], b'P') => self.delete_chars(n(0)),
            (0, [], b'S') => self.scroll_up_in(self.top, self.bot, n(0)),
            (0, [], b'T') => self.scroll_down_in(self.top, self.bot, n(0)),
            (0, [], b'X') => {
                let (x, y) = (self.cur.x, self.cur.y);
                self.erase_cells(y, x, x + n(0));
                self.cur.pending = false;
            }
            (0, [], b'Z') => self.tab_back(n(0)),
            (0, [], b'b') => {
                if let Some(c) = self.last_char {
                    for _ in 0..n(0).min(self.cols * self.rows) {
                        self.put_char(c);
                    }
                }
            }
            (0, [], b'c') if p.raw(0) == 0 => self.reply(b"\x1b[?62;22c"),
            (b'>', [], b'c') if p.raw(0) == 0 => self.reply(b"\x1b[>1;10;0c"),
            (b'>', [], b'q') => self.reply(b"\x1bP>|vibe-term 0.1\x1b\\"),
            (0, [], b'd') => {
                let x = self.cur.x;
                let y = n(0) - 1;
                self.goto(x, y);
            }
            (0, [], b'g') => match p.raw(0) {
                0 => self.tabs[self.cur.x] = false,
                3 => self.tabs.fill(false),
                _ => {}
            },
            (0, [], b'h') | (0, [], b'l') => {
                for i in 0..p.len() {
                    match p.raw(i) {
                        4 => self.modes.insert = fin == b'h',
                        20 => self.modes.newline = fin == b'h',
                        _ => {}
                    }
                }
            }
            (b'?', [], b'h') | (b'?', [], b'l') => {
                for i in 0..p.len() {
                    self.set_private_mode(p.raw(i), fin == b'h');
                }
            }
            (0, [], b'm') => self.sgr(p),
            (0, [], b'n') => match p.raw(0) {
                5 => self.reply(b"\x1b[0n"),
                6 => {
                    let y = self.cur.y - if self.modes.origin { self.top } else { 0 };
                    let x = self.cur.x;
                    self.reply_fmt(format_args!("\x1b[{};{}R", y + 1, x + 1));
                }
                _ => {}
            },
            (b'?', [], b'n') if p.raw(0) == 6 => {
                let y = self.cur.y - if self.modes.origin { self.top } else { 0 };
                let x = self.cur.x;
                self.reply_fmt(format_args!("\x1b[?{};{};1R", y + 1, x + 1));
            }
            (0, [], b'r') => {
                let top = p.get(0, 1) as usize - 1;
                let bot = (p.get(1, self.rows as u16) as usize).min(self.rows) - 1;
                if top < bot {
                    self.top = top;
                    self.bot = bot;
                    self.goto(0, 0);
                }
            }
            (0, [], b's') => self.save_cursor(),
            (0, [], b'u') => self.restore_cursor(),
            (0, [], b't') => self.window_op(p),
            (0, [b' '], b'q') => {
                let (shape, blink) = match p.raw(0) {
                    0 => (None, None),
                    1 => (Some(CursorShape::Block), Some(true)),
                    2 => (Some(CursorShape::Block), Some(false)),
                    3 => (Some(CursorShape::Underline), Some(true)),
                    4 => (Some(CursorShape::Underline), Some(false)),
                    5 => (Some(CursorShape::Bar), Some(true)),
                    6 => (Some(CursorShape::Bar), Some(false)),
                    _ => return,
                };
                self.cursor_shape = shape;
                self.cursor_blink = blink;
            }
            (0, [b'!'], b'p') => self.soft_reset(),
            (b'?', [b'$'], b'p') => {
                let m = p.raw(0);
                let s = self.private_mode_state(m);
                self.reply_fmt(format_args!("\x1b[?{m};{s}$y"));
            }
            (0, [b'$'], b'p') => {
                let m = p.raw(0);
                let s = match m {
                    4 => 2 - self.modes.insert as u8,
                    20 => 2 - self.modes.newline as u8,
                    _ => 0,
                };
                self.reply_fmt(format_args!("\x1b[{m};{s}$y"));
            }
            _ => {}
        }
    }

    fn esc(&mut self, inter: &[u8], fin: u8) {
        match (inter, fin) {
            ([], b'7') => self.save_cursor(),
            ([], b'8') => self.restore_cursor(),
            ([], b'D') => self.linefeed(),
            ([], b'E') => {
                self.linefeed();
                self.cur.x = 0;
            }
            ([], b'H') => self.tabs[self.cur.x] = true,
            ([], b'M') => self.reverse_index(),
            ([], b'c') => self.full_reset(),
            ([], b'=') => self.modes.app_keypad = true,
            ([], b'>') => self.modes.app_keypad = false,
            ([], b'Z') => self.reply(b"\x1b[?62;22c"),
            ([b'#'], b'8') => {
                for y in 0..self.rows {
                    let row = self.row_mut(y);
                    row.cells.fill(Cell {
                        c: 'E' as u32,
                        fg: 0,
                        bg: 0,
                    });
                    row.extras.clear();
                    row.wrapped = false;
                }
                self.top = 0;
                self.bot = self.rows - 1;
                self.goto(0, 0);
            }
            ([b'('], f) => self.dec_special[0] = f == b'0',
            ([b')'], f) => self.dec_special[1] = f == b'0',
            _ => {}
        }
    }

    fn osc(&mut self, data: &[u8]) {
        let (num, rest) = match data.iter().position(|&b| b == b';') {
            Some(i) => (&data[..i], &data[i + 1..]),
            None => (data, &[][..]),
        };
        match num {
            b"0" | b"2" => {
                self.title.clear();
                self.title.push_str(&String::from_utf8_lossy(rest));
                self.title.retain(|c| !c.is_control());
            }
            b"10" | b"11" | b"12" if rest == b"?" => {
                let i = (num[1] - b'0') as usize;
                let c = self.query_colors[i];
                let (r, g, b) = ((c >> 16) & 255, (c >> 8) & 255, c & 255);
                let n = core::str::from_utf8(num).unwrap_or("10");
                self.reply_fmt(format_args!(
                    "\x1b]{n};rgb:{:04x}/{:04x}/{:04x}\x1b\\",
                    r * 257,
                    g * 257,
                    b * 257
                ));
            }
            _ => {}
        }
    }
}
