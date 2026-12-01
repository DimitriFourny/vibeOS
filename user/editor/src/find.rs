//! Searching: every non-overlapping match of a needle, with or without case, and stepping
//! through them from the caret.

use alloc::vec::Vec;
use core::ops::Range;

/// Most matches collected (the count shows "10000+" beyond).
pub const MAX_MATCHES: usize = 10_000;

/// All non-overlapping matches of `needle` in `hay`, in order, at most `limit`. Case-
/// insensitive matching folds ASCII fast and other characters with `char::to_lowercase`.
pub fn find_all(hay: &str, needle: &str, match_case: bool, limit: usize) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    if needle.is_empty() {
        return out;
    }
    if match_case {
        for (i, m) in hay.match_indices(needle) {
            if out.len() == limit {
                break;
            }
            out.push(i..i + m.len());
        }
    } else if needle.is_ascii() {
        let h = hay.as_bytes();
        let n = needle.as_bytes();
        let (lo, up) = (n[0].to_ascii_lowercase(), n[0].to_ascii_uppercase());
        let mut i = 0;
        while i + n.len() <= h.len() && out.len() < limit {
            // Skip to the next possible first byte.
            match h[i..=h.len() - n.len()]
                .iter()
                .position(|&c| c == lo || c == up)
            {
                Some(k) => i += k,
                None => break,
            }
            if h[i..i + n.len()].eq_ignore_ascii_case(n) {
                out.push(i..i + n.len());
                i += n.len();
            } else {
                i += 1;
            }
        }
    } else {
        let mut i = 0;
        while i < hay.len() && out.len() < limit {
            match match_folded(&hay[i..], needle) {
                Some(len) => {
                    out.push(i..i + len);
                    i += len.max(1);
                }
                None => i += hay[i..].chars().next().map_or(1, char::len_utf8),
            }
        }
    }
    out
}

/// Length in bytes of the prefix of `s` that equals `needle` ignoring case.
fn match_folded(s: &str, needle: &str) -> Option<usize> {
    let mut it = s.char_indices();
    for n in needle.chars() {
        let (_, c) = it.next()?;
        if c != n && !c.to_lowercase().eq(n.to_lowercase()) {
            return None;
        }
    }
    Some(it.next().map_or(s.len(), |(i, _)| i))
}

/// The match to go to from a selection `sel`: forward, the first starting at or after its
/// end (`sel` itself excluded when it is a match); backward, the last ending at or before
/// its start. Wraps around; the flag tells whether it did.
pub fn step(matches: &[Range<usize>], sel: Range<usize>, forward: bool) -> Option<(usize, bool)> {
    if matches.is_empty() {
        return None;
    }
    if forward {
        let k = matches.partition_point(|m| {
            m.start < sel.end || (m.start == sel.start && *m == sel && !sel.is_empty())
        });
        if k < matches.len() {
            Some((k, false))
        } else {
            Some((0, true))
        }
    } else {
        let k = matches.partition_point(|m| {
            m.end <= sel.start && !(m.start == sel.start && sel.is_empty() && m.is_empty())
        });
        if k > 0 {
            Some((k - 1, false))
        } else {
            Some((matches.len() - 1, true))
        }
    }
}

/// The match at or after `pos` (wrapping), for "current match" after a new search.
pub fn nearest(matches: &[Range<usize>], pos: usize) -> Option<usize> {
    if matches.is_empty() {
        return None;
    }
    let k = matches.partition_point(|m| m.start < pos);
    Some(if k < matches.len() { k } else { 0 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn finds() {
        let h = "Foo foo FOO fööbar FÖÖ";
        assert_eq!(find_all(h, "foo", true, 100), vec![4..7]);
        assert_eq!(find_all(h, "foo", false, 100), vec![0..3, 4..7, 8..11]);
        assert_eq!(find_all(h, "föö", false, 100), vec![12..17, 21..26]);
        assert_eq!(find_all("aaaa", "aa", true, 100), vec![0..2, 2..4]);
        assert_eq!(find_all("aaaa", "AA", false, 100), vec![0..2, 2..4]);
        assert_eq!(find_all("aaaa", "a", false, 3).len(), 3);
        assert!(find_all("abc", "", false, 10).is_empty());
        assert_eq!(find_all("éa", "A", false, 10), vec![2..3]);
    }

    #[test]
    fn stepping() {
        let m = vec![2..4, 10..12, 20..22];
        assert_eq!(step(&m, 0..0, true), Some((0, false)));
        assert_eq!(step(&m, 2..4, true), Some((1, false)));
        assert_eq!(step(&m, 21..21, true), Some((0, true)));
        assert_eq!(step(&m, 10..12, false), Some((0, false)));
        assert_eq!(step(&m, 2..4, false), Some((2, true)));
        assert_eq!(step(&m, 15..15, false), Some((1, false)));
        assert_eq!(nearest(&m, 5), Some(1));
        assert_eq!(nearest(&m, 25), Some(0));
        assert_eq!(step(&[], 0..0, true), None);
    }

    #[test]
    fn matches_agree_with_naive_search() {
        let mut s = 5u64;
        let alpha = ['a', 'B', 'é', 'É', ' ', '\n'];
        for _ in 0..500 {
            let mut h = alloc::string::String::new();
            for _ in 0..40 {
                s = s
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                h.push(alpha[(s >> 33) as usize % alpha.len()]);
            }
            for needle in ["a", "ab", "AB", "é", "éa", "a b"] {
                let got = find_all(&h, needle, false, 1000);
                // Naive: lowercase char by char (all these chars fold to one char).
                let low: alloc::string::String = h.chars().flat_map(char::to_lowercase).collect();
                let nl: alloc::string::String =
                    needle.chars().flat_map(char::to_lowercase).collect();
                let want: Vec<usize> = low.match_indices(nl.as_str()).map(|(i, _)| i).collect();
                assert_eq!(
                    got.iter().map(|r| r.start).collect::<Vec<_>>(),
                    want,
                    "{h:?} / {needle:?}"
                );
            }
        }
    }
}
