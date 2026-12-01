//! Confinement of file paths to the workspace root.
//!
//! Today the program checks paths: [`resolve`] normalises a path the model gave (relative to
//! the root, or absolute) and refuses one that ends outside the root. The file tools reach
//! the filesystem only through such resolved paths (one small type in the program,
//! `Workspace`), so the check can later be replaced by a kernel directory handle opened on
//! the root (capability-style `open_at`) without touching the tools.

use alloc::string::String;
use alloc::vec::Vec;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathError {
    /// After normalisation the path is outside the workspace.
    Escapes,
    /// Empty, or a NUL byte.
    Invalid,
}

impl core::fmt::Display for PathError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            PathError::Escapes => "path is outside the workspace",
            PathError::Invalid => "invalid path",
        })
    }
}

/// A normalised absolute path (`/`, `/a/b`): no `.`, `..`, empty or trailing components.
/// `..` at the top stays at `/` (as the kernel resolves it).
pub fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for c in path.split('/') {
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

/// `path` (relative to `root`, or absolute) as an absolute path inside `root`.
///
/// A relative path may not climb above the root at any point (`a/../../x` is refused even
/// if it would come back), so `..` never reaches outside, whatever the path names.
pub fn resolve(root: &str, path: &str) -> Result<String, PathError> {
    if path.contains('\0') {
        return Err(PathError::Invalid);
    }
    let root = normalize(root);
    let path = path.trim();
    let abs = if path.starts_with('/') {
        normalize(path)
    } else {
        let mut depth: i64 = 0;
        for c in path.split('/') {
            match c {
                "" | "." => {}
                ".." => {
                    depth -= 1;
                    if depth < 0 {
                        return Err(PathError::Escapes);
                    }
                }
                _ => depth += 1,
            }
        }
        let mut j = root.clone();
        j.push('/');
        j.push_str(path);
        normalize(&j)
    };
    if inside(&root, &abs) {
        Ok(abs)
    } else {
        Err(PathError::Escapes)
    }
}

/// `abs` is `root` or below it.
pub fn inside(root: &str, abs: &str) -> bool {
    root == "/"
        || abs == root
        || (abs.starts_with(root) && abs.as_bytes().get(root.len()) == Some(&b'/'))
}

/// `abs` shown relative to `root` (`.` for the root itself).
pub fn display<'a>(root: &str, abs: &'a str) -> &'a str {
    if abs == root || !inside(root, abs) {
        return if abs == root { "." } else { abs };
    }
    if root == "/" {
        return &abs[1..];
    }
    &abs[root.len() + 1..]
}
