//! vibeOS userspace test suite.
//!
//! `tests [filter]` runs every test whose name contains `filter`, printing one
//! `utest <name> ... ok (<us> us)` line each and finally `VIBEOS-UTEST: PASS (n/n)`; a failed
//! check prints `utest FAIL ...` and exits 1 (init turns that into `VIBEOS-TEST: FAIL`).
//!
//! The same binary doubles as the helper child processes the tests spawn
//! (`tests child:<mode> ...`, see `child.rs`). Tests named `manual::*` are phases of
//! host-driven runs (`cargo xtask fstest`) and run only with a `manual::` filter.

#![no_std]
#![no_main]

extern crate alloc;

mod bench;
mod bench_sched;
mod child;
mod t_agent;
mod t_agent_direct;
mod t_archive;
mod t_basic;
mod t_chan;
mod t_console;
mod t_crypto;
mod t_data;
mod t_desktop;
mod t_display;
mod t_fs;
mod t_hostile;
mod t_initctl;
mod t_mem;
mod t_net;
mod t_persist;
mod t_polish;
mod t_proc;
mod t_review;
mod t_sched;
mod t_secrets;
mod t_shell;
mod t_shlang;
mod t_soak;
mod t_ssh;
mod t_stress;
mod t_term;
mod t_text;
mod t_tls;
mod t_web;

use alloc::vec::Vec;

use vibe_rt::process::{self, Command, Process};
use vibe_rt::time::Instant;
use vibe_rt::{Handle, println, sysinfo};

vibe_rt::entry!(main);

pub struct Test {
    pub name: &'static str,
    pub f: fn(),
}

#[macro_export]
macro_rules! check {
    ($c:expr) => {
        if !$c {
            $crate::fail(file!(), line!(), format_args!("{}", stringify!($c)));
        }
    };
    ($c:expr, $($fmt:tt)+) => {
        if !$c {
            $crate::fail(file!(), line!(), format_args!($($fmt)+));
        }
    };
}

#[macro_export]
macro_rules! check_eq {
    ($a:expr, $b:expr) => {{
        let (a, b) = (&$a, &$b);
        if a != b {
            $crate::fail(
                file!(),
                line!(),
                format_args!(
                    "{} == {}: {:?} != {:?}",
                    stringify!($a),
                    stringify!($b),
                    a,
                    b
                ),
            );
        }
    }};
    ($a:expr, $b:expr, $($fmt:tt)+) => {{
        let (a, b) = (&$a, &$b);
        if a != b {
            $crate::fail(
                file!(),
                line!(),
                format_args!(
                    "{} == {}: {:?} != {:?} ({})",
                    stringify!($a),
                    stringify!($b),
                    a,
                    b,
                    format_args!($($fmt)+)
                ),
            );
        }
    }};
}

pub fn fail(file: &str, line: u32, msg: core::fmt::Arguments) -> ! {
    println!("utest FAIL at {}:{}: {}", file, line, msg);
    process::exit(1)
}

/// Raw syscall result helpers for hostile tests.
pub fn raw(nr: u64, a: [u64; 6]) -> i64 {
    vibe_rt::sys::syscall(nr, a)
}

pub fn err(code: i64) -> i64 {
    -code
}

/// Spawns this binary as a helper child: `tests child:<mode> <args...>`.
pub fn child(mode: &str, args: &[&str], handles: Vec<Handle>, cpu: Option<u32>) -> Process {
    let mut m = alloc::string::String::from("child:");
    m.push_str(mode);
    let mut cmd = Command::new("/bin/tests")
        .arg(&m)
        .args(args.iter().copied());
    for h in handles {
        cmd = cmd.handle(h);
    }
    if let Some(c) = cpu {
        cmd = cmd.cpu(c);
    }
    cmd.name(mode).spawn().expect("spawn helper child")
}

pub fn cpus() -> u32 {
    sysinfo::system().map_or(1, |s| s.cpu_count)
}

/// Free memory in all: what applications can get (`SysInfo::free_ram`) plus the free pages the
/// kernel keeps in its arenas. Leak checks compare this figure: the kernel taking or returning
/// an arena moves memory between the two without anything being lost.
pub fn free_ram() -> u64 {
    let m = meminfo();
    m.free_ram + m.arena_free
}

/// `info::MEMORY` (physical memory and the kernel heap in detail).
pub fn meminfo() -> vibe_rt::abi::MemInfo {
    let mut m = vibe_rt::abi::MemInfo::default();
    vibe_rt::sys::sys_info(
        vibe_rt::abi::info::MEMORY,
        &mut m as *mut vibe_rt::abi::MemInfo as *mut u8,
        size_of::<vibe_rt::abi::MemInfo>(),
    )
    .expect("sys_info MEMORY");
    m
}

/// How fragmented free RAM is: (percent of free memory in blocks of 4 MiB or more, fully free
/// 4 MiB regions).
pub fn large_free() -> (u64, u64) {
    let m = meminfo();
    let (mut big, mut all, mut regions) = (0u64, 0u64, 0u64);
    for (k, &n) in m.free_blocks.iter().enumerate() {
        all += (n as u64) << k;
        if k >= 10 {
            big += (n as u64) << k;
            regions += (n as u64) << (k - 10);
        }
    }
    (big * 100 / all.max(1), regions)
}

/// One line about memory: fragmentation and the kernel's pages.
pub fn mem_line(what: &str) {
    let m = meminfo();
    let (pct, regions) = large_free();
    println!(
        "  mem {}: free {} KiB, {} % in blocks >= 4 MiB, {} free 4 MiB regions; arenas {} ({} KiB free), fallback pages {}; kernel pages: slab {}, heap {}, tables {}, stacks {}, vmo {}; heap {} KiB held, {} KiB in use; slabs {}/{} made/freed, arenas {}/{} taken/returned",
        what,
        (m.free_ram + m.arena_free) / 1024,
        pct,
        regions,
        m.arenas,
        m.arena_free / 1024,
        m.fallback_pages,
        m.slab_pages,
        m.heap_pages,
        m.page_table_pages,
        m.stack_pages,
        m.vmo_node_pages,
        m.heap_footprint / 1024,
        m.heap_in_use / 1024,
        m.slabs_made,
        m.slabs_freed,
        m.arenas_taken,
        m.arenas_returned
    );
}

/// Free RAM counting the kernel heap at what it hands out: the heap's caches and the free
/// space of its slabs come and go with no leak, so leak checks compare this figure.
pub fn free_ram_exact() -> u64 {
    let m = meminfo();
    m.free_ram + m.arena_free + m.heap_footprint - m.heap_in_use
}

static TESTS: &[&[Test]] = &[
    t_basic::TESTS,
    t_mem::TESTS,
    t_chan::TESTS,
    t_proc::TESTS,
    t_fs::TESTS,
    t_data::TESTS,
    t_hostile::TESTS,
    t_display::TESTS,
    t_desktop::TESTS,
    t_term::TESTS,
    t_shell::TESTS,
    t_shlang::TESTS,
    t_stress::TESTS,
    t_sched::TESTS,
    bench::TESTS,
    bench_sched::TESTS,
    t_persist::TESTS,
    t_review::TESTS,
    t_polish::TESTS,
    t_soak::TESTS,
    t_net::TESTS,
    t_agent::TESTS,
    t_agent_direct::TESTS,
    t_crypto::TESTS,
    t_ssh::TESTS,
    t_initctl::TESTS,
    t_tls::TESTS,
    t_secrets::TESTS,
    t_archive::TESTS,
    t_text::TESTS,
    t_web::TESTS,
    // Last: it leaves the console's ring full for the power off.
    t_console::TESTS,
];

fn main() -> i32 {
    let args: Vec<&str> = process::args().collect();
    if let Some(mode) = args.get(1).and_then(|a| a.strip_prefix("child:")) {
        return child::run(mode, &args[2..]);
    }
    t_display::init();
    let filter = args.get(1).copied().unwrap_or("");
    let all = TESTS.iter().flat_map(|g| g.iter());
    // `manual::` tests (host-driven phases, see t_persist.rs) run only when asked for.
    let manual = filter.starts_with("manual::");
    let selected: Vec<&Test> = all
        .filter(|t| t.name.contains(filter) && t.name.starts_with("manual::") == manual)
        .collect();
    println!(
        "VIBEOS-UTEST: BEGIN {} tests on {} CPUs",
        selected.len(),
        cpus()
    );
    let t0 = Instant::now();
    for t in &selected {
        let s = Instant::now();
        (t.f)();
        println!("utest {} ... ok ({} us)", t.name, s.elapsed().as_micros());
    }
    mem_line("after the suite");
    println!(
        "VIBEOS-UTEST: PASS ({}/{}) in {} ms",
        selected.len(),
        selected.len(),
        t0.elapsed().as_millis()
    );
    0
}
