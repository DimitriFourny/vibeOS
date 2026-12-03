//! The `unzip` program. Pure, tested on the host with `cargo test -p unzip`: [`args`]. Built
//! for vibeOS only: [`cli`].

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod args;

#[cfg(target_os = "none")]
pub mod cli;
