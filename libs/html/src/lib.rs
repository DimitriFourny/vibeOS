//! # vibe-html — web pages as readable text
//!
//! A pure library (`no_std` + `alloc`, no syscalls, no globals): bytes of a document in, in
//! pieces, plain text out — for a terminal and for a model, costing few tokens. No
//! JavaScript, no CSS, no layout.
//!
//! | module | what |
//! |---|---|
//! | [`encoding`] | the document's character encoding (BOM, HTTP charset, `<meta>` prescan) and streaming decoders (UTF-8, windows-1252, UTF-16) |
//! | [`entities`] | character references: the compact named table and the numeric rules |
//! | [`tokenizer`] | a tolerant WHATWG-style tokenizer (tags, attributes, comments, raw text) |
//! | [`extract`] | the tag-stack walk and the text rendering: headings, lists, tables, links, main content, paging |
//! | [`url`] | URLs as requested and shown (strict checks, IDN to Punycode), redirects, links |
//! | [`web`] | the reading rules shared by `/bin/web` and the agent's `fetch`: refused addresses, content types, the result frame |
//!
//! ```ignore
//! let mut x = Extractor::new(Kind::Html, Options::default(), Some("utf-8"));
//! x.push(b"<title>T</title><p>Hello <a href=/x>there</a></p>");
//! let page = x.finish(); // title "T", text "Hello there [1]", links [(1, ".../x")]
//! ```
//!
//! Every input is bounded (see each module's limits): a hostile page can make the work grow
//! only linearly with its size, and the memory with the window asked for.

#![no_std]

extern crate alloc;

pub mod encoding;
pub mod entities;
pub mod extract;
pub mod tokenizer;
pub mod url;
pub mod web;

pub use extract::{Extractor, Kind, Mode, Options, Page, Stats, extract};
