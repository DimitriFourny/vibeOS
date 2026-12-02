//! [`EditBuffer`]: the text-editing model shared by text fields and text areas — a string,
//! a caret and a selection anchor, with UTF-8-safe movement, word jumps and an undo history.
//!
//! It is plain data with no drawing; widgets map key events onto these operations.
//! Undo keeps only the changed text (see [`EditBuffer`]).

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;

/// What a character is for word-jump purposes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Space,
    Word,
    Punct,
}

fn class(c: char) -> Class {
    if c.is_whitespace() {
        Class::Space
    } else if c.is_alphanumeric() || c == '_' {
        Class::Word
    } else {
        Class::Punct
    }
}

/// One primitive change: at byte `at`, `del` was replaced by `ins`.
#[derive(Clone)]
struct Op {
    at: usize,
    del: String,
    ins: String,
}

/// One undo step: the changes in the order they were applied, with the selection and
/// revision before and after.
#[derive(Clone)]
struct Step {
    ops: Vec<Op>,
    before: (usize, usize),
    after: (usize, usize),
    rev_before: u64,
    rev_after: u64,
}

impl Step {
    fn bytes(&self) -> usize {
        self.ops.iter().map(|o| o.del.len() + o.ins.len() + 32).sum::<usize>() + 64
    }
}

/// Maximum number of undo steps kept.
const UNDO_DEPTH: usize = 1000;
/// Maximum bytes of changed text kept for undo (the oldest steps go first).
const UNDO_BYTES: usize = 16 << 20;

/// Kind of the last edit, to merge consecutive typing into one undo step.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EditKind {
    None,
    Insert,
    /// Backspace of one char.
    DeleteBack,
    /// Forward delete of one char.
    DeleteFwd,
}

/// Editable text with a caret and a selection.
///
/// Offsets are byte offsets into the UTF-8 string and always lie on char boundaries. The
/// selection is `anchor..caret` (in either order); it is empty when both are equal.
///
/// Undo history stores only what changed (memory proportional to the edits, not to the
/// text): consecutive typing or deleting merges into one step (a space ends a typing group),
/// and [`EditBuffer::edit_many`] makes several changes one step. Every change advances a
/// [`revision`](EditBuffer::revision) that undo/redo restore, so "modified since saved" is
/// one comparison.
#[derive(Clone)]
pub struct EditBuffer {
    text: String,
    caret: usize,
    anchor: usize,
    multiline: bool,
    undo: VecDeque<Step>,
    redo: Vec<Step>,
    undo_bytes: usize,
    last_edit: EditKind,
    rev: u64,
    next_rev: u64,
    /// Changed span since the last `take_change`: `(start, old_end, new_end)`.
    change: Option<(usize, usize, usize)>,
}

impl EditBuffer {
    /// A buffer holding `text` with the caret at the end. Single-line buffers turn newlines
    /// into spaces.
    pub fn new(text: &str, multiline: bool) -> EditBuffer {
        let mut b = EditBuffer {
            text: String::new(),
            caret: 0,
            anchor: 0,
            multiline,
            undo: VecDeque::new(),
            redo: Vec::new(),
            undo_bytes: 0,
            last_edit: EditKind::None,
            rev: 0,
            next_rev: 1,
            change: None,
        };
        b.set_text(text);
        b.change = None;
        b
    }

    /// The text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Replaces the whole text (caret to the end, history cleared).
    pub fn set_text(&mut self, text: &str) {
        let old = self.text.len();
        self.text.clear();
        self.push_filtered(text);
        self.reset_after_load(old);
        self.caret = self.text.len();
        self.anchor = self.caret;
    }

    /// Clears the text and the undo/redo history, overwriting every byte they held first
    /// (a field that received a secret by mistake). Covers this buffer's current blocks: an
    /// insertion grows the text once before copying (so a paste leaves no prefix behind), but
    /// blocks freed earlier (typing grows it char by char) and copies made elsewhere (the
    /// clipboard, text shaped for display) are not reached.
    pub fn wipe(&mut self) {
        fn zero(s: &mut String) {
            let mut v = core::mem::take(s).into_bytes();
            // The whole allocation, spare capacity included (earlier, longer contents).
            v.clear();
            v.resize(v.capacity(), 0);
            core::hint::black_box(&mut v);
        }
        let old = self.text.len();
        zero(&mut self.text);
        for st in self.undo.iter_mut().chain(self.redo.iter_mut()) {
            for op in &mut st.ops {
                zero(&mut op.del);
                zero(&mut op.ins);
            }
        }
        self.reset_after_load(old);
        self.caret = 0;
        self.anchor = 0;
    }

    /// Replaces the whole text with `text` exactly as given (no character is filtered: a
    /// document's `\r` or other control characters survive a load/save round trip), caret
    /// at the start, history cleared. Takes the string to avoid copying large documents.
    pub fn load(&mut self, text: String) {
        let old = self.text.len();
        self.text = text;
        self.reset_after_load(old);
        self.caret = 0;
        self.anchor = 0;
    }

    fn reset_after_load(&mut self, old_len: usize) {
        self.undo.clear();
        self.redo.clear();
        self.undo_bytes = 0;
        self.last_edit = EditKind::None;
        self.rev = self.next_rev;
        self.next_rev += 1;
        self.change = None;
        self.note_change(0, old_len, self.text.len());
    }

    fn push_filtered(&mut self, s: &str) {
        for c in s.chars() {
            if let Some(c) = self.filter(c) {
                self.text.push(c);
            }
        }
    }

    fn filter(&self, c: char) -> Option<char> {
        match c {
            '\n' if self.multiline => Some('\n'),
            '\r' => None,
            '\n' => Some(' '),
            '\t' => Some(if self.multiline { '\t' } else { ' ' }),
            c if c.is_control() => None,
            c => Some(c),
        }
    }

    /// Caret byte offset.
    pub fn caret(&self) -> usize {
        self.caret
    }

    /// Selection anchor byte offset (equal to the caret when nothing is selected).
    pub fn anchor(&self) -> usize {
        self.anchor
    }

    /// The selected byte range (start <= end).
    pub fn selection(&self) -> Range<usize> {
        self.caret.min(self.anchor)..self.caret.max(self.anchor)
    }

    /// True if a non-empty range is selected.
    pub fn has_selection(&self) -> bool {
        self.caret != self.anchor
    }

    /// The selected text.
    pub fn selected_text(&self) -> &str {
        &self.text[self.selection()]
    }

    fn clamp(&self, pos: usize) -> usize {
        let mut p = pos.min(self.text.len());
        while !self.text.is_char_boundary(p) {
            p -= 1;
        }
        p
    }

    /// Moves the caret to `pos` (clamped to a char boundary); extends the selection if
    /// `extend`, otherwise collapses it.
    pub fn set_caret(&mut self, pos: usize, extend: bool) {
        self.caret = self.clamp(pos);
        if !extend {
            self.anchor = self.caret;
        }
        self.last_edit = EditKind::None;
    }

    /// Selects `range` (clamped), caret at its end.
    pub fn select(&mut self, range: Range<usize>) {
        self.anchor = self.clamp(range.start);
        self.caret = self.clamp(range.end);
        self.last_edit = EditKind::None;
    }

    /// Selects everything.
    pub fn select_all(&mut self) {
        self.select(0..self.text.len());
    }

    /// Previous char boundary before `pos`.
    pub fn prev_char(&self, pos: usize) -> usize {
        self.text[..pos].char_indices().next_back().map_or(0, |(i, _)| i)
    }

    /// Next char boundary after `pos`.
    pub fn next_char(&self, pos: usize) -> usize {
        self.text[pos..].chars().next().map_or(pos, |c| pos + c.len_utf8())
    }

    /// Start of the word at or before `pos` (skips spaces first, then one run of word or
    /// punctuation characters).
    pub fn prev_word(&self, pos: usize) -> usize {
        let mut it = self.text[..pos].char_indices().rev().peekable();
        let mut p = pos;
        while let Some(&(i, c)) = it.peek() {
            if class(c) != Class::Space || c == '\n' && p != pos {
                break;
            }
            p = i;
            it.next();
        }
        let Some(&(_, c0)) = it.peek() else { return p };
        let k = class(c0);
        for (i, c) in it {
            if class(c) != k || c == '\n' {
                break;
            }
            p = i;
        }
        p
    }

    /// End of the word at or after `pos` (skips spaces, then one run).
    pub fn next_word(&self, pos: usize) -> usize {
        let s = &self.text[pos..];
        let mut it = s.char_indices().peekable();
        let mut p = pos;
        while let Some(&(i, c)) = it.peek() {
            if class(c) != Class::Space || c == '\n' && i != 0 {
                break;
            }
            p = pos + i + c.len_utf8();
            it.next();
        }
        let Some(&(_, c0)) = it.peek() else { return p };
        let k = class(c0);
        for (i, c) in it {
            if class(c) != k || c == '\n' {
                break;
            }
            p = pos + i + c.len_utf8();
        }
        p
    }

    /// The word (or run of punctuation / spaces) containing `pos`, for double-click selection.
    pub fn word_at(&self, pos: usize) -> Range<usize> {
        let pos = self.clamp(pos);
        let Some(c) = self.text[pos..].chars().next().filter(|&c| c != '\n') else {
            let s = self.prev_char(pos);
            return if s < pos && !self.text[s..].starts_with('\n') { self.word_at(s) } else { pos..pos };
        };
        let k = class(c);
        let mut start = pos;
        for (i, c) in self.text[..pos].char_indices().rev() {
            if class(c) != k || c == '\n' {
                break;
            }
            start = i;
        }
        let mut end = pos;
        for (i, c) in self.text[pos..].char_indices() {
            if class(c) != k || c == '\n' {
                break;
            }
            end = pos + i + c.len_utf8();
        }
        start..end
    }

    /// Start of the (logical) line containing `pos`.
    pub fn line_start(&self, pos: usize) -> usize {
        self.text[..pos].rfind('\n').map_or(0, |i| i + 1)
    }

    /// End of the (logical) line containing `pos` (before its newline).
    pub fn line_end(&self, pos: usize) -> usize {
        self.text[pos..].find('\n').map_or(self.text.len(), |i| pos + i)
    }

    // ---- changes and history ---------------------------------------------------------------

    /// The current revision: a new value after every change; undo/redo bring back the
    /// revision of the state they restore. Compare with a saved value to know whether the
    /// text is modified.
    pub fn revision(&self) -> u64 {
        self.rev
    }

    /// True if there is something to undo.
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    /// True if there is something to redo.
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Ends the current typing group: the next edit starts a new undo step (e.g. after the
    /// document was saved, so undo can return exactly to the saved text).
    pub fn break_group(&mut self) {
        self.last_edit = EditKind::None;
    }

    /// The span changed since the last call, as `(start, old_end, new_end)`: the text before
    /// `start` and after `old_end` (now `new_end`) is unchanged. `None` if nothing changed.
    pub fn take_change(&mut self) -> Option<(usize, usize, usize)> {
        self.change.take()
    }

    fn note_change(&mut self, s: usize, e: usize, n: usize) {
        self.change = Some(match self.change {
            None => (s, e, n),
            Some((a, b, c)) => {
                let ce = c.max(e);
                (a.min(s), b + (ce - c), ce + n - e)
            }
        });
    }

    /// `text[at..at + len] = s`, recording the changed span.
    fn splice(&mut self, at: usize, len: usize, s: &str) {
        self.text.replace_range(at..at + len, s);
        self.note_change(at, at + len, at + s.len());
    }

    fn bump(&mut self) -> u64 {
        let r = self.next_rev;
        self.next_rev += 1;
        self.rev = r;
        r
    }

    /// Records one primitive change in the history, merging it into the previous step when
    /// it continues the same typing or deleting run.
    fn record(&mut self, kind: EditKind, merge_ok: bool, op: Op, before: (usize, usize)) {
        self.redo.clear();
        let rev_before = self.rev;
        let rev = self.bump();
        let after = (self.caret, self.anchor);
        if merge_ok
            && kind != EditKind::None
            && kind == self.last_edit
            && let Some(top) = self.undo.back_mut()
            && top.rev_after == rev_before
            && let Some(last) = top.ops.last_mut()
        {
            let merged = match kind {
                EditKind::Insert if last.del.is_empty() && op.del.is_empty() && last.at + last.ins.len() == op.at => {
                    last.ins.push_str(&op.ins);
                    true
                }
                EditKind::DeleteBack if last.ins.is_empty() && op.ins.is_empty() && op.at + op.del.len() == last.at => {
                    last.del.insert_str(0, &op.del);
                    last.at = op.at;
                    true
                }
                EditKind::DeleteFwd if last.ins.is_empty() && op.ins.is_empty() && op.at == last.at => {
                    last.del.push_str(&op.del);
                    true
                }
                _ => false,
            };
            if merged {
                self.undo_bytes += op.del.len() + op.ins.len();
                top.after = after;
                top.rev_after = rev;
                self.last_edit = kind;
                self.trim_history();
                return;
            }
        }
        self.push_step(Step { ops: vec![op], before, after, rev_before, rev_after: rev });
        self.last_edit = kind;
    }

    fn push_step(&mut self, s: Step) {
        self.undo_bytes += s.bytes();
        self.undo.push_back(s);
        self.trim_history();
    }

    fn trim_history(&mut self) {
        while self.undo.len() > UNDO_DEPTH || (self.undo_bytes > UNDO_BYTES && self.undo.len() > 1) {
            if let Some(s) = self.undo.pop_front() {
                self.undo_bytes = self.undo_bytes.saturating_sub(s.bytes());
            }
        }
    }

    /// Inserts `s` at the caret, replacing the selection. Returns false if nothing changed.
    pub fn insert(&mut self, s: &str) -> bool {
        let r = self.selection();
        let ml = self.multiline;
        let clean = s.chars().all(|c| !c.is_control() || (ml && (c == '\n' || c == '\t')));
        let filtered;
        let s = if clean {
            s
        } else {
            // Sized once: a growing copy would leave prefixes of a paste (a secret pasted
            // by mistake) in freed blocks that `wipe` cannot reach.
            let mut f = String::with_capacity(s.len());
            f.extend(s.chars().filter_map(|c| self.filter(c)));
            filtered = f;
            &filtered
        };
        if s.is_empty() && r.is_empty() {
            return false;
        }
        // A space ends the typing group, so undo works word by word.
        let kind = if s.chars().count() == 1 && !s.starts_with(' ') { EditKind::Insert } else { EditKind::None };
        let had_sel = !r.is_empty();
        let before = (self.caret, self.anchor);
        let del = String::from(&self.text[r.clone()]);
        // Grow once before the splice (see above): the old block holds only the old text.
        self.text.reserve(s.len());
        self.splice(r.start, r.len(), s);
        self.caret = r.start + s.len();
        self.anchor = self.caret;
        self.record(kind, !had_sel, Op { at: r.start, del, ins: String::from(s) }, before);
        true
    }

    /// Deletes the selection, or the char/word before the caret. Returns false at the start.
    pub fn backspace(&mut self, word: bool) -> bool {
        if self.has_selection() {
            return self.delete_selection();
        }
        if self.caret == 0 {
            return false;
        }
        let a = if word { self.prev_word(self.caret) } else { self.prev_char(self.caret) };
        self.delete_range(a..self.caret, if word { EditKind::None } else { EditKind::DeleteBack })
    }

    /// Deletes the selection, or the char/word after the caret. Returns false at the end.
    pub fn delete(&mut self, word: bool) -> bool {
        if self.has_selection() {
            return self.delete_selection();
        }
        if self.caret == self.text.len() {
            return false;
        }
        let b = if word { self.next_word(self.caret) } else { self.next_char(self.caret) };
        self.delete_range(self.caret..b, if word { EditKind::None } else { EditKind::DeleteFwd })
    }

    /// Removes the selected text (no-op without selection). Returns true if text changed.
    pub fn delete_selection(&mut self) -> bool {
        let r = self.selection();
        if r.is_empty() {
            return false;
        }
        self.delete_range(r, EditKind::None)
    }

    /// Deletes `r`; one-char deletes in the same direction merge into one undo step.
    fn delete_range(&mut self, r: Range<usize>, kind: EditKind) -> bool {
        if r.is_empty() {
            return false;
        }
        let before = (self.caret, self.anchor);
        let del = String::from(&self.text[r.clone()]);
        let kind = if del.chars().count() == 1 { kind } else { EditKind::None };
        self.splice(r.start, r.len(), "");
        self.caret = r.start;
        self.anchor = r.start;
        self.record(kind, true, Op { at: r.start, del, ins: String::new() }, before);
        true
    }

    /// Replaces `range` with `s` (verbatim) as one undo step; the caret goes after it.
    /// Returns false if nothing changed.
    pub fn replace(&mut self, range: Range<usize>, s: &str) -> bool {
        let r = self.clamp(range.start)..self.clamp(range.end.max(range.start));
        let end = r.start + s.len();
        self.edit_many(&mut [(r, s)], end..end)
    }

    /// Applies several replacements as **one** undo step (replace all, indenting lines).
    /// Ranges are in current coordinates, must not overlap (they are sorted here) and are
    /// clamped to char boundaries; `select` (anchor..caret, in the resulting text) is the
    /// selection afterwards. Returns false if nothing changed.
    pub fn edit_many(&mut self, edits: &mut [(Range<usize>, &str)], select: Range<usize>) -> bool {
        edits.sort_by_key(|e| (e.0.start, e.0.end));
        let before = (self.caret, self.anchor);
        let rev_before = self.rev;
        let mut ops = Vec::with_capacity(edits.len());
        let mut floor = usize::MAX;
        // Last to first, so earlier offsets stay valid.
        for (r, s) in edits.iter().rev() {
            let a = self.clamp(r.start).min(floor);
            let b = self.clamp(r.end).clamp(a, floor);
            floor = a;
            if a == b && s.is_empty() {
                continue;
            }
            if &self.text[a..b] == *s {
                continue;
            }
            let del = String::from(&self.text[a..b]);
            self.splice(a, b - a, s);
            ops.push(Op { at: a, del, ins: String::from(*s) });
        }
        if ops.is_empty() {
            return false;
        }
        self.anchor = self.clamp(select.start);
        self.caret = self.clamp(select.end);
        self.redo.clear();
        let rev = self.bump();
        self.push_step(Step { ops, before, after: (self.caret, self.anchor), rev_before, rev_after: rev });
        self.last_edit = EditKind::None;
        true
    }

    /// Moves left by a char or word; with a selection and no `extend`, collapses to its start.
    pub fn move_left(&mut self, word: bool, extend: bool) {
        if !extend && self.has_selection() {
            let s = self.selection().start;
            self.set_caret(s, false);
            return;
        }
        let p = if word { self.prev_word(self.caret) } else { self.prev_char(self.caret) };
        self.set_caret(p, extend);
    }

    /// Moves right by a char or word; with a selection and no `extend`, collapses to its end.
    pub fn move_right(&mut self, word: bool, extend: bool) {
        if !extend && self.has_selection() {
            let e = self.selection().end;
            self.set_caret(e, false);
            return;
        }
        let p = if word { self.next_word(self.caret) } else { self.next_char(self.caret) };
        self.set_caret(p, extend);
    }

    /// Undoes the last edit. Returns false if there is nothing to undo.
    pub fn undo(&mut self) -> bool {
        let Some(s) = self.undo.pop_back() else { return false };
        self.undo_bytes = self.undo_bytes.saturating_sub(s.bytes());
        for op in s.ops.iter().rev() {
            self.splice(op.at, op.ins.len(), &op.del);
        }
        (self.caret, self.anchor) = s.before;
        self.rev = s.rev_before;
        self.last_edit = EditKind::None;
        self.redo.push(s);
        true
    }

    /// Redoes the last undone edit.
    pub fn redo(&mut self) -> bool {
        let Some(s) = self.redo.pop() else { return false };
        for op in &s.ops {
            self.splice(op.at, op.del.len(), &op.ins);
        }
        (self.caret, self.anchor) = s.after;
        self.rev = s.rev_after;
        self.last_edit = EditKind::None;
        self.undo_bytes += s.bytes();
        self.undo.push_back(s);
        true
    }

    /// Capacity of the text's allocation (for measurements).
    pub fn capacity(&self) -> usize {
        self.text.capacity()
    }

    /// Bytes held by the undo/redo history (for measurements).
    pub fn history_bytes(&self) -> usize {
        self.undo_bytes + self.redo.iter().map(Step::bytes).sum::<usize>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wipe_clears_text_and_history() {
        let mut b = EditBuffer::new("", false);
        b.insert("secret one");
        b.select_all();
        b.insert("two");
        assert!(b.can_undo());
        b.wipe();
        assert_eq!(b.text(), "");
        assert!(!b.can_undo());
        b.undo();
        assert_eq!(b.text(), "");
    }

    #[test]
    fn insert_delete_replace() {
        let mut b = EditBuffer::new("hello", false);
        assert_eq!(b.caret(), 5);
        b.insert(" world");
        assert_eq!(b.text(), "hello world");
        b.set_caret(5, false);
        b.set_caret(11, true);
        assert_eq!(b.selected_text(), " world");
        b.insert("!");
        assert_eq!(b.text(), "hello!");
        assert_eq!(b.caret(), 6);
        assert!(b.backspace(false));
        assert_eq!(b.text(), "hello");
        b.set_caret(0, false);
        assert!(!b.backspace(false));
        assert!(b.delete(false));
        assert_eq!(b.text(), "ello");
        b.select_all();
        b.insert("x\ny\tz");
        assert_eq!(b.text(), "x y z", "single-line buffers flatten newlines and tabs");
        let mut m = EditBuffer::new("", true);
        m.insert("a\r\nb");
        assert_eq!(m.text(), "a\nb");
    }

    #[test]
    fn utf8_boundaries() {
        let mut b = EditBuffer::new("aé😀b", false);
        b.move_left(false, false);
        assert_eq!(b.caret(), "aé😀".len());
        b.move_left(false, false);
        assert_eq!(b.caret(), "aé".len());
        assert!(b.backspace(false));
        assert_eq!(b.text(), "a😀b");
        assert_eq!(b.caret(), 1);
        b.set_caret(2, false); // inside the emoji: clamped down to a boundary
        assert_eq!(b.caret(), 1);
        b.set_caret(100, false);
        assert_eq!(b.caret(), b.text().len());
        assert!(!b.delete(false));
        b.set_caret(1, false);
        assert!(b.delete(false));
        assert_eq!(b.text(), "ab");
    }

    #[test]
    fn word_jumps() {
        let b = EditBuffer::new("foo bar_baz, qux", false);
        assert_eq!(b.prev_word(16), 13);
        assert_eq!(b.prev_word(13), 11); // the comma run
        assert_eq!(b.prev_word(11), 4);
        assert_eq!(b.prev_word(4), 0);
        assert_eq!(b.prev_word(0), 0);
        assert_eq!(b.next_word(0), 3);
        assert_eq!(b.next_word(3), 11);
        assert_eq!(b.next_word(11), 12);
        assert_eq!(b.next_word(12), 16);
        assert_eq!(b.word_at(6), 4..11);
        assert_eq!(b.word_at(16), 13..16);
        let mut b = EditBuffer::new("one two three", false);
        assert!(b.backspace(true));
        assert_eq!(b.text(), "one two ");
        b.set_caret(0, false);
        assert!(b.delete(true));
        assert_eq!(b.text(), " two ");
        b.move_right(true, true);
        assert_eq!(b.selected_text(), " two");
    }

    #[test]
    fn selection_collapse_and_extend() {
        let mut b = EditBuffer::new("abcdef", false);
        b.set_caret(2, false);
        b.move_right(false, true);
        b.move_right(false, true);
        assert_eq!(b.selection(), 2..4);
        b.move_left(false, false);
        assert_eq!((b.caret(), b.has_selection()), (2, false));
        b.move_left(false, true);
        assert_eq!(b.selection(), 1..2);
        b.move_right(false, false);
        assert_eq!(b.caret(), 2);
    }

    #[test]
    fn undo_groups_typing() {
        let mut b = EditBuffer::new("", false);
        for c in "hello world".chars() {
            let mut s = [0u8; 4];
            b.insert(c.encode_utf8(&mut s));
        }
        assert!(b.undo());
        assert_eq!(b.text(), "hello ");
        assert!(b.undo());
        assert_eq!(b.text(), "hello");
        assert!(b.undo());
        assert_eq!(b.text(), "");
        assert!(!b.undo());
        assert!(b.redo());
        assert_eq!(b.text(), "hello");
        b.backspace(false);
        b.backspace(false);
        assert_eq!(b.text(), "hel");
        assert!(b.undo());
        assert_eq!(b.text(), "hello");
    }

    #[test]
    fn multiline_lines() {
        let b = EditBuffer::new("ab\ncd\n", true);
        assert_eq!(b.line_start(4), 3);
        assert_eq!(b.line_end(3), 5);
        assert_eq!(b.line_start(6), 6);
        assert_eq!(b.line_end(6), 6);
        assert_eq!(b.prev_word(3), 0);
    }

    #[test]
    fn edit_many_is_one_step_and_revisions_track_saves() {
        let mut b = EditBuffer::new("a\nb\nc", true);
        let r0 = b.revision();
        assert!(b.edit_many(&mut [(4..4, "\t"), (0..0, "\t"), (2..2, "\t")], 0..8));
        assert_eq!(b.text(), "\ta\n\tb\n\tc");
        assert_eq!(b.selection(), 0..8);
        let r1 = b.revision();
        assert_ne!(r0, r1);
        b.insert("x");
        assert!(b.undo());
        assert_eq!(b.revision(), r1);
        assert!(b.undo());
        assert_eq!((b.text(), b.revision()), ("a\nb\nc", r0));
        assert!(b.redo());
        assert_eq!((b.text(), b.revision()), ("\ta\n\tb\n\tc", r1));
        // Verbatim loads keep every character.
        b.load(String::from("x\r\ny\u{c}"));
        assert_eq!(b.text(), "x\r\ny\u{c}");
        assert!(!b.can_undo());
        assert_eq!(b.caret(), 0);
    }

    #[test]
    fn deletes_merge_and_history_is_proportional() {
        let big: String = core::iter::repeat_n("0123456789", 100_000).collect();
        let mut b = EditBuffer::new(&big, true);
        b.set_caret(500_000, false);
        for _ in 0..50 {
            b.insert("x");
            b.set_caret(b.caret() + 1, false);
        }
        assert!(b.history_bytes() < 64 * 1024, "{} bytes of history for a 1 MB text", b.history_bytes());
        let mut b = EditBuffer::new(&big, true);
        b.set_caret(500_000, false);
        b.backspace(false);
        b.backspace(false);
        b.backspace(false);
        b.delete(false);
        assert!(b.undo());
        assert_eq!(b.text().len(), big.len() - 3, "forward delete is its own step");
        assert!(b.undo());
        assert_eq!(b.text(), big, "backspaces merged");
    }

    /// Random edits against a `String` model, with undo/redo round trips and change spans.
    #[test]
    fn fuzz_against_string_model() {
        let mut seed = 7u64;
        let mut rnd = move |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 33) as usize) % n.max(1)
        };
        let pieces = ["a", "b", " ", "\n", "é", "😀", "xyz", "\t", "line\nline"];
        for round in 0..60 {
            let start = "héllo wörld\nsecond line\n\nend";
            let mut b = EditBuffer::new(start, true);
            b.take_change();
            let mut model = String::from(start);
            let mut states = vec![(model.clone(), b.revision())];
            for _ in 0..120 {
                let before = model.clone();
                let snap = |m: &str, p: usize| {
                    let mut p = p.min(m.len());
                    while !m.is_char_boundary(p) {
                        p -= 1;
                    }
                    p
                };
                match rnd(9) {
                    0..=2 => {
                        let p = snap(&model, rnd(model.len() + 1));
                        b.set_caret(p, false);
                        let s = pieces[rnd(pieces.len())];
                        b.insert(s);
                        model.insert_str(p, s);
                    }
                    3 => {
                        let p = snap(&model, rnd(model.len() + 1));
                        b.set_caret(p, false);
                        if b.backspace(false) {
                            let q = model[..p].char_indices().next_back().map_or(0, |(i, _)| i);
                            model.replace_range(q..p, "");
                        }
                    }
                    4 => {
                        let a = snap(&model, rnd(model.len() + 1));
                        let e = snap(&model, a + rnd(8));
                        b.select(a..e);
                        b.delete_selection();
                        model.replace_range(a..e, "");
                    }
                    5 => {
                        let a = snap(&model, rnd(model.len() + 1));
                        let e = snap(&model, a + rnd(5));
                        let a2 = snap(&model, e + 1 + rnd(20));
                        if a2 <= e {
                            continue;
                        }
                        let e2 = snap(&model, a2 + rnd(5));
                        let s = pieces[rnd(pieces.len())];
                        let sel = 0..0;
                        if b.edit_many(&mut [(a2..e2, "Z"), (a..e, s)], sel) {
                            let mut m = model.clone();
                            m.replace_range(a2..e2, "Z");
                            m.replace_range(a..e, s);
                            model = m;
                        }
                    }
                    6 => {
                        if b.undo() {
                            // Every revision names one text: the undone state is a known one.
                            let r = b.revision();
                            model = states.iter().rev().find(|s| s.1 == r).expect("undo to an unknown revision").0.clone();
                        }
                    }
                    _ => {
                        b.set_caret(snap(&model, rnd(model.len() + 1)), rnd(2) == 0);
                    }
                }
                assert_eq!(b.text(), model, "round {round}");
                if let Some((s, oe, ne)) = b.take_change() {
                    assert_eq!(before.get(..s), model.get(..s), "prefix");
                    assert_eq!(before.get(oe..), model.get(ne..), "suffix");
                } else {
                    assert_eq!(before, model);
                }
                // Keep the reference history in step with merged steps.
                let rev = b.revision();
                if !states.iter().any(|s| s.1 == rev) {
                    states.push((model.clone(), rev));
                }
            }
            // Undo everything: back to the start; redo everything: back to the end.
            while b.redo() {}
            let end = String::from(b.text());
            while b.undo() {}
            assert_eq!(b.text(), start);
            while b.redo() {}
            assert_eq!(b.text(), end);
        }
    }
}
