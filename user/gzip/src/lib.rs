//! The compression tools' shared crate.
//!
//! Pure, tested on the host with `cargo test -p gzip`: [`args`] (gzip's options) and [`names`]
//! (the `.gz` naming rules). Built for vibeOS only: [`cli`] (the `gzip`/`gunzip`/`zcat`
//! program) and [`tool`] (the glue `tar` and `unzip` share: streams, messages, Ctrl-C,
//! temporary files renamed into place, errors).

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod args;
pub mod names;

#[cfg(target_os = "none")]
pub mod cli;
#[cfg(target_os = "none")]
pub mod tool;
