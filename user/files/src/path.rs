//! Absolute, `/`-separated path helpers (the same rules as `vibe_rt::fs::path`, kept here so
//! the pure modules stay host-testable).

use alloc::string::String;

/// `dir` + `/` + `name` (no doubled slash).
pub fn join(dir: &str, name: &str) -> String {
    let mut s = String::with_capacity(dir.len() + name.len() + 1);
    s.push_str(dir.trim_end_matches('/'));
    s.push('/');
    s.push_str(name.trim_start_matches('/'));
    s
}

/// The parent directory (`None` for `/`).
pub fn parent(path: &str) -> Option<&str> {
    let t = path.trim_end_matches('/');
    if t.is_empty() {
        return None;
    }
    match t.rfind('/') {
        Some(0) => Some("/"),
        Some(i) => Some(&t[..i]),
        None => None,
    }
}

/// The last component (`""` for `/`).
pub fn file_name(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or("")
}

/// True if `path` is `dir` itself or anything below it.
pub fn is_within(path: &str, dir: &str) -> bool {
    let d = dir.trim_end_matches('/');
    if d.is_empty() {
        return true;
    }
    path == d || (path.starts_with(d) && path.as_bytes().get(d.len()) == Some(&b'/'))
}

/// Normalises `input` against the directory `cwd`: `~` is `home`, relative paths are
/// resolved, `.`/`..` and doubled slashes removed.
pub fn resolve(cwd: &str, home: &str, input: &str) -> String {
    let input = input.trim();
    let (base, rel) = if input == "~" || input.starts_with("~/") {
        (home, &input[1..])
    } else if input.starts_with('/') {
        ("/", input)
    } else {
        (cwd, input)
    };
    let mut parts: alloc::vec::Vec<&str> = alloc::vec::Vec::new();
    for c in base.split('/').chain(rel.split('/')) {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            c => parts.push(c),
        }
    }
    let mut s = String::new();
    for p in &parts {
        s.push('/');
        s.push_str(p);
    }
    if s.is_empty() {
        s.push('/');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        assert_eq!(join("/", "bin"), "/bin");
        assert_eq!(join("/data/", "/x"), "/data/x");
        assert_eq!(parent("/data/home"), Some("/data"));
        assert_eq!(parent("/data"), Some("/"));
        assert_eq!(parent("/"), None);
        assert_eq!(file_name("/data/home/"), "home");
        assert_eq!(file_name("/"), "");
        assert!(is_within("/data/a/b", "/data/a"));
        assert!(is_within("/data/a", "/data/a"));
        assert!(!is_within("/data/ab", "/data/a"));
        assert!(is_within("/anything", "/"));
    }

    #[test]
    fn resolving() {
        assert_eq!(
            resolve("/data/home", "/data/home", "Documents"),
            "/data/home/Documents"
        );
        assert_eq!(resolve("/data/home", "/data/home", ".."), "/data");
        assert_eq!(
            resolve("/x", "/data/home", "~/Pictures/"),
            "/data/home/Pictures"
        );
        assert_eq!(resolve("/x", "/data/home", "~"), "/data/home");
        assert_eq!(resolve("/x", "/h", "  //bin//./ "), "/bin");
        assert_eq!(resolve("/x", "/h", "/../.."), "/");
    }
}
