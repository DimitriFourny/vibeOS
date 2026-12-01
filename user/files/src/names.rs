//! File names: natural ordering, validation and collision-free variants.

use alloc::format;
use alloc::string::String;
use core::cmp::Ordering;

/// Longest name the filesystem accepts, in bytes.
pub const NAME_MAX: usize = 255;

fn lower(c: char) -> char {
    if c.is_ascii() {
        c.to_ascii_lowercase()
    } else {
        c.to_lowercase().next().unwrap_or(c)
    }
}

/// "Natural" order as people expect it in a file list: case-insensitive, and runs of digits
/// compare by value (`file2` < `file10`). Names that compare equal that way are ordered by
/// their bytes, so the order is total and stable.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    while i < ab.len() && j < bb.len() {
        if ab[i].is_ascii_digit() && bb[j].is_ascii_digit() {
            let (si, sj) = (i, j);
            while i < ab.len() && ab[i].is_ascii_digit() {
                i += 1;
            }
            while j < bb.len() && bb[j].is_ascii_digit() {
                j += 1;
            }
            let x = trim_zeros(&ab[si..i]);
            let y = trim_zeros(&bb[sj..j]);
            let o = x.len().cmp(&y.len()).then_with(|| x.cmp(y));
            if o != Ordering::Equal {
                return o;
            }
            continue;
        }
        if ab[i].is_ascii() && bb[j].is_ascii() {
            let o = ab[i].to_ascii_lowercase().cmp(&bb[j].to_ascii_lowercase());
            if o != Ordering::Equal {
                return o;
            }
            i += 1;
            j += 1;
            continue;
        }
        // Non-ASCII: compare one char each (both indices are on char boundaries here).
        let ca = a[i..].chars().next().unwrap_or('\0');
        let cb = b[j..].chars().next().unwrap_or('\0');
        let o = lower(ca).cmp(&lower(cb));
        if o != Ordering::Equal {
            return o;
        }
        i += ca.len_utf8();
        j += cb.len_utf8();
    }
    (ab.len() - i).cmp(&(bb.len() - j)).then_with(|| a.cmp(b))
}

fn trim_zeros(d: &[u8]) -> &[u8] {
    let k = d.iter().position(|&c| c != b'0').unwrap_or(d.len());
    &d[k..]
}

/// Case-insensitive substring test; `needle` must already be lower-case.
pub fn contains_ci(hay: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let mut starts = hay.char_indices();
    loop {
        let rest = match starts.next() {
            Some((k, _)) => &hay[k..],
            None => return false,
        };
        let mut h = rest.chars().map(lower);
        if needle.chars().all(|n| h.next() == Some(n)) {
            return true;
        }
    }
}

/// True if `name` starts with `prefix` ignoring case (`prefix` lower-case).
pub fn starts_with_ci(name: &str, prefix: &str) -> bool {
    let mut h = name.chars().map(lower);
    prefix.chars().all(|p| h.next() == Some(p))
}

/// Splits `report.txt` into (`report`, `txt`). Dot-files (`.profile`) and names ending in a
/// dot have no extension.
pub fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(k) if k > 0 && k + 1 < name.len() => (&name[..k], &name[k + 1..]),
        _ => (name, ""),
    }
}

/// Why a name typed by the user cannot be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameError {
    Empty,
    Slash,
    Dots,
    TooLong(usize),
    Control,
}

impl NameError {
    /// A short sentence for the dialog.
    pub fn message(self) -> String {
        match self {
            NameError::Empty => String::from("Enter a name."),
            NameError::Slash => String::from("Names can\u{2019}t contain \u{201c}/\u{201d}."),
            NameError::Dots => {
                String::from("\u{201c}.\u{201d} and \u{201c}..\u{201d} are reserved names.")
            }
            NameError::TooLong(n) => {
                format!("Names are limited to {NAME_MAX} bytes (this one has {n}).")
            }
            NameError::Control => String::from("Names can\u{2019}t contain control characters."),
        }
    }
}

/// Checks a name typed by the user.
pub fn validate(name: &str) -> Result<(), NameError> {
    if name.trim().is_empty() {
        return Err(NameError::Empty);
    }
    if name.contains('/') {
        return Err(NameError::Slash);
    }
    if name == "." || name == ".." {
        return Err(NameError::Dots);
    }
    if name.chars().any(char::is_control) {
        return Err(NameError::Control);
    }
    if name.len() > NAME_MAX {
        return Err(NameError::TooLong(name.len()));
    }
    Ok(())
}

/// `report (3)` -> (`report`, 3).
fn numbered(stem: &str) -> Option<(&str, u64)> {
    let inner = stem.strip_suffix(')')?;
    let open = inner.rfind(" (")?;
    let digits = &inner[open + 2..];
    if digits.is_empty() || digits.len() > 9 || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some((&inner[..open], digits.parse().ok()?))
}

/// The largest prefix of `s` of at most `max` bytes ending on a char boundary.
fn clip(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut k = max;
    while !s.is_char_boundary(k) {
        k -= 1;
    }
    &s[..k]
}

/// A variant of `name` for which `exists` is false: `name` itself if free, otherwise
/// `report (2).txt`, `report (3).txt`, ... (an existing ` (n)` suffix is continued; folders
/// keep their dots). The result never exceeds [`NAME_MAX`] bytes.
pub fn unique_name(name: &str, is_dir: bool, exists: impl Fn(&str) -> bool) -> String {
    if !exists(name) {
        return String::from(name);
    }
    let (stem, ext) = if is_dir { (name, "") } else { split_ext(name) };
    let (base, first) = match numbered(stem) {
        Some((b, n)) => (b, n + 1),
        None => (stem, 2),
    };
    let mut n = first;
    loop {
        let tail = if ext.is_empty() {
            format!(" ({n})")
        } else {
            format!(" ({n}).{ext}")
        };
        let room = NAME_MAX.saturating_sub(tail.len());
        let cand = format!("{}{}", clip(base, room), tail);
        if !exists(&cand) {
            return cand;
        }
        n += 1;
    }
}

/// The byte range of the part of `name` a rename field should preselect: the stem of a
/// file (`report` of `report.txt`), all of a folder's name.
pub fn stem_range(name: &str, is_dir: bool) -> core::ops::Range<usize> {
    if is_dir {
        return 0..name.len();
    }
    0..split_ext(name).0.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    #[test]
    fn natural_order() {
        let mut v = vec![
            "file10.txt",
            "File2.txt",
            "file1.txt",
            "alpha",
            "Beta",
            "file02.txt",
            "\u{e9}t\u{e9}",
            "zoo",
        ];
        v.sort_by(|a, b| natural_cmp(a, b));
        // `file02` and `File2` are equal by value and case; their bytes decide.
        assert_eq!(
            v,
            [
                "alpha",
                "Beta",
                "file1.txt",
                "File2.txt",
                "file02.txt",
                "file10.txt",
                "zoo",
                "\u{e9}t\u{e9}"
            ]
        );
        assert_eq!(natural_cmp("a", "A"), "a".cmp("A"));
        assert_eq!(natural_cmp("x", "x"), Ordering::Equal);
        assert_eq!(natural_cmp("x9", "x10"), Ordering::Less);
        assert_eq!(natural_cmp("x", "x1"), Ordering::Less);
        assert_eq!(
            natural_cmp("99999999999999999999999", "100000000000000000000000"),
            Ordering::Less
        );
    }

    #[test]
    fn matching() {
        assert!(contains_ci("Report-2026.TXT", "2026.t"));
        assert!(contains_ci("\u{c9}t\u{c9}", "\u{e9}t"));
        assert!(!contains_ci("abc", "abd"));
        assert!(contains_ci("abc", ""));
        assert!(starts_with_ci("Documents", "doc"));
        assert!(!starts_with_ci("Do", "doc"));
    }

    #[test]
    fn validation() {
        assert_eq!(validate("  "), Err(NameError::Empty));
        assert_eq!(validate("a/b"), Err(NameError::Slash));
        assert_eq!(validate(".."), Err(NameError::Dots));
        assert_eq!(validate("a\nb"), Err(NameError::Control));
        let long = "x".repeat(256);
        assert_eq!(validate(&long), Err(NameError::TooLong(256)));
        assert!(validate(&"x".repeat(255)).is_ok());
        assert!(validate("\u{1f600} smile.txt").is_ok());
        assert!(NameError::TooLong(300).message().contains("300"));
    }

    #[test]
    fn extensions() {
        assert_eq!(split_ext("report.txt"), ("report", "txt"));
        assert_eq!(split_ext("a.tar.gz"), ("a.tar", "gz"));
        assert_eq!(split_ext(".profile"), (".profile", ""));
        assert_eq!(split_ext("trailing."), ("trailing.", ""));
        assert_eq!(stem_range("report.txt", false), 0..6);
        assert_eq!(stem_range("v1.2", true), 0..4);
    }

    #[test]
    fn collisions() {
        let taken: Vec<&str> = vec![
            "report.txt",
            "report (2).txt",
            "Folder",
            "Folder (2)",
            "x (9)",
        ];
        let ex = |n: &str| taken.contains(&n);
        assert_eq!(unique_name("new.txt", false, ex), "new.txt");
        assert_eq!(unique_name("report.txt", false, ex), "report (3).txt");
        assert_eq!(unique_name("report (2).txt", false, ex), "report (3).txt");
        assert_eq!(unique_name("Folder", true, ex), "Folder (3)");
        assert_eq!(unique_name("x (9)", true, ex), "x (10)");
        assert_eq!(unique_name("v1.2", true, |n| n == "v1.2"), "v1.2 (2)");
        assert_eq!(
            unique_name(".profile", false, |n| n == ".profile"),
            ".profile (2)"
        );
        // A 255-byte name still fits after numbering, cut on a char boundary.
        let long = format!("{}.txt", "\u{e9}".repeat(125));
        assert_eq!(long.len(), 254);
        let u = unique_name(&long, false, |n| n == long);
        assert!(u.len() <= NAME_MAX && u.ends_with(" (2).txt"), "{u}");
        assert!(validate(&u).is_ok());
    }
}
