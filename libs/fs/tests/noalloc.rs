//! Steady-state cached reads (and lookups/stat/readdir) do not allocate.

mod common;
use common::*;

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering};

struct Counting;

static ALLOCS: AtomicU64 = AtomicU64::new(0);

// SAFETY: forwards every call to the system allocator unchanged; only counts.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: same contract as our caller's.
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // SAFETY: `p` was allocated by `System` with layout `l`.
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: same contract as our caller's.
        unsafe { System.realloc(p, l, n) }
    }
}

#[global_allocator]
static A: Counting = Counting;

#[test]
fn cached_reads_do_not_allocate() {
    let mut fs = new_fs(64 * MIB);
    let small = fs.write_file("/small", b"inline settings").unwrap();
    let mid = fs.write_file("/mid", &vec![3u8; 50_000]).unwrap();
    let big = fs.write_file("/big", &vec![4u8; 1 << 20]).unwrap();
    let d = fs.mkdir_all("/dir").unwrap();
    for i in 0..300 {
        fs.write_file(&format!("/dir/f{i}"), b"x").unwrap();
    }
    fs.sync().unwrap();
    let mut buf = vec![0u8; 1 << 20];
    let warm = |fs: &mut vibe_fs::Fs<vibe_fs::MemDevice>, buf: &mut [u8]| {
        fs.read_at(small, 0, &mut buf[..64]).unwrap();
        fs.read_at(mid, 100, &mut buf[..10_000]).unwrap();
        fs.read_at(big, 4096 * 3 + 5, &mut buf[..8192]).unwrap();
        fs.read_at(big, 0, &mut buf[..]).unwrap();
        fs.stat(mid).unwrap();
        fs.lookup(d, "f123").unwrap();
        fs.resolve("/dir/f200").unwrap();
        let mut c = 0;
        while let Some((_, n)) = fs.readdir(d, c).unwrap() {
            c = n;
        }
    };
    warm(&mut fs, &mut buf);
    let before = ALLOCS.load(Ordering::Relaxed);
    for _ in 0..20 {
        warm(&mut fs, &mut buf);
    }
    let n = ALLOCS.load(Ordering::Relaxed) - before;
    assert_eq!(n, 0, "{n} allocations on cached reads");
}
