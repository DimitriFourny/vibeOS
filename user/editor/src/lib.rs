//! The pure part of the vibeOS text editor (no syscalls, host-tested): how bytes on disk
//! become editable text and back ([`doc`]), searching ([`find`]), and the atomic-save plan
//! and window texts ([`save`]).

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod doc;
pub mod find;
pub mod save;
