//! The shell's pure half, tested on the host with `cargo test -p sh`: the language
//! ([`syntax`]: tokenizer, parser, word expansion). The
//! binary (`main.rs`) runs what they describe.

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod syntax;

#[cfg(test)]
mod tests;
