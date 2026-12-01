//! The pure halves of the file and command tools: exact-string editing, line windows for
//! reading, bounded search matches, output truncation. The program does the I/O.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditError {
    EmptyOld,
    NotFound,
    /// The text occurs this many times: the edit would be ambiguous.
    NotUnique(usize),
}

impl core::fmt::Display for EditError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            EditError::EmptyOld => f.write_str("old_text is empty"),
            EditError::NotFound => f.write_str(
                "old_text was not found in the file (it must match exactly, whitespace included)",
            ),
            EditError::NotUnique(n) => write!(
                f,
                "old_text occurs {n} times; include more surrounding text so it matches once"
            ),
        }
    }
}

/// Occurrences of `pat` in `s`, overlapping ones included (`aa` is twice in `aaa`: an edit
/// there would be ambiguous).
pub fn count_overlapping(s: &str, pat: &str) -> usize {
    if pat.is_empty() {
        return 0;
    }
    let mut n = 0;
    let mut from = 0;
    while let Some(i) = s[from..].find(pat) {
        n += 1;
        // Next start: one character after this match's start.
        let at = from + i;
        from = at + s[at..].chars().next().map_or(1, char::len_utf8);
        if from > s.len() {
            break;
        }
    }
    n
}

/// Replaces the single occurrence of `old` by `new`.
pub fn replace_unique(text: &str, old: &str, new: &str) -> Result<String, EditError> {
    if old.is_empty() {
        return Err(EditError::EmptyOld);
    }
    match count_overlapping(text, old) {
        0 => Err(EditError::NotFound),
        1 => {
            let i = text.find(old).unwrap_or(0);
            let mut out = String::with_capacity(text.len() + new.len());
            out.push_str(&text[..i]);
            out.push_str(new);
            out.push_str(&text[i + old.len()..]);
            Ok(out)
        }
        n => Err(EditError::NotUnique(n)),
    }
}

/// Lines `offset..offset+limit` (1-based) of `text`, at most `max_bytes`, with a note saying
/// what was left out and how to get it.
pub fn line_window(text: &str, offset: usize, limit: usize, max_bytes: usize) -> String {
    let offset = offset.max(1);
    let total = text.lines().count();
    let mut out = String::new();
    let mut last = offset - 1;
    let mut cut = false;
    for (i, l) in text.lines().enumerate().skip(offset - 1).take(limit) {
        if out.len() + l.len() + 1 > max_bytes {
            if last < offset {
                // One huge line: show its start.
                out.push_str(prefix(l, max_bytes));
                out.push('\n');
                last = i + 1;
                cut = true;
            }
            break;
        }
        out.push_str(l);
        out.push('\n');
        last = i + 1;
    }
    if total == 0 {
        return String::from("(empty file)");
    }
    if offset > total {
        return format!("(the file has {total} lines; offset {offset} is past the end)");
    }
    if cut {
        out.push_str(&format!(
            "[line {last} is longer than {max_bytes} bytes and was cut]\n"
        ));
    }
    if last < total || offset > 1 {
        out.push_str(&format!("[lines {offset}-{last} of {total}"));
        if last < total {
            out.push_str(&format!("; continue with offset={}", last + 1));
        }
        out.push_str("]\n");
    }
    out
}

/// The longest prefix of `s` of at most `max` bytes ending on a character boundary.
pub fn prefix(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut i = max;
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    &s[..i]
}

/// Bytes of `b` as text: lossy UTF-8, at most `max` bytes kept from the start and the end
/// with a note in between saying how much was left out.
pub fn truncate_middle(b: &[u8], max: usize) -> String {
    let s = String::from_utf8_lossy(b);
    if s.len() <= max {
        return s.into_owned();
    }
    let head_len = max * 2 / 3;
    let head = prefix(&s, head_len);
    let mut tail_start = s.len() - (max - head.len());
    while !s.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    format!(
        "{head}\n[... {} bytes omitted ...]\n{}",
        tail_start - head.len(),
        &s[tail_start..]
    )
}

/// Does the content look binary (a NUL byte in its first 8 KiB, or not UTF-8)?
pub fn is_binary(b: &[u8]) -> bool {
    b[..b.len().min(8192)].contains(&0) || core::str::from_utf8(b).is_err()
}

/// Matching lines of `text` (`(line number, line)`), at most `max`, each line cut to
/// `width` bytes.
pub fn matching_lines<'a>(
    text: &'a str,
    pattern: &str,
    max: usize,
    width: usize,
) -> Vec<(usize, &'a str)> {
    text.lines()
        .enumerate()
        .filter(|(_, l)| l.contains(pattern))
        .take(max)
        .map(|(i, l)| (i + 1, prefix(l, width)))
        .collect()
}
