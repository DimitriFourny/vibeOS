//! Indentation edits for the text area, as pure functions over the text: indent/outdent the
//! lines of a selection, soft tabs, the auto-indent of a new line, smart Home.
//!
//! `width` is the indent unit: `0` means one tab character, `n > 0` means `n` spaces.

use alloc::string::String;
use alloc::vec::Vec;
use core::ops::Range;

/// The text of one indent unit.
pub fn unit(width: u8) -> String {
    if width == 0 {
        String::from("\t")
    } else {
        core::iter::repeat_n(' ', width as usize).collect()
    }
}

fn line_start(text: &str, pos: usize) -> usize {
    text[..pos].rfind('\n').map_or(0, |i| i + 1)
}

fn line_end(text: &str, pos: usize) -> usize {
    text[pos..].find('\n').map_or(text.len(), |i| pos + i)
}

/// Start offsets of the lines a selection covers. A selection that ends at the very start
/// of a line does not include that line (selecting whole lines with the mouse ends there).
pub fn covered_lines(text: &str, sel: Range<usize>) -> Vec<usize> {
    let first = line_start(text, sel.start);
    let mut last_pos = sel.end;
    if sel.end > sel.start && line_start(text, sel.end) == sel.end {
        last_pos = sel.end - 1;
    }
    let last = line_start(text, last_pos.max(first));
    let mut out = Vec::new();
    let mut p = first;
    loop {
        out.push(p);
        if p >= last {
            break;
        }
        p = line_end(text, p) + 1;
    }
    out
}

/// True if the selection spans more than one line (Tab then indents lines instead of
/// replacing the selection).
pub fn is_multiline(text: &str, sel: &Range<usize>) -> bool {
    !sel.is_empty() && covered_lines(text, sel.clone()).len() > 1
}

/// Maps an offset through sorted, non-overlapping edits `(range, inserted_len)`. Offsets
/// inside a deleted range land at its start; an offset at an insertion point moves after
/// the insertion only if `after_insert`.
pub fn map_pos(pos: usize, edits: &[(Range<usize>, usize)], after_insert: bool) -> usize {
    let mut shift: isize = 0;
    for (r, n) in edits {
        if pos < r.start || (pos == r.start && r.is_empty() && !after_insert) {
            break;
        }
        if pos < r.end {
            return (r.start as isize + shift) as usize;
        }
        shift += *n as isize - r.len() as isize;
    }
    (pos as isize + shift) as usize
}

/// The edits that indent every line covered by `sel` by one unit, and the selection
/// (anchor..caret, same direction as `anchor..caret`) afterwards.
pub fn indent(text: &str, anchor: usize, caret: usize, width: u8) -> (Vec<(Range<usize>, String)>, Range<usize>) {
    let sel = anchor.min(caret)..anchor.max(caret);
    let u = unit(width);
    let mut edits = Vec::new();
    for ls in covered_lines(text, sel) {
        // Empty lines stay empty.
        if ls < text.len() && text.as_bytes()[ls] != b'\n' {
            edits.push((ls..ls, u.clone()));
        }
    }
    let spans: Vec<(Range<usize>, usize)> = edits.iter().map(|(r, s)| (r.clone(), s.len())).collect();
    // Selection edges at a line start move with the text (they keep covering whole lines).
    let a = map_pos(anchor, &spans, anchor >= caret);
    let c = map_pos(caret, &spans, caret >= anchor);
    (edits, a..c)
}

/// The edits that remove one unit of leading whitespace (a tab, or up to `width` spaces,
/// 4 when indenting with tabs) from every covered line, and the selection afterwards.
pub fn outdent(text: &str, anchor: usize, caret: usize, width: u8) -> (Vec<(Range<usize>, String)>, Range<usize>) {
    let sel = anchor.min(caret)..anchor.max(caret);
    let max_spaces = if width == 0 { 4 } else { width as usize };
    let mut edits = Vec::new();
    for ls in covered_lines(text, sel) {
        let b = &text.as_bytes()[ls..];
        let n = if b.first() == Some(&b'\t') { 1 } else { b.iter().take(max_spaces).take_while(|&&c| c == b' ').count() };
        if n > 0 {
            edits.push((ls..ls + n, String::new()));
        }
    }
    let spans: Vec<(Range<usize>, usize)> = edits.iter().map(|(r, s)| (r.clone(), s.len())).collect();
    (edits, map_pos(anchor, &spans, false)..map_pos(caret, &spans, false))
}

/// What Tab inserts at `pos` without a multi-line selection: a tab, or spaces up to the next
/// multiple of `width` columns (soft tabs).
pub fn soft_tab(text: &str, pos: usize, width: u8) -> String {
    if width == 0 {
        return String::from("\t");
    }
    let col = text[line_start(text, pos)..pos].chars().count();
    let w = width as usize;
    core::iter::repeat_n(' ', w - col % w).collect()
}

/// The leading whitespace a new line opened at `pos` inherits (up to `pos`).
pub fn auto_indent(text: &str, pos: usize) -> &str {
    let ls = line_start(text, pos);
    let ws = text[ls..pos].bytes().take_while(|&b| b == b' ' || b == b'\t').count();
    &text[ls..ls + ws]
}

/// Smart Home: the first non-blank character of the line, or the line start if the caret
/// is already there (or the line is blank up to the caret).
pub fn smart_home(text: &str, pos: usize) -> usize {
    let ls = line_start(text, pos);
    let le = line_end(text, pos);
    let ws = text[ls..le].bytes().take_while(|&b| b == b' ' || b == b'\t').count();
    let first = ls + ws;
    if pos == first {
        ls
    } else {
        first
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    fn apply(text: &str, edits: &[(Range<usize>, String)]) -> String {
        let mut t = text.to_string();
        for (r, s) in edits.iter().rev() {
            t.replace_range(r.clone(), s);
        }
        t
    }

    #[test]
    fn indent_and_outdent_lines() {
        let t = "one\n  two\n\nthree\nfour";
        // Selection from inside "one" to inside "three".
        let (e, sel) = indent(t, 1, 14, 4);
        let out = apply(t, &e);
        assert_eq!(out, "    one\n      two\n\n    three\nfour");
        assert_eq!(&out[sel.clone()], "ne\n      two\n\n    thr");
        let (e, sel2) = outdent(&out, sel.start, sel.end, 4);
        let back = apply(&out, &e);
        assert_eq!(back, t);
        assert_eq!(sel2, 1..14);
        // A selection ending at a line start leaves that line alone.
        let (e, _) = indent(t, 0, 4, 0);
        assert_eq!(apply(t, &e), "\tone\n  two\n\nthree\nfour");
        // Outdent removes a tab, or up to `width` spaces.
        let (e, _) = outdent("\t\tx\n   y", 0, 7, 2);
        assert_eq!(apply("\t\tx\n   y", &e), "\tx\n y");
    }

    #[test]
    fn caret_helpers() {
        assert_eq!(soft_tab("ab", 2, 4), "  ");
        assert_eq!(soft_tab("abcd", 4, 4), "    ");
        assert_eq!(soft_tab("é", 2, 4), "   ");
        assert_eq!(soft_tab("x", 1, 0), "\t");
        assert_eq!(auto_indent("  \tfoo bar", 7), "  \t");
        assert_eq!(auto_indent("x\n    y", 4), "  ");
        assert_eq!(smart_home("x\n   abc", 8), 5);
        assert_eq!(smart_home("x\n   abc", 5), 2);
        assert_eq!(smart_home("x\n   abc", 3), 5);
        assert!(is_multiline("a\nb", &(0..3)));
        assert!(!is_multiline("a\nb", &(0..2)));
        assert_eq!(map_pos(5, &[(2..2, 3), (4..6, 0)], false), 7);
        assert_eq!(map_pos(2, &[(2..2, 3)], false), 2);
        assert_eq!(map_pos(2, &[(2..2, 3)], true), 5);
    }
}
