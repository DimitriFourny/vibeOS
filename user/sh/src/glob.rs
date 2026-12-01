//! Filename patterns: `*` (any run of characters), `?` (one character), `\c` (`c` itself).
//! No `[...]` classes, no `**`. A pattern component never matches across `/`, and a leading
//! `.` must be matched literally (`*` does not list hidden files).
//!
//! Pure: the directory listing is a callback, so it is tested on the host.

use alloc::string::String;
use alloc::vec::Vec;

/// Lists an absolute directory: `(name, is_dir)` of each entry, `None` if unreadable.
pub type ListDir<'a> = dyn FnMut(&str) -> Option<Vec<(String, bool)>> + 'a;

/// Most names one pattern expands to (more would not fit a command line anyway).
pub const MATCHES_MAX: usize = 4096;

/// True if `name` matches `pat`, a leading `.` of `name` only matched by a literal `.`
/// (filename expansion's rule: `*` does not list hidden files).
pub fn matches(pat: &str, name: &str) -> bool {
    if name.starts_with('.') && !pat.starts_with('.') && !pat.starts_with("\\.") {
        return false;
    }
    matches_name(pat, name)
}

/// True if `name` matches `pat`, with no special case for a leading `.` (what `find -name`
/// does). Iterative, linear in practice: one backtrack point.
pub fn matches_name(pat: &str, name: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let (mut pi, mut ni) = (0, 0);
    // Where the last `*` was, and the name position it currently covers up to.
    let mut star: Option<(usize, usize)> = None;
    while ni < n.len() {
        match p.get(pi) {
            Some('*') => {
                star = Some((pi, ni));
                pi += 1;
                continue;
            }
            Some('?') => {
                pi += 1;
                ni += 1;
                continue;
            }
            Some('\\') if p.get(pi + 1) == Some(&n[ni]) => {
                pi += 2;
                ni += 1;
                continue;
            }
            Some(&c) if c != '\\' && c == n[ni] => {
                pi += 1;
                ni += 1;
                continue;
            }
            _ => {}
        }
        match star {
            Some((sp, sn)) => {
                pi = sp + 1;
                ni = sn + 1;
                star = Some((sp, sn + 1));
            }
            None => return false,
        }
    }
    while p.get(pi) == Some(&'*') {
        pi += 1;
    }
    pi == p.len()
}

/// The pattern has wildcards (unescaped `*` or `?`).
pub fn has_wildcards(pat: &str) -> bool {
    let mut esc = false;
    for c in pat.chars() {
        match (esc, c) {
            (true, _) => esc = false,
            (false, '\\') => esc = true,
            (false, '*' | '?') => return true,
            _ => {}
        }
    }
    false
}

/// The pattern with its escapes removed (the word as typed, for when nothing matches).
pub fn unescape(pat: &str) -> String {
    let mut s = String::new();
    let mut esc = false;
    for c in pat.chars() {
        if !esc && c == '\\' {
            esc = true;
            continue;
        }
        esc = false;
        s.push(c);
    }
    s
}

/// Expands `pat` (relative to the directory `cwd`, or absolute) into the matching paths,
/// sorted, written as the pattern was (relative stays relative). `list(dir)` returns the
/// entries of the absolute directory `dir` as `(name, is_dir)`, or `None` if it cannot be
/// read. An empty result means nothing matched (the caller keeps the word).
pub fn expand(
    pat: &str,
    cwd: &str,
    list: &mut ListDir,
) -> Vec<String> {
    let absolute = pat.starts_with('/');
    let comps: Vec<&str> = pat.split('/').filter(|c| !c.is_empty()).collect();
    let trailing_slash = pat.ends_with('/') && !comps.is_empty();
    // (shown prefix, absolute directory) of each partial match.
    let mut cur: Vec<(String, String)> = Vec::new();
    cur.push(if absolute {
        (String::from("/"), String::from("/"))
    } else {
        (String::new(), String::from(cwd))
    });
    let mut wild = false;
    for (k, comp) in comps.iter().enumerate() {
        let last = k + 1 == comps.len();
        let want_dir = !last || trailing_slash;
        let literal = !has_wildcards(comp);
        wild |= !literal;
        let mut next = Vec::new();
        for (shown, dir) in &cur {
            // Before the first wildcard nothing needs listing; after it, a literal name
            // must exist.
            if literal && (!wild || matches!(*comp, "." | "..")) {
                let lit = unescape(comp);
                let real = match lit.as_str() {
                    "." => dir.clone(),
                    ".." => String::from(
                        dir.rsplit_once('/')
                            .map_or("/", |(p, _)| if p.is_empty() { "/" } else { p }),
                    ),
                    _ => join(dir, &lit),
                };
                next.push((join(shown, &lit), real));
                continue;
            }
            let Some(mut ents) = list(dir) else { continue };
            ents.sort_unstable();
            let lit = literal.then(|| unescape(comp));
            for (name, is_dir) in ents {
                let hit = match &lit {
                    Some(l) => *l == name,
                    None => matches(comp, &name),
                };
                if hit && (is_dir || !want_dir) {
                    if next.len() >= MATCHES_MAX {
                        break;
                    }
                    next.push((join(shown, &name), join(dir, &name)));
                }
            }
        }
        cur = next;
        if cur.is_empty() {
            break;
        }
    }
    let mut out: Vec<String> = cur
        .into_iter()
        .map(|(mut s, _)| {
            if trailing_slash {
                s.push('/');
            }
            s
        })
        .collect();
    out.sort_unstable();
    out
}

fn join(dir: &str, name: &str) -> String {
    let mut s = String::from(dir);
    if !s.is_empty() && !s.ends_with('/') {
        s.push('/');
    }
    s.push_str(name);
    s
}
