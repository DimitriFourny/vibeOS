//! The atomic-save plan and the texts shown about the document.
//!
//! **Atomic save** (performed by the app with `vibe_rt::fs`): write the encoded text to a
//! temporary file *in the same directory* ([`temp_path`]), `sync_all` it, then `rename` it
//! over the target (atomic on vibe-fs: after a crash the disk shows the old file or the new
//! one, never a mix), then `fs::sync` so the rename is durable. On any error the temporary
//! file is removed and the target is untouched.

use alloc::format;
use alloc::string::String;

/// Longest file name kept in a temporary name (leaves room for the prefix and suffix within
/// the 255-byte name limit).
const TEMP_NAME_MAX: usize = 200;

/// The temporary file for saving `target` (attempt `n` picks another name if one exists):
/// `/dir/.name.~save-n`, hidden from listings and in the same filesystem as the target.
pub fn temp_path(target: &str, n: u32) -> String {
    let (dir, name) = match target.rfind('/') {
        Some(i) => (&target[..i], &target[i + 1..]),
        None => ("", target),
    };
    let mut cut = name.len().min(TEMP_NAME_MAX);
    while !name.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{dir}/.{}.~save-{n}", &name[..cut])
}

/// True for the editor's own temporary files (left behind only by a crash mid-save).
pub fn is_temp_name(name: &str) -> bool {
    name.starts_with('.')
        && name
            .rsplit_once(".~save-")
            .is_some_and(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The window title: "• name — Editor" when modified.
pub fn title(name: &str, modified: bool, read_only: bool) -> String {
    format!(
        "{}{}{} — Editor",
        if modified { "• " } else { "" },
        name,
        if read_only { " (read-only)" } else { "" }
    )
}

/// The name shown for a document.
pub fn display_name(path: Option<&str>) -> &str {
    match path {
        Some(p) => p.rsplit('/').next().filter(|n| !n.is_empty()).unwrap_or(p),
        None => "Untitled",
    }
}

/// "1,234,567" style thousands separators.
pub fn group(n: usize) -> String {
    let s = format!("{n}");
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    #[test]
    fn temp_names() {
        assert_eq!(
            temp_path("/data/home/notes.txt", 0),
            "/data/home/.notes.txt.~save-0"
        );
        assert_eq!(temp_path("/x", 3), "/.x.~save-3");
        let long = "é".repeat(200);
        let t = temp_path(&("/data/".to_string() + &long), 1);
        let name = t.rsplit('/').next().unwrap();
        assert!(name.len() <= 255, "{}", name.len());
        assert!(is_temp_name(name));
        assert!(
            is_temp_name(".a.~save-12")
                && !is_temp_name("a.~save-1")
                && !is_temp_name(".a.~save-")
                && !is_temp_name(".a.txt")
        );
    }

    #[test]
    fn texts() {
        assert_eq!(title("a.txt", true, false), "• a.txt — Editor");
        assert_eq!(
            title("Untitled", false, true),
            "Untitled (read-only) — Editor"
        );
        assert_eq!(display_name(Some("/data/x/y.md")), "y.md");
        assert_eq!(display_name(None), "Untitled");
        assert_eq!(group(1234567), "1,234,567");
        assert_eq!(group(12), "12");
        assert_eq!(group(1000), "1,000");
    }
}
