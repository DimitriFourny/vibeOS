//! Pure-Rust `#![no_std]` URL normalization, HTTPS-first rules, bookmarks, and navigation
//! history for vibeOS `/bin/browser`.

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

pub struct Bookmark {
    pub label: &'static str,
    pub url: &'static str,
}

pub const BOOKMARKS: &[Bookmark] = &[
    Bookmark { label: "Example", url: "https://example.com" },
    Bookmark { label: "DuckDuckGo Lite", url: "https://lite.duckduckgo.com/lite/" },
    Bookmark { label: "Hacker News", url: "https://news.ycombinator.com" },
    Bookmark { label: "Rust (Wikipedia)", url: "https://en.wikipedia.org/wiki/Rust_(programming_language)" },
    Bookmark { label: "vibeOS GitHub", url: "https://github.com/robcqm-bot/vibeOS" },
];

/// Normalizes user input into an HTTPS-first URL (or DuckDuckGo Lite search if it looks like a query).
pub fn normalize_url(input: &str) -> Option<String> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }
    if s.starts_with("https://") || s.starts_with("http://") {
        return Some(s.to_string());
    }
    if !s.contains(' ') && s.contains('.') {
        return Some(format!("https://{s}"));
    }
    // Treat plain words as a privacy-respecting DuckDuckGo Lite search.
    let mut encoded = String::with_capacity(s.len() + 32);
    encoded.push_str("https://lite.duckduckgo.com/lite/?q=");
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            encoded.push(b as char);
        } else if b == b' ' {
            encoded.push('+');
        } else {
            let _ = core::fmt::write(&mut encoded, format_args!("%{:02X}", b));
        }
    }
    Some(encoded)
}

#[derive(Default)]
pub struct History {
    stack: Vec<String>,
}

impl History {
    pub fn push(&mut self, url: String) {
        if self.stack.last().map(String::as_str) != Some(url.as_str()) {
            self.stack.push(url);
            if self.stack.len() > 64 {
                self.stack.remove(0);
            }
        }
    }

    pub fn back(&mut self) -> Option<String> {
        if self.stack.len() <= 1 {
            return None;
        }
        self.stack.pop();
        self.stack.last().cloned()
    }

    pub fn can_go_back(&self) -> bool {
        self.stack.len() > 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_https_first_and_queries() {
        assert_eq!(normalize_url("example.com").as_deref(), Some("https://example.com"));
        assert_eq!(normalize_url("https://rust-lang.org").as_deref(), Some("https://rust-lang.org"));
        assert_eq!(
            normalize_url("vibeOS rust").as_deref(),
            Some("https://lite.duckduckgo.com/lite/?q=vibeOS+rust")
        );
        assert_eq!(normalize_url("   "), None);
    }

    #[test]
    fn history_tracks_back_stack() {
        let mut h = History::default();
        assert!(!h.can_go_back());
        h.push("https://a.test".into());
        h.push("https://b.test".into());
        assert!(h.can_go_back());
        assert_eq!(h.back().as_deref(), Some("https://a.test"));
        assert!(!h.can_go_back());
    }
}
