//! The pure half of `read [-r] NAME...`: how a line becomes values.
//!
//! * Without `-r`, `\` takes the next character literally (it is then never a separator) and
//!   a `\` ending the line joins the next line ([`continues`]).
//! * Separators are the characters of `IFS` when that variable is set, else space, tab and
//!   newline. Blanks (space, tab, newline) among them are trimmed at both ends and a run of
//!   them separates once; any other separator character separates each time it appears
//!   (`IFS=: read a b c` on `x::y` gives `x`, empty, `y`). `IFS=` (empty): no splitting at all.
//! * Each name but the last takes one field; the last takes the rest of the line (blanks at
//!   its end removed). Missing fields are empty.
//!
//! `IFS` is used by `read` only: the shell never splits expansions on it.

use alloc::string::String;
use alloc::vec::Vec;

/// A line (without its newline) ends with an unescaped `\`: without `-r` it continues on the
/// next line.
pub fn continues(line: &str) -> bool {
    line.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1
}

/// Splits `line` into `n` values (`n >= 1`).
pub fn fields(line: &str, n: usize, raw: bool, ifs: Option<&str>) -> Vec<String> {
    // (character, escaped)
    let mut cs: Vec<(char, bool)> = Vec::with_capacity(line.len());
    let mut it = line.chars();
    while let Some(c) = it.next() {
        if c == '\\' && !raw {
            if let Some(d) = it.next() {
                cs.push((d, true));
            }
        } else {
            cs.push((c, false));
        }
    }
    let ifs = ifs.unwrap_or(" \t\n");
    let is_sep = |&(c, esc): &(char, bool)| !esc && ifs.contains(c);
    let is_blank =
        |&(c, esc): &(char, bool)| !esc && ifs.contains(c) && matches!(c, ' ' | '\t' | '\n');
    let text = |s: &[(char, bool)]| s.iter().map(|p| p.0).collect::<String>();
    let mut out = Vec::with_capacity(n);
    let (mut a, mut b) = (0, cs.len());
    while a < b && is_blank(&cs[a]) {
        a += 1;
    }
    while b > a && is_blank(&cs[b - 1]) {
        b -= 1;
    }
    let s = &cs[a..b];
    let mut i = 0;
    while out.len() + 1 < n {
        if i >= s.len() {
            break;
        }
        let start = i;
        while i < s.len() && !is_sep(&s[i]) {
            i += 1;
        }
        out.push(text(&s[start..i]));
        // One separator: blanks around at most one other separator character.
        while i < s.len() && is_blank(&s[i]) {
            i += 1;
        }
        if i < s.len() && is_sep(&s[i]) && !is_blank(&s[i]) {
            i += 1;
            while i < s.len() && is_blank(&s[i]) {
                i += 1;
            }
        }
    }
    if out.len() < n {
        out.push(text(&s[i.min(s.len())..]));
    }
    while out.len() < n {
        out.push(String::new());
    }
    out
}
