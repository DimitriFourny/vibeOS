//! Planning a paste (copy or move of top-level items into a folder) before any byte moves:
//! name collisions are found and resolved here, impossible requests are refused here.

use alloc::string::String;
use alloc::vec::Vec;

use crate::names::unique_name;
use crate::path::{file_name, is_within, join, parent};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Copy,
    Move,
}

/// A top-level item to paste.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub path: String,
    pub is_dir: bool,
}

/// One planned top-level copy or move.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub src: String,
    pub dst: String,
    pub is_dir: bool,
    /// `dst` exists and the user chose to replace it (remove it first).
    pub replace: bool,
    /// `dst` exists: the user must choose (see [`resolve`]).
    pub conflict: bool,
}

/// A paste that cannot be done at all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanError {
    /// Copying or moving a folder into itself or one of its subfolders (the folder name).
    IntoItself(String),
}

/// What to do with a conflicting step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    Replace,
    KeepBoth,
    Skip,
}

/// Plans pasting `sources` into the folder `dest`. `exists(path)` tells whether a path is
/// taken. Copying into the same folder duplicates (`name (2)`), moving there does nothing;
/// other collisions are marked `conflict` for the user to [`resolve`].
pub fn plan(
    sources: &[Source],
    dest: &str,
    mode: Mode,
    exists: impl Fn(&str) -> bool,
) -> Result<Vec<Step>, PlanError> {
    let mut steps: Vec<Step> = Vec::with_capacity(sources.len());
    for s in sources {
        let name = file_name(&s.path);
        if s.is_dir && is_within(dest, &s.path) {
            return Err(PlanError::IntoItself(String::from(name)));
        }
        if parent(&s.path).unwrap_or("/") == normalise(dest) {
            if mode == Mode::Move {
                continue;
            }
            let taken = |n: &str| {
                let p = join(dest, n);
                exists(&p) || steps.iter().any(|st| st.dst == p)
            };
            let dst = join(dest, &unique_name(name, s.is_dir, taken));
            steps.push(Step {
                src: s.path.clone(),
                dst,
                is_dir: s.is_dir,
                replace: false,
                conflict: false,
            });
            continue;
        }
        let dst = join(dest, name);
        let conflict = exists(&dst) || steps.iter().any(|st| st.dst == dst);
        steps.push(Step {
            src: s.path.clone(),
            dst,
            is_dir: s.is_dir,
            replace: false,
            conflict,
        });
    }
    Ok(steps)
}

fn normalise(dir: &str) -> &str {
    let t = dir.trim_end_matches('/');
    if t.is_empty() { "/" } else { t }
}

/// Applies the user's choice to a conflicting step; returns false if the step is dropped.
/// Replacing a folder that contains the source is impossible (it would delete the source):
/// that becomes "keep both".
pub fn resolve(step: &mut Step, choice: Choice, taken: impl Fn(&str) -> bool) -> bool {
    step.conflict = false;
    match choice {
        Choice::Skip => false,
        Choice::Replace if !is_within(&step.src, &step.dst) => {
            step.replace = true;
            true
        }
        Choice::Replace | Choice::KeepBoth => {
            let dir = parent(&step.dst).unwrap_or("/");
            let name = unique_name(file_name(&step.dst), step.is_dir, |n| taken(&join(dir, n)));
            step.dst = join(dir, &name);
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(p: &str, d: bool) -> Source {
        Source {
            path: String::from(p),
            is_dir: d,
        }
    }

    #[test]
    fn copy_and_move() {
        let existing = [
            "/data/home/Documents/a.txt",
            "/data/home/Documents",
            "/data/home/a.txt",
        ];
        let ex = |p: &str| existing.contains(&p);
        let s = plan(
            &[src("/data/home/a.txt", false), src("/bin/sh", false)],
            "/data/home/Documents",
            Mode::Copy,
            ex,
        )
        .unwrap();
        assert_eq!(s.len(), 2);
        assert!(s[0].conflict && s[0].dst == "/data/home/Documents/a.txt");
        assert!(!s[1].conflict && s[1].dst == "/data/home/Documents/sh");
        // Same folder: copy duplicates, move is a no-op.
        let s = plan(
            &[src("/data/home/a.txt", false)],
            "/data/home",
            Mode::Copy,
            ex,
        )
        .unwrap();
        assert_eq!(s[0].dst, "/data/home/a (2).txt");
        assert!(!s[0].conflict);
        assert!(
            plan(
                &[src("/data/home/a.txt", false)],
                "/data/home/",
                Mode::Move,
                ex
            )
            .unwrap()
            .is_empty()
        );
        // Root as the destination.
        let s = plan(&[src("/x", false)], "/", Mode::Copy, |p| p == "/x").unwrap();
        assert_eq!(s[0].dst, "/x (2)");
    }

    #[test]
    fn duplicates_get_distinct_names() {
        let s = plan(
            &[src("/d/a", true), src("/d/a (2)", true)],
            "/d",
            Mode::Copy,
            |p| p == "/d/a" || p == "/d/a (2)",
        )
        .unwrap();
        assert_eq!(s[0].dst, "/d/a (3)");
        assert_eq!(s[1].dst, "/d/a (4)");
    }

    #[test]
    fn into_itself() {
        let e = plan(&[src("/data/a", true)], "/data/a/b", Mode::Copy, |_| false);
        assert_eq!(e, Err(PlanError::IntoItself(String::from("a"))));
        assert!(plan(&[src("/data/a", true)], "/data/a", Mode::Move, |_| false).is_err());
        assert!(plan(&[src("/data/a", true)], "/data/ab", Mode::Move, |_| false).is_ok());
        assert!(plan(&[src("/data/a", false)], "/data/a", Mode::Move, |_| false).is_ok());
    }

    #[test]
    fn resolving() {
        let taken = ["/t/a.txt", "/t/a (2).txt"];
        let ex = |p: &str| taken.contains(&p);
        let base = Step {
            src: String::from("/s/a.txt"),
            dst: String::from("/t/a.txt"),
            is_dir: false,
            replace: false,
            conflict: true,
        };
        let mut s = base.clone();
        assert!(resolve(&mut s, Choice::Replace, ex));
        assert!(s.replace && s.dst == "/t/a.txt" && !s.conflict);
        let mut s = base.clone();
        assert!(resolve(&mut s, Choice::KeepBoth, ex));
        assert_eq!(s.dst, "/t/a (3).txt");
        let mut s = base.clone();
        assert!(!resolve(&mut s, Choice::Skip, ex));
        // Replacing the folder that holds the source would destroy it: keep both instead.
        let mut s = Step {
            src: String::from("/d/x/x"),
            dst: String::from("/d/x"),
            is_dir: true,
            replace: false,
            conflict: true,
        };
        assert!(resolve(&mut s, Choice::Replace, |p| p == "/d/x"));
        assert!(!s.replace);
        assert_eq!(s.dst, "/d/x (2)");
    }
}
