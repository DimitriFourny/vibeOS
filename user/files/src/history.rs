//! Back / forward navigation history (like a web browser's).

use alloc::string::String;
use alloc::vec::Vec;

/// Entries kept in each direction.
const MAX: usize = 64;

#[derive(Default, Debug)]
pub struct History {
    back: Vec<String>,
    forward: Vec<String>,
}

impl History {
    pub fn new() -> History {
        History::default()
    }

    /// The user went from `from` to a new place: `from` becomes "back", "forward" is cleared.
    pub fn visit(&mut self, from: &str) {
        if self.back.last().map(String::as_str) != Some(from) {
            self.back.push(String::from(from));
            if self.back.len() > MAX {
                self.back.remove(0);
            }
        }
        self.forward.clear();
    }

    /// Goes back from `current`; returns where to.
    pub fn back(&mut self, current: &str) -> Option<String> {
        let to = self.back.pop()?;
        self.forward.push(String::from(current));
        Some(to)
    }

    /// Goes forward from `current`; returns where to.
    pub fn forward(&mut self, current: &str) -> Option<String> {
        let to = self.forward.pop()?;
        self.back.push(String::from(current));
        Some(to)
    }

    pub fn can_back(&self) -> bool {
        !self.back.is_empty()
    }

    pub fn can_forward(&self) -> bool {
        !self.forward.is_empty()
    }

    /// Forgets places for which `gone` is true (deleted or renamed folders).
    pub fn prune(&mut self, gone: impl Fn(&str) -> bool) {
        self.back.retain(|p| !gone(p));
        self.forward.retain(|p| !gone(p));
        self.back.dedup();
        self.forward.dedup();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn back_and_forward() {
        let mut h = History::new();
        assert!(!h.can_back() && !h.can_forward());
        h.visit("/a");
        h.visit("/a/b");
        assert_eq!(h.back("/a/b/c").as_deref(), Some("/a/b"));
        assert_eq!(h.back("/a/b").as_deref(), Some("/a"));
        assert_eq!(h.back("/a"), None);
        assert_eq!(h.forward("/a").as_deref(), Some("/a/b"));
        assert!(h.can_forward());
        // A new visit drops the forward stack.
        h.visit("/a/b");
        assert!(!h.can_forward());
        assert_eq!(h.back("/x").as_deref(), Some("/a/b"));
        assert_eq!(h.back("/a/b").as_deref(), Some("/a"));
    }

    #[test]
    fn bounded_and_pruned() {
        let mut h = History::new();
        for i in 0..100 {
            h.visit(&std::format!("/p{i}"));
        }
        let mut n = 0;
        let mut cur = String::from("/now");
        while let Some(p) = h.back(&cur) {
            cur = p;
            n += 1;
        }
        assert_eq!(n, MAX);
        assert_eq!(cur, "/p36");
        let mut h = History::new();
        h.visit("/data/x");
        h.visit("/data/x/y");
        h.visit("/data/z");
        h.prune(|p| crate::path::is_within(p, "/data/x"));
        assert_eq!(h.back("/now").as_deref(), Some("/data/z"));
        assert_eq!(h.back("/data/z"), None);
    }
}
