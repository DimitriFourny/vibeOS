//! # vibe-text — the logic of the text tools
//!
//! A pure library (`no_std` + `alloc`, no syscalls), host-tested with `cargo test -p vibe-text`;
//! the programs in `user/` (`grep`, `sed`, `sort`, `uniq`, `cut`, `tr`, `diff`, `patch`) only
//! read files and write their output around it.
//!
//! * [`regex`]: linear-time regular expressions (Pike VM; POSIX ERE and BRE syntax).
//! * [`sed`]: the stream editor's script parser and executor.
//! * [`diff`]: Myers' O(ND) line diff with a work bound, unified output.
//! * [`patch`]: unified diff parsing and application (exact context, then an offset search).
//! * [`fields`]: field and list splitting shared by `cut` and `sort`, and `sort`'s keys.
//! * [`tr`]: character sets and the translate / delete / squeeze filter.
//! * [`lines`]: a line reader over any byte source, and small output helpers.
//! * [`utf8`]: decoding into units (characters, or single invalid bytes).

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod classes;
pub mod diff;
pub mod fields;
pub mod lines;
pub mod patch;
pub mod regex;
pub mod sed;
pub mod tr;
pub mod utf8;
