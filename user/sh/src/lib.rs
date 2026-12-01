//! The shell's pure half, tested on the host with `cargo test -p sh`: the language
//! ([`syntax`]: tokenizer, parser, word expansion), filename patterns ([`glob`]) and how
//! to run a file that is not a program ([`script`]). The
//! binary (`main.rs`) runs what they describe.

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod glob;
pub mod script;
pub mod syntax;

#[cfg(test)]
mod tests;
