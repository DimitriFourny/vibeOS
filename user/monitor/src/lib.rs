//! The System Monitor's logic, independent of the kernel: CPU load from per-CPU idle time,
//! network throughput from byte counters, timestamped history, the process table (CPU % from
//! CPU-time deltas, sorting, filtering, stable rows and change detection for minimal repaints)
//! and the graph painter. `no_std` +
//! `alloc`, pure (no syscalls): the app feeds it samples; `cargo test -p monitor` runs it on
//! the host.
//!
//! **CPU %** everywhere is a share of the whole machine: a process keeping one of four CPUs
//! busy shows 25 %, so the process column adds up to the total graph.

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod cpu;
pub mod fmt;
pub mod graph;
pub mod net;
pub mod table;

#[cfg(test)]
mod tests;
