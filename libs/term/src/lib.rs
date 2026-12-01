//! # vibe-term — the terminal emulator core of vibeOS
//!
//! A complete terminal as a pure library (`no_std` + `alloc`, no syscalls, no globals, no
//! clock): an xterm-compatible escape-sequence parser and screen model with scrollback,
//! selection, input encoding, and a damage-driven renderer onto a [`vibe_gfx::Canvas`].
//! The terminal *app* is a thin host around one [`Terminal`]: it moves bytes between the
//! shell and the terminal, forwards input, and paints when asked.
//!
//! ## The host contract
//!
//! - **Output from the program** → [`Terminal::feed`]. Feed everything that is available,
//!   as often as it arrives: feeding only parses and updates the grid (no rendering work per
//!   byte), so megabytes between two frames cost no more than parsing them.
//! - **Replies** (cursor position reports, device attributes, colour queries) accumulate
//!   during `feed`; after each `feed` send [`Terminal::take_replies`] back to the program.
//! - **Input**: [`Terminal::key`], [`Terminal::paste`], [`Terminal::mouse`],
//!   [`Terminal::wheel`] and [`Terminal::set_focus`] append the bytes to send to the program
//!   to a caller-provided buffer (nothing is sent when they return `false`).
//! - **Selection** with the pointer (when [`Terminal::mouse`] did not consume the event):
//!   [`Terminal::select_start`] on press (click count picks [`SelectionKind`]),
//!   [`Terminal::select_update`] on drag, [`Terminal::selection_text`] for copy.
//! - **Painting**: when [`Terminal::needs_paint`] is true (or the time returned by
//!   [`Terminal::next_deadline`] has come), call [`Terminal::paint`] once per frame with the
//!   window's canvas, which must keep its pixels between frames (call
//!   [`Terminal::invalidate`] if they were lost; a replaced canvas is also detected by a
//!   sentinel pixel, but do not rely on it). It repaints only what changed and returns
//!   the damaged [`Region`] to present. An idle terminal (no output, blink off or timed out,
//!   unfocused) asks for no wake-ups: `needs_paint()` is false and `next_deadline` is `None`.
//! - **Size**: [`Terminal::grid_size_for`] turns the canvas size into columns × rows; call
//!   [`Terminal::resize`] (or [`Terminal::resize_to_fit`]) and tell the program (`TIOCSWINSZ`
//!   / `SIGWINCH`) when it changed.
//!
//! Time is a `u64` in milliseconds from any fixed origin (the same clock as `vibe-ui`).
//!
//! ## Example: a host loop
//!
//! ```
//! use vibe_gfx::{GlyphCache, Surface};
//! use vibe_term::{Config, Key, Mods, Scheme, SelectionKind, Terminal};
//!
//! let mut term = Terminal::new(80, 24, Config { scheme: Scheme::light(), ..Config::default() });
//! let size = term.pixel_size_for(80, 24); // window content size for 80×24
//! let mut window = Surface::new(size.w, size.h);
//! let mut glyphs = GlyphCache::new(512 * 1024);
//! let mut to_shell = Vec::new();
//!
//! // Bytes from the shell (here: a prompt and a cursor position request).
//! term.feed(b"\x1b]0;~\x07\x1b[1;32muser@vibe\x1b[0m:~$ \x1b[6n");
//! to_shell.extend(term.take_replies()); // "\x1b[1;20R": write it to the shell
//! assert_eq!(term.title(), "~");
//!
//! // A key press: echo comes back from the shell as output.
//! term.key(Key::Char('l'), Mods::NONE, &mut to_shell);
//! term.key(Key::Enter, Mods::NONE, &mut to_shell);
//! assert_eq!(&to_shell[to_shell.len() - 2..], b"l\r");
//! term.feed(b"l\r\n");
//!
//! // A frame: the first paint covers the whole window.
//! let now = 1_000;
//! assert!(term.needs_paint());
//! let damage = term.paint(&mut window.canvas(), &mut glyphs, now);
//! assert_eq!(damage.bounds(), window.bounds());
//! // Nothing changed: an incremental frame paints (almost) nothing.
//! term.set_focus(false, &mut to_shell); // unfocused: hollow cursor, no blinking
//! let damage = term.paint(&mut window.canvas(), &mut glyphs, now + 16);
//! assert!(damage.area() < (size.w * size.h / 10) as u64);
//! assert!(!term.needs_paint() && term.next_deadline(now + 16).is_none());
//!
//! // Double-click selects a word; copy it.
//! term.select_start(2, 0, SelectionKind::Word);
//! assert_eq!(term.selection_text().as_deref(), Some("user@vibe:~"));
//!
//! // Window resized by the user.
//! if term.resize_to_fit(vibe_gfx::Size::new(500, 300)) {
//!     let (cols, rows) = term.size(); // tell the pty
//!     assert!(cols < 80 && rows < 24);
//! }
//! ```
//!
//! ## Modules
//!
//! - `parser`: Paul Williams' VT state machine with incremental UTF-8 (`parser.rs`).
//! - `screen`: the effect of every sequence on the grid, cursor and modes (`screen.rs`);
//!   `grid`, `cell`: storage; `reflow`: resize with re-wrapping; `history`: compact
//!   scrollback ring.
//! - `select`: selection and text extraction; `input`: key/paste/mouse encoding.
//! - `render`, `boxdraw`, `scheme`: painting, line-drawing geometry, colours.
#![no_std]
#![warn(missing_docs)]

extern crate alloc;
#[cfg(test)]
extern crate std;

mod boxdraw;
mod cell;
mod grid;
mod history;
mod input;
mod parser;
mod reflow;
mod render;
mod scheme;
mod screen;
mod select;
mod width;

#[cfg(test)]
mod tests;

use alloc::string::String;
use alloc::vec::Vec;

use vibe_gfx::{Canvas, Font, GlyphCache, Point, Region, Size};

pub use input::{Key, Mods, MouseAction, MouseButton, MouseEvent};
pub use scheme::Scheme;
pub use screen::{CursorShape, Modes, MouseMode};
pub use select::SelectionKind;

use parser::Parser;
use render::{Fonts, Frame, Metrics, Renderer};
use screen::Screen;
use select::Selection;

/// How long synchronized output (mode 2026) may hold back painting.
const SYNC_TIMEOUT_MS: u64 = 150;

static SOURCE_CODE_PRO: &[u8] = include_bytes!("../../../assets/fonts/SourceCodePro-Regular.ttf");
static SOURCE_CODE_PRO_BOLD: &[u8] = include_bytes!("../../../assets/fonts/SourceCodePro-Bold.ttf");

/// Terminal settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Config {
    /// Font size in pixels per em (default 15).
    pub font_size: f32,
    /// Line height as a multiple of the font's natural line height (default 1.0).
    pub line_height: f32,
    /// Empty space around the cell grid, in pixels (default 8).
    pub padding: i32,
    /// Colours.
    pub scheme: Scheme,
    /// Scrollback lines kept (default 10 000).
    pub scrollback: usize,
    /// Cursor shape unless the program sets one (DECSCUSR).
    pub cursor_shape: CursorShape,
    /// Blink the cursor unless the program says otherwise.
    pub cursor_blink: bool,
    /// Blink half-period in milliseconds (default 530).
    pub blink_interval_ms: u32,
    /// Stop blinking (cursor stays on) after this long without input or output, so an idle
    /// terminal needs no wake-ups (default 15 000; 0 = blink forever).
    pub blink_timeout_ms: u32,
    /// Bold text in palette colours 0–7 uses the bright variants 8–15 (default true).
    pub bold_is_bright: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            font_size: 15.0,
            line_height: 1.0,
            padding: 8,
            scheme: Scheme::dark(),
            scrollback: 10_000,
            cursor_shape: CursorShape::Block,
            cursor_blink: true,
            blink_interval_ms: 530,
            blink_timeout_ms: 15_000,
            bold_is_bright: true,
        }
    }
}

/// A terminal: screen state, scrollback, selection, input encoding and renderer.
pub struct Terminal {
    parser: Parser,
    pub(crate) screen: Screen,
    renderer: Renderer,
    config: Config,
    /// Lines scrolled back from the bottom.
    pub(crate) offset: usize,
    pub(crate) selection: Option<Selection>,
    sel_dirty: bool,
    focused: bool,
    focus_dirty: bool,
    needs_paint: bool,
    blink_epoch: u64,
    blink_reset: bool,
    sync_since: Option<u64>,
    mouse_last: Option<(u16, u16)>,
}

impl Terminal {
    /// A `cols × rows` terminal drawing with the built-in Source Code Pro fonts.
    pub fn new(cols: u16, rows: u16, config: Config) -> Terminal {
        // The embedded fonts are known-good TrueType files.
        let regular = Font::from_bytes(SOURCE_CODE_PRO).ok();
        let bold = Font::from_bytes(SOURCE_CODE_PRO_BOLD).ok();
        match regular {
            Some(r) => Terminal::with_fonts(cols, rows, config, r, bold),
            None => unreachable!("embedded font is valid"),
        }
    }

    /// A terminal drawing with the given monospace fonts (`bold` falls back to `regular`).
    pub fn with_fonts(
        cols: u16,
        rows: u16,
        config: Config,
        regular: Font<'static>,
        bold: Option<Font<'static>>,
    ) -> Terminal {
        let m = Metrics::new(
            &regular,
            config.font_size,
            config.padding,
            config.line_height,
        );
        let mut screen = Screen::new(cols as usize, rows as usize, config.scrollback);
        set_query_colors(&mut screen, &config.scheme);
        Terminal {
            parser: Parser::new(),
            screen,
            renderer: Renderer::new(Fonts { regular, bold }, m),
            config,
            offset: 0,
            selection: None,
            sel_dirty: false,
            focused: true,
            focus_dirty: false,
            needs_paint: true,
            blink_epoch: 0,
            blink_reset: true,
            sync_since: None,
            mouse_last: None,
        }
    }

    // ---- output from the program --------------------------------------------------------

    /// Processes bytes written by the program. Cheap: parsing and grid updates only.
    pub fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let pushed = self.screen.history.pushed;
        self.parser.advance(&mut self.screen, bytes);
        self.needs_paint = true;
        self.blink_reset = true;
        if self.screen.alt {
            self.offset = 0;
        } else if self.offset > 0 {
            // Keep the scrolled-back view on the same text while output arrives.
            let added = (self.screen.history.pushed - pushed) as usize;
            self.offset = (self.offset + added).min(self.screen.history.len());
        }
        self.offset = self.offset.min(self.max_offset());
        if self.screen.cleared {
            self.screen.cleared = false;
            if self.selection.take().is_some() {
                self.sel_dirty = true;
            }
        }
    }

    /// Takes the bytes the terminal must send back to the program (answers to status
    /// queries). Empty (and allocation-free) when there are none.
    pub fn take_replies(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.screen.replies)
    }

    /// True once after the program rang the bell (BEL).
    pub fn take_bell(&mut self) -> bool {
        core::mem::take(&mut self.screen.bell)
    }

    /// Window title set by the program (OSC 0/2), empty if none.
    pub fn title(&self) -> &str {
        &self.screen.title
    }

    /// Current modes (mouse reporting, bracketed paste, alternate screen, …).
    pub fn modes(&self) -> Modes {
        self.screen.modes
    }

    /// Grid size `(cols, rows)`.
    pub fn size(&self) -> (u16, u16) {
        (self.screen.cols as u16, self.screen.rows as u16)
    }

    /// Cursor position `(col, row)` on the screen.
    pub fn cursor(&self) -> (u16, u16) {
        (self.screen.cur.x as u16, self.screen.cur.y as u16)
    }

    /// Text of screen row `row` (trailing blanks removed; not affected by scrolling).
    pub fn line_text(&self, row: u16) -> String {
        if (row as usize) < self.screen.rows {
            self.screen.row_text(row as usize)
        } else {
            String::new()
        }
    }

    /// Text of view row `row` as currently displayed (scrollback included).
    pub fn view_text(&self, row: u16) -> String {
        self.line(self.view_id(row as usize))
            .map_or(String::new(), |l| {
                screen::row_text(&l, 0, self.screen.cols, true)
            })
    }

    // ---- size -----------------------------------------------------------------------------

    /// Size of one cell in pixels.
    pub fn cell_size(&self) -> Size {
        Size::new(self.renderer.m.cw, self.renderer.m.ch)
    }

    /// Grid size `(cols, rows)` that fits a canvas of `px` pixels (at least 2 × 1).
    pub fn grid_size_for(&self, px: Size) -> (u16, u16) {
        let m = &self.renderer.m;
        let cols = (px.w - 2 * m.pad).max(0) / m.cw;
        let rows = (px.h - 2 * m.pad).max(0) / m.ch;
        (
            cols.clamp(2, screen::MAX_COLS as i32) as u16,
            rows.clamp(1, screen::MAX_ROWS as i32) as u16,
        )
    }

    /// Canvas size needed for a `cols × rows` grid (padding included).
    pub fn pixel_size_for(&self, cols: u16, rows: u16) -> Size {
        let m = &self.renderer.m;
        Size::new(
            cols as i32 * m.cw + 2 * m.pad,
            rows as i32 * m.ch + 2 * m.pad,
        )
    }

    /// The cell under canvas point `p`, clamped to the grid.
    pub fn cell_at(&self, p: Point) -> (u16, u16) {
        let m = &self.renderer.m;
        let x = ((p.x - m.pad).max(0) / m.cw).min(self.screen.cols as i32 - 1);
        let y = ((p.y - m.pad).max(0) / m.ch).min(self.screen.rows as i32 - 1);
        (x as u16, y as u16)
    }

    /// Resizes the grid, re-wrapping the primary screen and scrollback. The program must be
    /// told the new size (`SIGWINCH`).
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let (c, r) = (cols as usize, rows as usize);
        if (c.clamp(2, screen::MAX_COLS), r.clamp(1, screen::MAX_ROWS))
            == (self.screen.cols, self.screen.rows)
        {
            return;
        }
        self.screen.resize(c, r);
        self.selection = None;
        self.offset = self.offset.min(self.max_offset());
        self.mouse_last = None;
        self.needs_paint = true;
    }

    /// Resizes to fit a canvas of `px` pixels; true if the grid size changed.
    pub fn resize_to_fit(&mut self, px: Size) -> bool {
        let (c, r) = self.grid_size_for(px);
        let changed = (c, r) != self.size();
        self.resize(c, r);
        changed
    }

    // ---- appearance -----------------------------------------------------------------------

    /// The configuration.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Switches colour scheme (repaints everything).
    pub fn set_scheme(&mut self, scheme: Scheme) {
        self.config.scheme = scheme;
        set_query_colors(&mut self.screen, &scheme);
        self.invalidate();
    }

    /// Changes the font size and padding; the cell size changes, so the host should resize
    /// the grid ([`Terminal::resize_to_fit`]) afterwards.
    pub fn set_font_size(&mut self, size: f32, padding: i32) {
        self.config.font_size = size;
        self.config.padding = padding;
        self.renderer.m = Metrics::new(
            &self.renderer.fonts.regular,
            size,
            padding,
            self.config.line_height,
        );
        self.invalidate();
    }

    /// Changes the scrollback limit (oldest lines are dropped if needed).
    pub fn set_scrollback(&mut self, lines: usize) {
        self.config.scrollback = lines;
        self.screen.history.set_max(lines);
        self.offset = self.offset.min(self.max_offset());
        self.needs_paint = true;
    }

    /// Tells the terminal it gained or lost keyboard focus (unfocused: hollow, steady
    /// cursor). Appends a focus report for the program if it asked for them (mode 1004).
    pub fn set_focus(&mut self, focused: bool, out: &mut Vec<u8>) {
        if focused != self.focused {
            self.focused = focused;
            self.focus_dirty = true;
            self.needs_paint = true;
            self.blink_reset = true;
            if self.screen.modes.focus_events {
                out.extend_from_slice(if focused { b"\x1b[I" } else { b"\x1b[O" });
            }
        }
    }

    // ---- input ----------------------------------------------------------------------------

    /// Encodes a key press for the program into `out`; returns true if bytes were added.
    ///
    /// Shift+PageUp/PageDown/Home/End scroll the scrollback instead (outside the alternate
    /// screen) and return false. Any key that sends bytes scrolls back to the bottom.
    pub fn key(&mut self, key: Key, mods: Mods, out: &mut Vec<u8>) -> bool {
        if mods == Mods::SHIFT && !self.screen.alt {
            match key {
                Key::PageUp => return self.scroll_pages(1),
                Key::PageDown => return self.scroll_pages(-1),
                Key::Home => return self.scroll_to_top(),
                Key::End => return self.scroll_to_bottom(),
                _ => {}
            }
        }
        let sent = input::encode_key(key, mods, &self.screen.modes, out);
        if sent {
            self.scroll_to_bottom();
            self.blink_reset = true;
            self.needs_paint = true;
        }
        sent
    }

    /// Encodes pasted text into `out` (bracketed if the program enabled it).
    pub fn paste(&mut self, text: &str, out: &mut Vec<u8>) {
        input::encode_paste(text, self.screen.modes.bracketed_paste, out);
        self.scroll_to_bottom();
    }

    /// Encodes a pointer event if the program enabled mouse reporting; returns false if it
    /// did not (or Shift is held, which by convention keeps the pointer for selection), in
    /// which case the host handles the event itself (selection, scrolling).
    pub fn mouse(&mut self, ev: MouseEvent, out: &mut Vec<u8>) -> bool {
        if ev.mods.contains(Mods::SHIFT) {
            return false;
        }
        let ev = MouseEvent {
            col: ev.col.min(self.screen.cols as u16 - 1),
            row: ev.row.min(self.screen.rows as u16 - 1),
            ..ev
        };
        input::encode_mouse(ev, &self.screen.modes, &mut self.mouse_last, out)
    }

    /// Handles `lines` wheel notches (positive = up/back) over cell `(col, row)`: reported to
    /// the program if it wants mouse events, turned into cursor keys in the alternate screen
    /// (mode 1007), otherwise scrolls the scrollback. Returns true if bytes were added.
    pub fn wheel(&mut self, lines: i32, col: u16, row: u16, mods: Mods, out: &mut Vec<u8>) -> bool {
        if lines == 0 {
            return false;
        }
        let n = lines.unsigned_abs().min(100);
        if self.screen.modes.mouse != MouseMode::Off && !mods.contains(Mods::SHIFT) {
            let action = if lines > 0 {
                MouseAction::WheelUp
            } else {
                MouseAction::WheelDown
            };
            let mut any = false;
            for _ in 0..n {
                any |= self.mouse(
                    MouseEvent {
                        action,
                        col,
                        row,
                        mods,
                    },
                    out,
                );
            }
            return any;
        }
        if self.screen.alt {
            if !self.screen.modes.alt_scroll {
                return false;
            }
            let k = if lines > 0 { Key::Up } else { Key::Down };
            for _ in 0..n {
                input::encode_key(k, Mods::NONE, &self.screen.modes, out);
            }
            return true;
        }
        self.scroll_lines(lines);
        false
    }

    // ---- scrolling --------------------------------------------------------------------------

    fn max_offset(&self) -> usize {
        if self.screen.alt {
            0
        } else {
            self.screen.history.len()
        }
    }

    fn set_offset(&mut self, o: usize) -> bool {
        let o = o.min(self.max_offset());
        if o != self.offset {
            self.offset = o;
            self.needs_paint = true;
        }
        false
    }

    /// Scrolls the view `n` lines back into the scrollback (negative: towards the bottom).
    /// Returns false (no bytes to send), for symmetry with input handlers.
    pub fn scroll_lines(&mut self, n: i32) -> bool {
        let o = (self.offset as i64 + n as i64).max(0) as usize;
        self.set_offset(o)
    }

    /// Scrolls by `n` pages (a page is the screen height minus one line).
    pub fn scroll_pages(&mut self, n: i32) -> bool {
        let page = (self.screen.rows.max(2) - 1) as i32;
        self.scroll_lines(n.saturating_mul(page))
    }

    /// Scrolls to the newest output (the view then follows output again).
    pub fn scroll_to_bottom(&mut self) -> bool {
        self.set_offset(0)
    }

    /// Scrolls to the oldest scrollback line.
    pub fn scroll_to_top(&mut self) -> bool {
        self.set_offset(usize::MAX)
    }

    /// Lines the view is scrolled back (0 = at the bottom, following output).
    pub fn scroll_offset(&self) -> usize {
        self.offset
    }

    /// Lines in the scrollback.
    pub fn scrollback_len(&self) -> usize {
        self.screen.history.len()
    }

    // ---- selection --------------------------------------------------------------------------

    /// Starts a selection at view cell `(col, row)`. A [`SelectionKind::Char`] selection
    /// becomes visible once [`Terminal::select_update`] moves it; word and line selections
    /// show immediately.
    pub fn select_start(&mut self, col: u16, row: u16, kind: SelectionKind) {
        let p = self.view_pos(col, row);
        self.selection = Some(Selection {
            anchor: p,
            head: p,
            kind,
            active: kind != SelectionKind::Char,
        });
        self.sel_dirty = true;
        self.needs_paint = true;
    }

    /// Extends the selection to view cell `(col, row)`.
    pub fn select_update(&mut self, col: u16, row: u16) {
        let p = self.view_pos(col, row);
        if let Some(s) = &mut self.selection
            && (s.head != p || !s.active)
        {
            if s.head != p {
                s.active = true;
            }
            s.head = p;
            self.sel_dirty = true;
            self.needs_paint = true;
        }
    }

    /// Selects everything (scrollback and screen).
    pub fn select_all(&mut self) {
        let last = self.screen.history.pushed + self.screen.rows as u64 - 1;
        let first = self.first_id();
        self.selection = Some(Selection {
            anchor: (first, 0),
            head: (last, self.screen.cols - 1),
            kind: SelectionKind::Char,
            active: true,
        });
        self.sel_dirty = true;
        self.needs_paint = true;
    }

    /// Removes the selection.
    pub fn select_clear(&mut self) {
        if self.selection.take().is_some() {
            self.sel_dirty = true;
            self.needs_paint = true;
        }
    }

    /// True if text is selected.
    pub fn has_selection(&self) -> bool {
        self.sel_range().is_some()
    }

    /// The selected text for the clipboard: wrapped lines joined, other lines separated by
    /// `\n`, trailing blanks of each line removed.
    pub fn selection_text(&self) -> Option<String> {
        self.sel_text()
    }

    fn view_pos(&self, col: u16, row: u16) -> select::Pos {
        let row = (row as usize).min(self.screen.rows - 1);
        (self.view_id(row), (col as usize).min(self.screen.cols - 1))
    }

    // ---- painting -----------------------------------------------------------------------------

    /// True if something changed since the last [`Terminal::paint`].
    /// While a program holds output back with synchronized updates (mode 2026) this is false
    /// until the update ends or [`Terminal::next_deadline`] (the hold timeout) passes.
    pub fn needs_paint(&self) -> bool {
        self.needs_paint && !(self.screen.modes.synchronized && self.sync_since.is_some())
    }

    /// Forces the next paint to repaint everything (e.g. the canvas pixels were lost).
    pub fn invalidate(&mut self) {
        self.renderer.invalidate();
        self.needs_paint = true;
    }

    fn blinking(&self) -> bool {
        self.focused
            && self.screen.modes.cursor_visible
            && self.offset == 0
            && self.screen.cursor_blink.unwrap_or(self.config.cursor_blink)
            && self.config.blink_interval_ms > 0
    }

    fn cursor_phase(&self, now: u64) -> bool {
        if !self.blinking() {
            return true;
        }
        let t = now.saturating_sub(self.blink_epoch);
        if self.config.blink_timeout_ms > 0 && t >= self.config.blink_timeout_ms as u64 {
            return true;
        }
        (t / self.config.blink_interval_ms as u64).is_multiple_of(2)
    }

    /// When the terminal next needs painting without any input: the next cursor blink
    /// transition, or the end of a synchronized-output hold. `None` when idle.
    pub fn next_deadline(&self, now: u64) -> Option<u64> {
        if self.screen.modes.synchronized
            && let Some(t) = self.sync_since
            && self.needs_paint
        {
            return Some(t + SYNC_TIMEOUT_MS);
        }
        if !self.blinking() || self.blink_reset {
            return None;
        }
        let t = now.saturating_sub(self.blink_epoch);
        let timeout = self.config.blink_timeout_ms as u64;
        if timeout > 0 && t >= timeout {
            return None;
        }
        let iv = self.config.blink_interval_ms as u64;
        Some(self.blink_epoch + (t / iv + 1) * iv)
    }

    /// Paints the terminal into `canvas` (whose size should be [`Terminal::pixel_size_for`]
    /// the grid, or larger) and returns the area that changed. `now` drives cursor blinking.
    pub fn paint(&mut self, canvas: &mut Canvas<'_>, glyphs: &mut GlyphCache, now: u64) -> Region {
        if self.screen.modes.synchronized {
            match self.sync_since {
                Some(t) if now >= t + SYNC_TIMEOUT_MS => self.sync_since = Some(now), // timed out: show it
                Some(_) => return Region::new(),
                None => {
                    self.sync_since = Some(now);
                    return Region::new();
                }
            }
        } else {
            self.sync_since = None;
        }
        if self.blink_reset {
            self.blink_reset = false;
            self.blink_epoch = now;
        }
        let selection = self.sel_range();
        let cursor_on = self.screen.modes.cursor_visible && self.cursor_phase(now);
        let frame = Frame {
            scheme: &self.config.scheme,
            offset: self.offset,
            selection,
            cursor_on,
            cursor_shape: self.screen.cursor_shape.unwrap_or(self.config.cursor_shape),
            focused: self.focused,
            bold_is_bright: self.config.bold_is_bright,
            force_all: self.sel_dirty || self.focus_dirty,
        };
        let damage = self.renderer.paint(canvas, glyphs, &self.screen, &frame);
        let a = self.screen.alt as usize;
        self.screen.grids[a].clear_dirty();
        self.screen.all_dirty = false;
        self.screen.hint = screen::ScrollHint::None;
        self.screen.hist_scrolled = false;
        self.sel_dirty = false;
        self.focus_dirty = false;
        self.needs_paint = false;
        damage
    }

    /// Heap memory used by the screens and the scrollback, in bytes.
    pub fn memory_usage(&self) -> usize {
        self.screen.heap_bytes()
    }
}

fn set_query_colors(screen: &mut Screen, s: &Scheme) {
    screen.query_colors = [
        s.fg.0 & 0xFF_FFFF,
        s.bg.0 & 0xFF_FFFF,
        s.cursor.0 & 0xFF_FFFF,
    ];
}
