//! web: read a web page as text — fetch a URL over HTTP or HTTPS and print its readable text
//! (no JavaScript, no layout).
//!
//! ```text
//! web [options] URL        the page's text: title, headings (#), lists, tables, links as
//!                          `text [n]` with the numbered URLs at the end
//! web [options] - | FILE   the same for HTML read from the input stream or a file
//!                          (`curl -s URL | web -`); --base URL resolves its relative links
//! ```
//!
//! Options: `-r`/`--raw` (the body as it is; written to a channel — a terminal, or a pipe: vibeOS
//! cannot tell them apart — control characters are shown as `^X` unless `--no-escape`; a file gets
//! the bytes unchanged), `--links` (only the links numbered in the window), `--all` (the whole
//! page; by default the main content — `main`/`article` — when the page has one), `--max N` and
//! `--offset N` (a window of N characters from character N, 1,000,000 by default; the end says
//! where the next one starts), `-i` (first the final URL, status and type), `--allow-private`
//! (connect to local and private addresses: loopback, 10/8, 172.16/12, 192.168/16, CGNAT,
//! link-local, this machine's own), `--allow ADDR[:PORT]` (that one address only), `--max-time
//! SECS` (30), `--connect-timeout SECS` (10). Redirects are followed (5 at most), each checked like
//! the first URL. HTML is rendered; `text/*`, JSON and XML are printed as they are (control
//! characters removed); other types are not printed. Bodies are read up to 4 MiB, received and
//! decompressed alike (the rest is cut, with a note); `Content-Encoding: gzip` is decoded as it
//! arrives.
//!
//! Exit status (curl's numbers where they exist): 0 done, 1 unsupported scheme, 2 usage, 3 URL
//! refused (user@host, whitespace, control characters...), 4 content type not shown, 6 host
//! not resolved, 7 no connection, 8 invalid reply, 9 address refused (local or private
//! without --allow-private), 18 body cut short, 22 HTTP status 400 or more (the page is still
//! printed), 26 local file unreadable, 28 timeout, 35 TLS handshake, 47 redirects, 56 receive
//! failure, 60 certificate refused, 61 content encoding other than gzip, or a damaged,
//! truncated or not-gzip body sent as gzip (what was decoded before the damage is printed
//! first).

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(target_os = "none")]
extern crate alloc;

#[cfg(target_os = "none")]
mod cli;

#[cfg(target_os = "none")]
vibe_rt::entry!(cli::main);

/// Host builds (`cargo test -p web`) only exercise the library.
#[cfg(not(target_os = "none"))]
fn main() {}
