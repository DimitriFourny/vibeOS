//! The pure half of the Files app: everything that does not touch the system, so it is
//! unit-tested on the host (`cargo test -p files --lib`).
//!
//! | module | what |
//! |---|---|
//! | [`path`] | absolute path helpers (join, parent, name, "is inside") |
//! | [`names`] | natural ordering, name validation, collision names (`report (2).txt`) |
//! | [`fmt`] | human sizes, item counts and dates: `vibe_app::format`, shared with the file dialogs |
//! | [`kinds`] | the tiny, data-driven file type table (kind label, icon, how to open) |
//! | [`listing`] | directory entries, sorting (folders first), filtering, the list model |
//! | [`history`] | back / forward navigation history |
//! | [`plan`] | turning "paste these here" into checked steps (collisions, into-itself) |

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

/// Shared with the desktop's file dialogs (one formatter for sizes and dates).
pub use vibe_app::format as fmt;
pub mod history;
pub mod kinds;
pub mod listing;
pub mod names;
pub mod path;
pub mod plan;
