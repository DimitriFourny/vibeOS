//! The `tar` program. Pure, tested on the host with `cargo test -p tar`: [`args`]. Built for
//! vibeOS only: [`cli`].

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod args;

#[cfg(target_os = "none")]
pub mod cli;
