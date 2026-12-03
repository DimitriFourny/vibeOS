//! A line editor as a pure state machine (`core` + `alloc` only, no I/O): input bytes in,
//! edited line and terminal output out. The shell's prompt; any program reading lines from a
//! terminal can use it (the userspace tests run it against a real `vibe_term::Terminal`).
//!
//! ```ignore
//! let mut ed = Editor::new(cols);
//! let mut out = Vec::new();
//! ed.start("> ", &mut out);              // draw the prompt
//! // for each chunk of input bytes:
//! let (ev, used) = ed.feed_bytes(&input, &mut out, &mut NoComplete);
//! // write `out` to the terminal; keep `input[used..]` for the next line
//! match ev { Event::Line(l) => {}, Event::Interrupt => {}, Event::Eof => {}, Event::Pending => {} }
//! ```
//!
//! A control-channel interrupt (see [`crate::tty`]) maps to [`Editor::interrupt`], a
//! WINSIZE to [`Editor::set_cols`].
//!
//! Keys (xterm / VT sequences and readline-style control keys):
//!
//! | keys | action |
//! |---|---|
//! | Left, Right, Ctrl-B, Ctrl-F | move one character |
//! | Ctrl/Alt+Left/Right, Alt-B, Alt-F | move one word |
//! | Home, End, Ctrl-A, Ctrl-E | start / end of line |
//! | Backspace, Delete, Ctrl-D (non-empty line) | delete a character |
//! | Ctrl-W, Alt-Backspace, Alt-D | delete a word back (to blank / to word start) / forward |
//! | Ctrl-K, Ctrl-U, Ctrl-Y | kill to end / to start, yank |
//! | Up, Down, Ctrl-P, Ctrl-N | history |
//! | Tab | complete (twice: list candidates) |
//! | Ctrl-L | clear the screen |
//! | Ctrl-C | cancel the line ([`Event::Interrupt`]) |
//! | Ctrl-D (empty line) | [`Event::Eof`] |
//! | Enter (CR or LF) | [`Event::Line`] |
//!
//! Output assumes a VT terminal with auto-wrap whose `\n` also returns the carriage (the
//! serial console and the vibeOS terminal both translate `\n` to `\r\n`). Lines that wrap are
//! redrawn correctly; after a resize call [`Editor::set_cols`], which redraws for the new
//! width (the terminal re-wraps the logical line).

use alloc::string::String;
use alloc::vec::Vec;

/// What a byte (or a notice) did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Still editing.
    Pending,
    /// Enter: the line (also added to the history, unless [`Editor::set_auto_history`] turned
    /// that off).
    Line(String),
    /// Ctrl-C: the line was abandoned.
    Interrupt,
    /// Ctrl-D on an empty line.
    Eof,
}

/// Completion source: candidates for `word`, the text before the cursor back to the previous
/// blank; `before` is the line before that word (empty: command position). Each candidate is
/// the full replacement of `word`; directories end with `/`.
pub trait Complete {
    fn complete(&mut self, before: &str, word: &str) -> Vec<String>;
}

/// No completion.
pub struct NoComplete;

impl Complete for NoComplete {
    fn complete(&mut self, _: &str, _: &str) -> Vec<String> {
        Vec::new()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Esc {
    None,
    Start,
    Csi,
    Ss3,
}

const HISTORY_MAX: usize = 500;

pub struct Editor {
    line: String,
    /// Cursor (byte offset in `line`).
    pos: usize,
    prompt: String,
    prompt_w: usize,
    cols: usize,
    /// Row of the terminal cursor, relative to the prompt's first row, as drawn.
    crow: usize,
    history: Vec<String>,
    hidx: usize,
    draft: String,
    kill: String,
    esc: Esc,
    params: Vec<u8>,
    utf8: [u8; 4],
    ulen: usize,
    uneed: usize,
    last_cr: bool,
    last_tab: bool,
    active: bool,
    /// Enter adds the line to the history.
    auto_history: bool,
}

impl Editor {
    pub fn new(cols: usize) -> Editor {
        Editor {
            line: String::new(),
            pos: 0,
            prompt: String::new(),
            prompt_w: 0,
            cols: cols.max(2),
            crow: 0,
            history: Vec::new(),
            hidx: 0,
            draft: String::new(),
            kill: String::new(),
            esc: Esc::None,
            params: Vec::new(),
            utf8: [0; 4],
            ulen: 0,
            uneed: 0,
            last_cr: false,
            last_tab: false,
            active: false,
            auto_history: true,
        }
    }

    /// The line being edited.
    pub fn line(&self) -> &str {
        &self.line
    }

    /// Cursor position (byte offset).
    pub fn cursor(&self) -> usize {
        self.pos
    }

    pub fn history(&self) -> &[String] {
        &self.history
    }

    pub fn cols(&self) -> usize {
        self.cols
    }

    /// True between [`Editor::start`] and the end of the line.
    pub fn active(&self) -> bool {
        self.active
    }

    /// Starts editing a new line: draws `prompt` (may contain escape sequences) at the
    /// start of the current terminal row.
    pub fn start(&mut self, prompt: &str, out: &mut Vec<u8>) {
        self.prompt.clear();
        self.prompt.push_str(prompt);
        self.prompt_w = visible_width(prompt);
        self.line.clear();
        self.pos = 0;
        self.hidx = self.history.len();
        self.esc = Esc::None;
        self.ulen = 0;
        self.uneed = 0;
        self.last_tab = false;
        self.crow = 0;
        self.active = true;
        if self.prompt_w > 0 && self.prompt_w.is_multiple_of(self.cols) {
            self.refresh(out);
        } else {
            // Just the prompt: no escape sequences unless the line is edited, so a plain
            // log of the session (serial console) stays readable and matchable.
            out.extend_from_slice(self.prompt.as_bytes());
            self.crow = self.prompt_w / self.cols;
        }
    }

    /// The terminal width changed (the terminal re-wrapped what was drawn): redraw.
    pub fn set_cols(&mut self, cols: usize, out: &mut Vec<u8>) {
        let cols = cols.max(2);
        if cols == self.cols {
            return;
        }
        self.cols = cols;
        if self.active {
            self.crow = self.locate(self.pos).0;
            self.refresh(out);
        }
    }

    /// Abandons the line (Ctrl-C or an interrupt notice).
    pub fn interrupt(&mut self, out: &mut Vec<u8>) -> Event {
        if !self.active {
            return Event::Pending;
        }
        self.cursor_to_end(out);
        out.extend_from_slice(b"^C\n");
        self.active = false;
        Event::Interrupt
    }

    /// Whether Enter adds the line to the history (on by default). A caller that joins lines
    /// into one entry (a shell's multi-line command) turns it off and calls
    /// [`Editor::add_history`] itself.
    pub fn set_auto_history(&mut self, on: bool) {
        self.auto_history = on;
    }

    /// Adds a line to the history (skipping blanks and repeats).
    pub fn add_history(&mut self, l: &str) {
        if l.trim().is_empty() || self.history.last().is_some_and(|h| h == l) {
            return;
        }
        if self.history.len() >= HISTORY_MAX {
            self.history.remove(0);
        }
        self.history.push(String::from(l));
    }

    /// Feeds input bytes until a line ends; returns the event and how many bytes were used.
    pub fn feed_bytes(
        &mut self,
        bytes: &[u8],
        out: &mut Vec<u8>,
        c: &mut dyn Complete,
    ) -> (Event, usize) {
        for (i, &b) in bytes.iter().enumerate() {
            let e = self.feed(b, out, c);
            if e != Event::Pending {
                return (e, i + 1);
            }
        }
        (Event::Pending, bytes.len())
    }

    /// Processes one input byte.
    pub fn feed(&mut self, b: u8, out: &mut Vec<u8>, c: &mut dyn Complete) -> Event {
        if !self.active {
            return Event::Pending;
        }
        let was_cr = core::mem::take(&mut self.last_cr);
        let was_tab = core::mem::take(&mut self.last_tab);
        match self.esc {
            Esc::Start => {
                self.esc = Esc::None;
                match b {
                    b'[' => {
                        self.esc = Esc::Csi;
                        self.params.clear();
                    }
                    b'O' => self.esc = Esc::Ss3,
                    b'b' | b'B' => self.move_to(self.word_left(), out),
                    b'f' | b'F' => self.move_to(self.word_right(), out),
                    b'd' | b'D' => {
                        let e = self.word_right();
                        self.delete_range(self.pos, e, true, out);
                    }
                    0x7f | 0x08 => {
                        let s = self.word_left();
                        self.delete_range(s, self.pos, true, out);
                    }
                    _ => {}
                }
                return Event::Pending;
            }
            Esc::Csi => {
                if (0x20..0x40).contains(&b) {
                    if self.params.len() < 16 {
                        self.params.push(b);
                    }
                } else {
                    self.esc = Esc::None;
                    self.csi(b, out);
                }
                return Event::Pending;
            }
            Esc::Ss3 => {
                self.esc = Esc::None;
                self.cursor_key(b, false, out);
                return Event::Pending;
            }
            Esc::None => {}
        }
        if self.uneed > 0 {
            if b & 0xc0 == 0x80 {
                self.utf8[self.ulen] = b;
                self.ulen += 1;
                if self.ulen == self.uneed {
                    self.uneed = 0;
                    if let Some(ch) = core::str::from_utf8(&self.utf8[..self.ulen])
                        .ok()
                        .and_then(|s| s.chars().next())
                    {
                        self.insert(ch, out);
                    }
                }
                return Event::Pending;
            }
            self.uneed = 0; // broken sequence: drop it, handle this byte
        }
        match b {
            0x01 => self.move_to(0, out),
            0x02 => self.move_to(self.prev(self.pos), out),
            0x03 => return self.interrupt(out),
            0x04 if self.line.is_empty() => {
                self.active = false;
                out.extend_from_slice(b"\n");
                return Event::Eof;
            }
            0x04 => self.delete_range(self.pos, self.next(self.pos), false, out),
            0x05 => self.move_to(self.line.len(), out),
            0x06 => self.move_to(self.next(self.pos), out),
            0x08 | 0x7f => self.backspace(out),
            b'\t' => self.complete(c, was_tab, out),
            b'\n' if was_cr => {}
            b'\r' | b'\n' => {
                self.last_cr = b == b'\r';
                return self.enter(out);
            }
            0x0b => {
                let e = self.line.len();
                self.delete_range(self.pos, e, true, out);
            }
            0x0c => {
                out.extend_from_slice(b"\x1b[H\x1b[2J");
                self.crow = 0;
                self.refresh(out);
            }
            0x0e => self.history_move(false, out),
            0x10 => self.history_move(true, out),
            0x15 => self.delete_range(0, self.pos, true, out),
            0x17 => {
                let s = self.blank_left();
                self.delete_range(s, self.pos, true, out);
            }
            0x19 => {
                let k = self.kill.clone();
                for ch in k.chars() {
                    self.insert_quiet(ch);
                }
                self.refresh(out);
            }
            0x1b => self.esc = Esc::Start,
            0x20..=0x7e => self.insert(b as char, out),
            0xc2..=0xdf => self.utf8_start(b, 2),
            0xe0..=0xef => self.utf8_start(b, 3),
            0xf0..=0xf4 => self.utf8_start(b, 4),
            _ => {}
        }
        Event::Pending
    }

    fn utf8_start(&mut self, b: u8, n: usize) {
        self.utf8[0] = b;
        self.ulen = 1;
        self.uneed = n;
    }

    fn csi(&mut self, fin: u8, out: &mut Vec<u8>) {
        // Parameters: "n" or "n;m" (m = xterm modifier: 3 Alt, 5 Ctrl).
        let p = core::str::from_utf8(&self.params).unwrap_or("");
        let mut it = p.split(';');
        let n: u32 = it.next().and_then(|s| s.parse().ok()).unwrap_or(1);
        let m: u32 = it.next().and_then(|s| s.parse().ok()).unwrap_or(1);
        let word = m > 1 && (m - 1) & 6 != 0;
        match fin {
            b'~' => match n {
                1 | 7 => self.move_to(0, out),
                4 | 8 => self.move_to(self.line.len(), out),
                3 if word => {
                    let e = self.word_right();
                    self.delete_range(self.pos, e, true, out);
                }
                3 => self.delete_range(self.pos, self.next(self.pos), false, out),
                _ => {}
            },
            _ => self.cursor_key(fin, word, out),
        }
    }

    fn cursor_key(&mut self, fin: u8, word: bool, out: &mut Vec<u8>) {
        match fin {
            b'A' => self.history_move(true, out),
            b'B' => self.history_move(false, out),
            b'C' if word => self.move_to(self.word_right(), out),
            b'D' if word => self.move_to(self.word_left(), out),
            b'C' => self.move_to(self.next(self.pos), out),
            b'D' => self.move_to(self.prev(self.pos), out),
            b'H' => self.move_to(0, out),
            b'F' => self.move_to(self.line.len(), out),
            _ => {}
        }
    }

    // ---- editing --------------------------------------------------------------------------

    fn prev(&self, i: usize) -> usize {
        self.line[..i]
            .char_indices()
            .next_back()
            .map_or(0, |(k, _)| k)
    }

    fn next(&self, i: usize) -> usize {
        self.line[i..]
            .chars()
            .next()
            .map_or(i, |c| i + c.len_utf8())
    }

    /// Letters, digits, `_`; any non-ASCII character counts as a letter (no Unicode tables
    /// in the shell).
    fn is_word(c: char) -> bool {
        c.is_ascii_alphanumeric() || c == '_' || !c.is_ascii()
    }

    /// Start of the word before the cursor.
    fn word_left(&self) -> usize {
        let s = &self.line[..self.pos];
        let t = s.trim_end_matches(|c| !Self::is_word(c));
        t.trim_end_matches(Self::is_word).len()
    }

    /// End of the word after the cursor.
    fn word_right(&self) -> usize {
        let s = &self.line[self.pos..];
        let t = s.trim_start_matches(|c| !Self::is_word(c));
        let rest = t.trim_start_matches(Self::is_word);
        self.line.len() - rest.len()
    }

    /// Start of the blank-separated word before the cursor (Ctrl-W).
    fn blank_left(&self) -> usize {
        let s = self.line[..self.pos].trim_end_matches(' ');
        s.trim_end_matches(|c| c != ' ').len()
    }

    fn insert_quiet(&mut self, ch: char) {
        self.line.insert(self.pos, ch);
        self.pos += ch.len_utf8();
    }

    fn insert(&mut self, ch: char, out: &mut Vec<u8>) {
        let at_end = self.pos == self.line.len();
        let (r0, _) = self.locate(self.line.len());
        self.insert_quiet(ch);
        let (r1, c1) = self.locate(self.line.len());
        if at_end && r1 == r0 && c1 != 0 && r0 == self.crow {
            // Common case: typing at the end, no wrap: just echo.
            let mut b = [0u8; 4];
            out.extend_from_slice(ch.encode_utf8(&mut b).as_bytes());
        } else {
            self.refresh(out);
        }
    }

    fn backspace(&mut self, out: &mut Vec<u8>) {
        if self.pos == 0 {
            return;
        }
        let p = self.prev(self.pos);
        let at_end = self.pos == self.line.len();
        let (r0, c0) = self.locate(self.pos);
        let w = char_width(self.line[p..].chars().next().unwrap_or(' '));
        self.line.replace_range(p..self.pos, "");
        self.pos = p;
        let (r1, c1) = self.locate(p);
        if at_end && r1 == r0 && c0 == c1 + w && c0 != 0 {
            for _ in 0..w {
                out.push(0x08);
            }
            out.extend_from_slice(b"\x1b[K");
        } else {
            self.refresh(out);
        }
    }

    fn delete_range(&mut self, a: usize, b: usize, save: bool, out: &mut Vec<u8>) {
        if a >= b {
            return;
        }
        if save {
            self.kill.clear();
            self.kill.push_str(&self.line[a..b]);
        }
        self.line.replace_range(a..b, "");
        self.pos = a;
        self.refresh(out);
    }

    fn move_to(&mut self, p: usize, out: &mut Vec<u8>) {
        if p == self.pos {
            return;
        }
        let (r0, c0) = self.locate(self.pos);
        self.pos = p;
        let (r1, c1) = self.locate(p);
        self.go(r0, c0, r1, c1, out);
    }

    /// Moves the terminal cursor from (r0, c0) to (r1, c1) (positions from [`Editor::locate`]).
    fn go(&mut self, r0: usize, c0: usize, r1: usize, c1: usize, out: &mut Vec<u8>) {
        let _ = c0;
        if r1 < r0 {
            csi(out, r0 - r1, b'A');
        } else if r1 > r0 {
            csi(out, r1 - r0, b'B');
        }
        out.push(b'\r');
        if c1 > 0 {
            csi(out, c1, b'C');
        }
        self.crow = r1;
    }

    fn history_move(&mut self, back: bool, out: &mut Vec<u8>) {
        if back {
            if self.hidx == 0 {
                return;
            }
            if self.hidx == self.history.len() {
                self.draft = core::mem::take(&mut self.line);
            }
            self.hidx -= 1;
            self.line = self.history[self.hidx].clone();
        } else {
            if self.hidx >= self.history.len() {
                return;
            }
            self.hidx += 1;
            self.line = if self.hidx == self.history.len() {
                core::mem::take(&mut self.draft)
            } else {
                self.history[self.hidx].clone()
            };
        }
        self.pos = self.line.len();
        self.refresh(out);
    }

    fn enter(&mut self, out: &mut Vec<u8>) -> Event {
        self.cursor_to_end(out);
        out.extend_from_slice(b"\n");
        self.active = false;
        let l = core::mem::take(&mut self.line);
        if self.auto_history {
            self.add_history(&l);
        }
        Event::Line(l)
    }

    /// Puts the terminal cursor after the last character of the line.
    fn cursor_to_end(&mut self, out: &mut Vec<u8>) {
        let (r0, c0) = self.locate(self.pos);
        let (r1, c1) = self.locate(self.line.len());
        if c1 == 0 && r1 > 0 {
            // The line ends exactly at the right margin: go to its last cell so the next
            // '\n' starts the following row instead of leaving an empty one.
            self.go(r0, c0, r1 - 1, 0, out);
            csi(out, self.cols - 1, b'C');
            return;
        }
        if (r0, c0) != (r1, c1) {
            self.go(r0, c0, r1, c1, out);
        }
    }

    // ---- completion ------------------------------------------------------------------------

    fn complete(&mut self, c: &mut dyn Complete, again: bool, out: &mut Vec<u8>) {
        let (start, word, quote) = self.word_before();
        let before = String::from(self.line[..start].trim_start());
        let mut cands = c.complete(&before, &word);
        cands.sort_unstable();
        cands.dedup();
        match cands.len() {
            0 => out.push(0x07),
            1 => {
                let c = cands.pop().unwrap_or_default();
                let mut r = quote_word(&c, quote);
                if !c.ends_with('/') {
                    if let Some(q) = quote {
                        r.push(q);
                    }
                    r.push(' ');
                }
                self.replace_word(start, &r, out);
            }
            _ => {
                let lcp = common_prefix(&cands);
                if lcp.len() > word.len() {
                    let l = quote_word(lcp, quote);
                    self.replace_word(start, &l, out);
                } else if again {
                    self.list(&cands, out);
                } else {
                    out.push(0x07);
                    self.last_tab = true;
                }
            }
        }
    }

    /// The word before the cursor as the shell's tokenizer sees it: `(byte start, text
    /// without quotes and escapes, the quote still open)`.
    fn word_before(&self) -> (usize, String, Option<char>) {
        let (mut start, mut quote, mut esc) = (0, None, false);
        let mut word = String::new();
        for (i, c) in self.line[..self.pos].char_indices() {
            if esc {
                esc = false;
                word.push(c);
                continue;
            }
            match (quote, c) {
                (Some(q), c) if c == q => quote = None,
                (Some('\''), c) => word.push(c),
                (_, '\\') => esc = true,
                (None, '"' | '\'') => quote = Some(c),
                (None, ' ') => {
                    start = i + 1;
                    word.clear();
                }
                (_, c) => word.push(c),
            }
        }
        (start, word, quote)
    }

    fn replace_word(&mut self, start: usize, with: &str, out: &mut Vec<u8>) {
        self.line.replace_range(start..self.pos, with);
        self.pos = start + with.len();
        self.refresh(out);
    }

    /// Lists completion candidates below the line, then redraws the prompt and line.
    fn list(&mut self, cands: &[String], out: &mut Vec<u8>) {
        self.cursor_to_end(out);
        out.extend_from_slice(b"\n");
        let names: Vec<&str> = cands.iter().map(|c| display_name(c)).collect();
        let widths: Vec<usize> = names.iter().map(|n| visible_width(n)).collect();
        write_columns(&names, &widths, self.cols, out);
        self.crow = 0;
        self.refresh(out);
    }

    // ---- drawing ---------------------------------------------------------------------------

    /// Where the character at byte `upto` goes: `(row, col)` from the prompt's first cell.
    fn locate(&self, upto: usize) -> (usize, usize) {
        let cols = self.cols;
        let mut r = self.prompt_w / cols;
        let mut c = self.prompt_w % cols;
        for ch in self.line[..upto].chars() {
            let w = char_width(ch);
            if w == 0 {
                continue;
            }
            if c + w > cols {
                r += 1;
                c = 0;
            }
            c += w;
            if c == cols {
                r += 1;
                c = 0;
            }
        }
        (r, c)
    }

    /// Redraws prompt and line from the prompt's first row and places the cursor.
    fn refresh(&mut self, out: &mut Vec<u8>) {
        if self.crow > 0 {
            csi(out, self.crow, b'A');
        }
        out.extend_from_slice(b"\r\x1b[J");
        out.extend_from_slice(self.prompt.as_bytes());
        out.extend_from_slice(self.line.as_bytes());
        let (er, ec) = self.locate(self.line.len());
        if ec == 0 && er > 0 {
            // Ended exactly at the margin: the terminal waits to wrap; make it wrap now so
            // the cursor row is the one `locate` says.
            out.extend_from_slice(b"\n");
        }
        let (cr, cc) = self.locate(self.pos);
        if (cr, cc) != (er, ec) {
            if er > cr {
                csi(out, er - cr, b'A');
            }
            out.push(b'\r');
            if cc > 0 {
                csi(out, cc, b'C');
            }
        }
        self.crow = cr;
    }
}

fn csi(out: &mut Vec<u8>, n: usize, fin: u8) {
    out.extend_from_slice(b"\x1b[");
    if n != 1 {
        push_num(out, n);
    }
    out.push(fin);
}

fn push_num(out: &mut Vec<u8>, n: usize) {
    let mut b = [0u8; 20];
    let mut i = b.len();
    let mut v = n;
    loop {
        i -= 1;
        b[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    out.extend_from_slice(&b[i..]);
}

/// A completion candidate as typed: inside the open quote `q`, or with blanks, quotes and
/// backslashes escaped.
fn quote_word(c: &str, q: Option<char>) -> String {
    let mut s = String::new();
    match q {
        Some(q) => {
            s.push(q);
            s.push_str(c);
        }
        None => {
            for ch in c.chars() {
                if matches!(ch, ' ' | '"' | '\'' | '\\') {
                    s.push('\\');
                }
                s.push(ch);
            }
        }
    }
    s
}

fn common_prefix(c: &[String]) -> &str {
    let first = c[0].as_str();
    let mut n = first.len();
    for s in &c[1..] {
        n = first
            .char_indices()
            .zip(s.chars())
            .find(|((_, a), b)| a != b)
            .map_or(n.min(s.len()), |((i, _), _)| i)
            .min(n);
    }
    &first[..n]
}

/// The part of a completion candidate shown in a listing (last path component).
fn display_name(c: &str) -> &str {
    let t = c.strip_suffix('/').unwrap_or(c);
    t.rfind('/').map_or(c, |i| &c[i + 1..])
}

/// Columns for a listing of `n` items of at most `maxw` cells in `cols` cells:
/// `(columns, rows, column width)`, items laid out column by column.
pub fn columns(n: usize, maxw: usize, cols: usize) -> (usize, usize, usize) {
    let colw = maxw + 2;
    let ncol = (cols.max(1) / colw).clamp(1, n.max(1));
    let nrow = n.div_ceil(ncol);
    (ncol, nrow, colw)
}

/// Writes `items` (whose visible widths are `widths`) in columns that fit `cols` cells.
pub fn write_columns(items: &[&str], widths: &[usize], cols: usize, out: &mut Vec<u8>) {
    let maxw = widths.iter().copied().max().unwrap_or(0);
    let (ncol, nrow, colw) = columns(items.len(), maxw, cols);
    for r in 0..nrow {
        for c in 0..ncol {
            let i = c * nrow + r;
            if i >= items.len() {
                break;
            }
            out.extend_from_slice(items[i].as_bytes());
            let last = c + 1 == ncol || (c + 1) * nrow + r >= items.len();
            if !last {
                for _ in widths[i]..colw {
                    out.push(b' ');
                }
            }
        }
        out.push(b'\n');
    }
}

/// Cells a character takes in a terminal: 0 (combining), 1, or 2 (East Asian wide, emoji).
pub fn char_width(c: char) -> usize {
    let u = c as u32;
    if u < 0x300 {
        return 1;
    }
    if matches!(u, 0x300..=0x36f | 0x200b..=0x200f | 0xfe00..=0xfe0f | 0x20d0..=0x20ff) {
        return 0;
    }
    if matches!(u,
        0x1100..=0x115f | 0x2e80..=0x303e | 0x3041..=0x33ff | 0x3400..=0x4dbf
        | 0x4e00..=0x9fff | 0xa000..=0xa4cf | 0xac00..=0xd7a3 | 0xf900..=0xfaff
        | 0xfe30..=0xfe4f | 0xff00..=0xff60 | 0xffe0..=0xffe6 | 0x1f300..=0x1f64f
        | 0x1f900..=0x1f9ff | 0x20000..=0x3fffd)
    {
        return 2;
    }
    1
}

/// Visible width of text that may contain escape sequences (CSI, OSC).
pub fn visible_width(s: &str) -> usize {
    let mut w = 0;
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            match it.next() {
                Some('[') => {
                    for d in it.by_ref() {
                        if ('@'..='~').contains(&d) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(d) = it.next() {
                        if d == '\x07' {
                            break;
                        }
                        if d == '\x1b' {
                            it.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else if !c.is_control() {
            w += char_width(c);
        }
    }
    w
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(ed: &mut Editor, bytes: &[u8]) -> Event {
        let mut out = Vec::new();
        ed.feed_bytes(bytes, &mut out, &mut NoComplete).0
    }

    #[test]
    fn edits_and_history() {
        let mut ed = Editor::new(80);
        let mut out = Vec::new();
        ed.start("$ ", &mut out);
        assert_eq!(out, b"$ ");
        assert_eq!(
            feed(&mut ed, b"eco hi\x1b[D\x1b[D\x1b[D\x1b[Dh\r"),
            Event::Line(String::from("echo hi"))
        );
        ed.start("$ ", &mut out);
        assert_eq!(feed(&mut ed, b"\x1b[A\x15x\x03"), Event::Interrupt);
        ed.start("$ ", &mut out);
        assert_eq!(feed(&mut ed, b"\x04"), Event::Eof);
        assert_eq!(ed.history(), ["echo hi"]);
        // Without auto history, lines are the caller's to add.
        ed.set_auto_history(false);
        ed.start("$ ", &mut out);
        assert_eq!(feed(&mut ed, b"ls\r"), Event::Line(String::from("ls")));
        ed.add_history("ls; ls");
        assert_eq!(ed.history(), ["echo hi", "ls; ls"]);
    }

    #[test]
    fn hostile_bytes_never_panic() {
        let mut ed = Editor::new(3);
        let mut out = Vec::new();
        ed.start("\x1b[1m>\x1b[0m ", &mut out);
        let mut x: u32 = 1;
        for _ in 0..20000 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let b = (x & 0xff) as u8;
            if b == b'\r' || b == b'\n' || b == 3 || b == 4 {
                ed.start("> ", &mut out);
                continue;
            }
            let _ = ed.feed(b, &mut out, &mut NoComplete);
            out.clear();
        }
    }

    #[test]
    fn widths() {
        assert_eq!(visible_width("\x1b[1;32mvibe\x1b[0m:/$ "), 8);
        assert_eq!(visible_width("\x1b]0;title\x07ab"), 2);
        assert_eq!(char_width('漢'), 2);
        let mut out = Vec::new();
        write_columns(&["a", "bb", "c"], &[1, 2, 1], 80, &mut out);
        assert_eq!(out, b"a   bb  c\n");
    }
}
