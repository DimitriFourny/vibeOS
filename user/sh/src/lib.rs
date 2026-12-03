//! The shell's pure half, tested on the host with `cargo test -p sh`: the language
//! ([`syntax`]: lexer and parser into a tree; [`expand`]: word expansion and the splitting
//! rule; [`arith`]: `$((...))`), patterns ([`glob`]), the pure parts of builtins ([`cond`]:
//! `test`/`[`, [`printf`], [`read`]) and how to run a file that is not a program
//! ([`script`]). The binary (`main.rs`) runs what they describe.

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod arith;
pub mod cond;
pub mod expand;
pub mod glob;
pub mod printf;
pub mod read;
pub mod script;
pub mod syntax;
pub mod util;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_lang;
