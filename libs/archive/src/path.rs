//! Member names to safe relative paths.
//!
//! Archives come from the network, so a name is a claim, not a path: [`sanitize`] accepts only
//! names that stay below the destination. Refused: a leading `/` (absolute), any `..`
//! component, names that are empty once `.` components and repeated slashes are dropped, a NUL
//! byte, and names that are not UTF-8 (vibeOS paths are UTF-8). Backslashes are ordinary
//! characters here (vibeOS has one separator), so `..\x` is one harmless name. There are no
//! symbolic links on vibeOS, so a sanitized path cannot be redirected by an earlier entry.

use alloc::string::String;
use alloc::vec::Vec;

/// Why a name was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Absolute,
    DotDot,
    Empty,
    NotUtf8,
    Nul,
    /// Longer than [`MAX_PATH`].
    TooLong,
}

/// Longest member path extracted (vibeOS's `PATH_MAX`).
pub const MAX_PATH: usize = 4096;

impl core::fmt::Display for Refusal {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Refusal::Absolute => "absolute path",
            Refusal::DotDot => "path contains '..'",
            Refusal::Empty => "empty name",
            Refusal::NotUtf8 => "name is not UTF-8",
            Refusal::Nul => "name contains a NUL byte",
            Refusal::TooLong => "name too long",
        })
    }
}

/// The relative path `name` stands for (`a/b/c`: no leading, trailing or repeated slash, no
/// `.` component), or why it is refused.
pub fn sanitize(name: &[u8]) -> Result<String, Refusal> {
    if name.len() > MAX_PATH {
        return Err(Refusal::TooLong);
    }
    if name.contains(&0) {
        return Err(Refusal::Nul);
    }
    let s = core::str::from_utf8(name).map_err(|_| Refusal::NotUtf8)?;
    if s.starts_with('/') {
        return Err(Refusal::Absolute);
    }
    let mut out = String::with_capacity(s.len());
    for c in s.split('/') {
        match c {
            "" | "." => {}
            ".." => return Err(Refusal::DotDot),
            c => {
                if !out.is_empty() {
                    out.push('/');
                }
                out.push_str(c);
            }
        }
    }
    if out.is_empty() {
        return Err(Refusal::Empty);
    }
    Ok(out)
}

/// `path` without its first `n` components; `None` if nothing is left.
pub fn strip_components(path: &str, n: usize) -> Option<&str> {
    let mut rest = path;
    for _ in 0..n {
        rest = rest.split_once('/')?.1;
    }
    (!rest.is_empty()).then_some(rest)
}

/// A name for messages: control characters and invalid UTF-8 shown as `\xNN`, at most `max`
/// characters (then `...`), so a hostile name cannot drive the terminal.
pub fn printable(name: &[u8], max: usize) -> String {
    let mut out = String::new();
    let mut count = 0;
    for chunk in name.utf8_chunks() {
        for ch in chunk.valid().chars() {
            if count >= max {
                out.push_str("...");
                return out;
            }
            if ch.is_control() || ch == '\u{7f}' {
                push_hex(&mut out, ch as u32);
            } else {
                out.push(ch);
            }
            count += 1;
        }
        for &b in chunk.invalid() {
            if count >= max {
                out.push_str("...");
                return out;
            }
            push_hex(&mut out, b as u32);
            count += 1;
        }
    }
    out
}

fn push_hex(out: &mut String, v: u32) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    if v < 0x100 {
        out.push_str("\\x");
        out.push(HEX[(v >> 4) as usize] as char);
        out.push(HEX[(v & 15) as usize] as char);
    } else {
        out.push_str("\\u{");
        let mut digits = Vec::new();
        let mut x = v;
        while x > 0 {
            digits.push(HEX[(x & 15) as usize]);
            x >>= 4;
        }
        for &d in digits.iter().rev() {
            out.push(d as char);
        }
        out.push('}');
    }
}

/// The name to store for a file being archived: leading `/` and `../` (and `./`) removed,
/// `.`/repeated slashes dropped, `..` resolved lexically; `true` if a leading part was removed
/// (worth a notice). `None` when nothing is left.
pub fn member_name(path: &str) -> Option<(String, bool)> {
    let mut parts: Vec<&str> = Vec::new();
    let mut removed = path.starts_with('/');
    for c in path.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    removed = true;
                }
            }
            c => parts.push(c),
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some((parts.join("/"), removed))
}

/// Whether member `name` (a sanitized path) is selected by the command-line `pattern`: equal
/// to it, below it (`dir` selects `dir/a/b`), or matched by its wildcards (`*` any run of
/// characters, `/` included; `?` one character), the whole name or a leading directory part.
pub fn matches(pattern: &str, name: &str) -> bool {
    let pat = pattern.trim_end_matches('/');
    let pat = pat.strip_prefix("./").unwrap_or(pat);
    if pat.is_empty() {
        return true;
    }
    if !pat.contains(['*', '?']) {
        return name == pat || name.strip_prefix(pat).is_some_and(|r| r.starts_with('/'));
    }
    let mut p: Vec<char> = pat.chars().collect();
    let n: Vec<char> = name.chars().collect();
    if glob(&p, &n) {
        return true;
    }
    // A leading directory part: `*` matches `/` too, so this is "some prefix ending before a
    // slash matches", in one pass.
    p.extend_from_slice(&['/', '*']);
    glob(&p, &n)
}

/// `*`/`?` matching, linear backtracking on the last star.
fn glob(p: &[char], n: &[char]) -> bool {
    let (mut pi, mut ni) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ni));
            pi += 1;
        } else if let Some((sp, sn)) = star {
            pi = sp + 1;
            ni = sn + 1;
            star = Some((sp, sn + 1));
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_rules() {
        assert_eq!(sanitize(b"a/b/c").unwrap(), "a/b/c");
        assert_eq!(sanitize(b"./a//b/./c/").unwrap(), "a/b/c");
        assert_eq!(sanitize(b"dir/").unwrap(), "dir");
        assert_eq!(sanitize(b"..\\x").unwrap(), "..\\x");
        assert_eq!(sanitize(b"a..b/..c/c..").unwrap(), "a..b/..c/c..");
        assert_eq!(sanitize(b"/etc/passwd"), Err(Refusal::Absolute));
        assert_eq!(sanitize(b"//x"), Err(Refusal::Absolute));
        assert_eq!(sanitize(b"../x"), Err(Refusal::DotDot));
        assert_eq!(sanitize(b"a/../../x"), Err(Refusal::DotDot));
        assert_eq!(sanitize(b"a/.."), Err(Refusal::DotDot));
        assert_eq!(sanitize(b"a/b/.."), Err(Refusal::DotDot));
        assert_eq!(sanitize(b".."), Err(Refusal::DotDot));
        assert_eq!(sanitize(b""), Err(Refusal::Empty));
        assert_eq!(sanitize(b"./"), Err(Refusal::Empty));
        assert_eq!(sanitize(b"."), Err(Refusal::Empty));
        assert_eq!(sanitize(b"a\0b"), Err(Refusal::Nul));
        assert_eq!(sanitize(b"caf\xe9"), Err(Refusal::NotUtf8));
        assert_eq!(sanitize("café/ü".as_bytes()).unwrap(), "café/ü");
        assert_eq!(sanitize(&[b'a'; MAX_PATH + 1]), Err(Refusal::TooLong));
        assert!(sanitize(&[b'a'; MAX_PATH]).is_ok());
    }

    #[test]
    fn strip() {
        assert_eq!(strip_components("a/b/c", 0), Some("a/b/c"));
        assert_eq!(strip_components("a/b/c", 1), Some("b/c"));
        assert_eq!(strip_components("a/b/c", 2), Some("c"));
        assert_eq!(strip_components("a/b/c", 3), None);
        assert_eq!(strip_components("a", 1), None);
    }

    #[test]
    fn printable_names() {
        assert_eq!(printable(b"plain.txt", 100), "plain.txt");
        assert_eq!(printable(b"\x1b[2Jx", 100), "\\x1b[2Jx");
        assert_eq!(printable(b"a\nb", 100), "a\\x0ab");
        assert_eq!(printable(b"caf\xe9", 100), "caf\\xe9");
        assert_eq!(printable("\u{9b}x".as_bytes(), 100), "\\x9bx");
        assert_eq!(printable(b"abcdef", 3), "abc...");
    }

    #[test]
    fn patterns() {
        assert!(matches("a", "a"));
        assert!(matches("a", "a/b/c"));
        assert!(matches("a/", "a/b"));
        assert!(matches("./a", "a/b"));
        assert!(!matches("a", "ab"));
        assert!(!matches("a/b", "a"));
        assert!(matches("*.txt", "x.txt"));
        assert!(matches("*.txt", "d/x.txt"));
        assert!(!matches("*.txt", "x.txt2"));
        assert!(matches("d?r", "dir/x"));
        assert!(matches("d*", "dir/x/y"));
        assert!(matches("a*b*c", "aXbYbZc"));
        assert!(!matches("a*b*c", "aXbYbZ"));
        assert!(matches("*", "anything/at/all"));
        assert!(matches("", "x"));
        assert!(matches("é?", "éü"));
        let long = "a".repeat(5000);
        assert!(!matches(&("*".repeat(50) + "b"), &long));
    }

    #[test]
    fn member_names() {
        assert_eq!(member_name("a/b"), Some(("a/b".into(), false)));
        assert_eq!(member_name("/data/x"), Some(("data/x".into(), true)));
        assert_eq!(member_name("../../x/y"), Some(("x/y".into(), true)));
        assert_eq!(member_name("./a/../b/"), Some(("b".into(), false)));
        assert_eq!(member_name("/"), None);
        assert_eq!(member_name("."), None);
    }
}
