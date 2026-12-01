//! calc: the vibeOS calculator (window glue in `app`; arithmetic in the library).

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(target_os = "none")]
extern crate alloc;

#[cfg(target_os = "none")]
mod app;

/// Host builds (`cargo test -p calc`) only exercise the library.
#[cfg(not(target_os = "none"))]
fn main() {}
