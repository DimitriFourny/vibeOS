//! Kernel heap benchmarks (printed, not asserted: timing depends on the host).

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::alloc::Layout;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::sync::SpinLock;
use crate::time::Instant;
use crate::{kprint, ktest, percpu, sched};

/// The sizes the kernel allocates most (measured): 16, 32, 80, 112, 208, 256 bytes.
const SIZES: [usize; 6] = [16, 32, 80, 112, 208, 256];

fn layout(i: usize) -> Layout {
    Layout::from_size_align(SIZES[i % SIZES.len()], 8).unwrap()
}

fn alloc(i: usize) -> usize {
    // SAFETY: non-zero size layout.
    let p = unsafe { alloc::alloc::alloc(layout(i)) };
    assert!(!p.is_null());
    // SAFETY: just allocated, at least 16 bytes.
    unsafe { p.cast::<usize>().write(i) };
    p as usize
}

fn free(p: usize, i: usize) {
    // SAFETY: allocated by `alloc(i)` with the same layout.
    unsafe { alloc::alloc::dealloc(p as *mut u8, layout(i)) };
}

/// Nanoseconds per alloc+free pair: `batch` objects allocated, then freed, `rounds` times.
fn pairs(rounds: usize, batch: usize) -> u64 {
    let mut ptrs = Vec::with_capacity(batch);
    let t = Instant::now();
    for _ in 0..rounds {
        for i in 0..batch {
            ptrs.push(alloc(i));
        }
        for (i, p) in ptrs.drain(..).enumerate() {
            free(p, i);
        }
    }
    t.elapsed().as_nanos() as u64 / (rounds * batch) as u64
}

ktest!(
    fn bench_heap_single_cpu() {
        pairs(100, 64); // warm up
        let one = pairs(100_000, 1);
        let batch = pairs(1_000, 100);
        let burst = pairs(10, 10_000);
        kprint!(
            "  bench heap alloc+free: {} ns (one at a time), {} ns (100 live), {} ns (10000 live)\n",
            one,
            batch,
            burst
        );
    }
);

/// `n` threads, one per CPU, each allocating `per` objects then freeing them: same-CPU frees
/// (`cross == false`) or the objects of the next thread (`cross == true`). Returns
/// (alloc ns, free ns) per object, from the slowest thread's wall time.
fn smp_round(n: usize, per: usize, cross: bool) -> (u64, u64) {
    let slots: Arc<Vec<SpinLock<Vec<usize>>>> =
        Arc::new((0..n).map(|_| SpinLock::new(Vec::new())).collect());
    let arrived = Arc::new(AtomicUsize::new(0));
    let alloc_ns = Arc::new(AtomicUsize::new(0));
    let free_ns = Arc::new(AtomicUsize::new(0));
    let cpus: Vec<usize> = percpu::online_cpus().map(|c| c.id()).take(n).collect();
    let mut hs = Vec::new();
    for (k, &cpu) in cpus.iter().enumerate() {
        let (slots, arrived) = (slots.clone(), arrived.clone());
        let (alloc_ns, free_ns) = (alloc_ns.clone(), free_ns.clone());
        let n = cpus.len();
        hs.push(
            sched::spawn_on(cpu, "heapbench", move || {
                let mut mine = Vec::with_capacity(per);
                let t = Instant::now();
                for i in 0..per {
                    mine.push(alloc(i));
                }
                alloc_ns.fetch_max(t.elapsed().as_nanos() as usize, Ordering::Relaxed);
                *slots[k].lock() = mine;
                arrived.fetch_add(1, Ordering::AcqRel);
                while arrived.load(Ordering::Acquire) < n {
                    core::hint::spin_loop();
                }
                let victim = if cross { (k + 1) % n } else { k };
                let theirs = core::mem::take(&mut *slots[victim].lock());
                let t = Instant::now();
                for (i, p) in theirs.into_iter().enumerate() {
                    free(p, i);
                }
                free_ns.fetch_max(t.elapsed().as_nanos() as usize, Ordering::Relaxed);
            })
            .expect("spawn_on"),
        );
    }
    for h in hs {
        h.join();
    }
    let per = per as u64;
    (
        alloc_ns.load(Ordering::Relaxed) as u64 / per,
        free_ns.load(Ordering::Relaxed) as u64 / per,
    )
}

ktest!(
    fn bench_heap_smp() {
        let n = percpu::online_count();
        smp_round(n, 1000, false); // warm up
        let (a1, f1) = smp_round(1, 20_000, false);
        let (a, f) = smp_round(n, 20_000, false);
        let (ac, fc) = smp_round(n, 20_000, true);
        kprint!(
            "  bench heap smp: 1 CPU alloc {} ns free {} ns; {} CPUs alloc {} ns free {} ns (same CPU), alloc {} ns free {} ns (cross CPU)\n",
            a1,
            f1,
            n,
            a,
            f,
            ac,
            fc
        );
    }
);

// --- placement and return of memory -------------------------------------------------------

/// Bytes the heap holds (pages of slabs and page-sized objects, large allocations).
fn footprint() -> usize {
    crate::mm::heap::stats().footprint()
}

const MIXED: [usize; 9] = [16, 32, 48, 80, 112, 208, 256, 640, 1024];

fn mixed(i: usize) -> Layout {
    Layout::from_size_align(MIXED[i % MIXED.len()], 8).unwrap()
}

ktest!(
    fn heap_survivors_stay_together() {
        use crate::mm::frame;
        // Free single pages scattered over 128 MiB, as freed user pages are: one page in 8
        // goes back, its buddy stays allocated, so it sits alone on the order-0 list.
        const USER: usize = 32768;
        let mut user = Vec::with_capacity(USER);
        for _ in 0..USER {
            user.push(frame::alloc_frame().expect("frame"));
        }
        for &pa in user.iter().step_by(8) {
            frame::free_frame(pa);
        }
        // A kernel workload: 40000 objects of mixed sizes (about 10 MiB), one in 32 kept.
        const N: usize = 40_000;
        let mut objs = Vec::with_capacity(N);
        for i in 0..N {
            // SAFETY: non-zero size.
            let p = unsafe { alloc::alloc::alloc(mixed(i)) };
            assert!(!p.is_null());
            objs.push(p as usize);
        }
        for (i, &p) in objs.iter().enumerate() {
            if i % 32 != 0 {
                // SAFETY: allocated above with this layout.
                unsafe { alloc::alloc::dealloc(p as *mut u8, mixed(i)) };
            }
        }
        for (i, &pa) in user.iter().enumerate() {
            if i % 8 != 0 {
                frame::free_frame(pa);
            }
        }
        // The survivors' pages: how many 4 MiB regions do they keep from coalescing?
        let mut regions: Vec<usize> = objs
            .iter()
            .step_by(32)
            .map(|&p| (p - crate::mm::layout::DIRECT_MAP_BASE) >> 22)
            .collect();
        regions.sort_unstable();
        regions.dedup();
        for (i, &p) in objs.iter().enumerate().step_by(32) {
            // SAFETY: allocated above with this layout.
            unsafe { alloc::alloc::dealloc(p as *mut u8, mixed(i)) };
        }
        kprint!(
            "  {} survivors in {} regions of 4 MiB\n",
            N / 32,
            regions.len()
        );
        assert!(
            regions.len() <= 8,
            "survivors pin {} regions of 4 MiB",
            regions.len()
        );
    }
);

/// Allocates `bytes` of mixed small objects on CPU `a`, frees them on CPU `b`.
fn burst_on(bytes: usize, a: usize, b: usize) {
    let objs: Arc<SpinLock<Vec<usize>>> = Arc::new(SpinLock::new(Vec::new()));
    let o = objs.clone();
    sched::spawn_on(a, "burst-alloc", move || {
        let mut v = Vec::new();
        let (mut total, mut i) = (0, 0);
        while total < bytes {
            // SAFETY: non-zero size.
            let p = unsafe { alloc::alloc::alloc(mixed(i)) };
            assert!(!p.is_null());
            v.push(p as usize);
            total += mixed(i).size();
            i += 1;
        }
        *o.lock() = v;
    })
    .expect("spawn_on")
    .join();
    let o = objs.clone();
    sched::spawn_on(b, "burst-free", move || {
        let v = core::mem::take(&mut *o.lock());
        for (i, p) in v.into_iter().enumerate() {
            // SAFETY: allocated by `burst-alloc` with this layout.
            unsafe { alloc::alloc::dealloc(p as *mut u8, mixed(i)) };
        }
    })
    .expect("spawn_on")
    .join();
}

ktest!(
    fn heap_burst_memory_comes_back() {
        let cpus: Vec<usize> = percpu::online_cpus().map(|c| c.id()).collect();
        let (a, b) = (cpus[0], cpus[cpus.len() - 1]);
        burst_on(1 << 20, a, b); // warm up the caches of both CPUs
        for (from, to) in [(a, a), (a, b)] {
            let before = footprint();
            burst_on(64 << 20, from, to);
            let after = footprint();
            kprint!(
                "  64 MiB burst, CPU {} -> {}: heap {} -> {} KiB\n",
                from,
                to,
                before >> 10,
                after >> 10
            );
            assert!(
                after <= before + (1 << 20),
                "heap kept {} KiB after a 64 MiB burst",
                (after - before) >> 10
            );
        }
    }
);

ktest!(
    fn kernel_memory_works_without_large_free_blocks() {
        use crate::mm::kpage::{self, Use};
        use crate::mm::{AddressSpace, MapFlags, PAGE_SIZE, VirtAddr, frame, heap};
        // Runs pinned so this CPU's heap caches can be drained at the end.
        let cpu = percpu::online_cpus().next().unwrap().id();
        sched::spawn_on(cpu, "frag-kmem", move || {
            let work = |check: bool| {
                // Everything is gone afterwards: the figures must come back.
                let free0 = crate::test::free_bytes_exact();
                let taken0 = kpage::stats().fallback_taken;
                // No free block of 1 MiB or more: no arena can be taken, while ~99.8 % of the
                // free memory stays free (one page held per MiB).
                // 24 MiB in every heap class, page-sized objects included. (The list of them
                // is one large block: it needs contiguous memory, so it is made first.)
                let sizes = [
                    16, 32, 48, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 512, 640, 768,
                    1024, 1360, 2048, 4096,
                ];
                let count = sizes.iter().map(|s| (24 << 20) / sizes.len() / s).sum();
                let mut objs = Vec::with_capacity(count);
                let held = frame::fragment(8);
                assert!(frame::fragmentation().1 < Some(8));
                for &size in &sizes {
                    let l = Layout::from_size_align(size, 8).unwrap();
                    for _ in 0..(24 << 20) / sizes.len() / size {
                        // SAFETY: non-zero size.
                        let p = unsafe { alloc::alloc::alloc(l) };
                        assert!(!p.is_null(), "heap allocation of {} bytes failed", size);
                        objs.push((p as usize, l));
                    }
                }
                // Threads (kernel stacks) and page tables.
                let ts: Vec<_> = (0..32)
                    .map(|_| sched::spawn_on(cpu, "frag-thread", || {}).expect("thread"))
                    .collect();
                ts.into_iter().for_each(|t| {
                    t.join();
                });
                let mut asp = AddressSpace::new().expect("address space");
                let page = frame::alloc_zeroed_frame().expect("frame");
                for i in 0..256usize {
                    let va = VirtAddr::new((i << 30) + (i << 21) + PAGE_SIZE);
                    asp.map(va, page, PAGE_SIZE, MapFlags::RW | MapFlags::USER)
                        .expect("page tables");
                }
                let ks = kpage::stats();
                if check {
                    assert!(
                        ks.fallback_taken > taken0,
                        "kernel pages came from arenas although none could be taken"
                    );
                    kprint!(
                        "  fragmented RAM: {} MiB of heap, {} page tables, {} fallback pages\n",
                        heap::stats().footprint() >> 20,
                        ks.by_use[Use::PageTable as usize],
                        ks.fallback_pages
                    );
                }
                drop(asp);
                frame::free_frame(page);
                for (p, l) in objs {
                    // SAFETY: allocated above with this layout.
                    unsafe { alloc::alloc::dealloc(p as *mut u8, l) };
                }
                // Exited threads are reaped at their CPU's next switch.
                sched::sleep(core::time::Duration::from_millis(5));
                heap::drain_this_cpu();
                drop(held);
                if check {
                    // Objects other code allocated meanwhile (and still uses, or another CPU
                    // caches) may keep a few fallback slabs.
                    let left = kpage::stats().fallback_pages;
                    kprint!("  fallback pages left: {}\n", left);
                    assert!(left <= 4, "{} fallback pages kept", left);
                    let free1 = crate::test::free_bytes_exact();
                    assert!(
                        free1 + (64 << 10) >= free0,
                        "memory not back: {} -> {} KiB free",
                        free0 >> 10,
                        free1 >> 10
                    );
                }
            };
            work(false); // warm up (kernel stack cache, slabs of the scheduler)
            work(true);
        })
        .expect("spawn_on")
        .join();
    }
);

/// Slabs made and freed while `rounds` times `n` objects of 256 bytes are allocated, then
/// freed, on one CPU.
fn traffic(n: usize, rounds: usize) -> (u64, u64) {
    let l = Layout::from_size_align(256, 8).unwrap();
    let round = || {
        let v: Vec<usize> = (0..n)
            // SAFETY: non-zero size.
            .map(|_| unsafe { alloc::alloc::alloc(l) } as usize)
            .collect();
        for p in v {
            // SAFETY: allocated just above with this layout.
            unsafe { alloc::alloc::dealloc(p as *mut u8, l) };
        }
    };
    round();
    let s0 = crate::mm::heap::stats();
    for _ in 0..rounds {
        round();
    }
    let s1 = crate::mm::heap::stats();
    (
        s1.slabs_made - s0.slabs_made,
        s1.slabs_freed - s0.slabs_freed,
    )
}

ktest!(
    fn heap_steady_pattern_moves_no_pages() {
        let cpu = percpu::online_cpus().next().unwrap().id();
        sched::spawn_on(cpu, "heap-steady", || {
            // 100 objects of 256 bytes: 7 slabs, within the spare slabs a class keeps.
            let (made, freed) = traffic(100, 2000);
            // 400 objects: 25 slabs, beyond the spares; shows the traffic then.
            let (made2, freed2) = traffic(400, 200);
            kprint!(
                "  steady 25 KiB pattern: {} slabs made, {} freed in 2000 rounds; 100 KiB pattern: {} made, {} freed in 200 rounds\n",
                made,
                freed,
                made2,
                freed2
            );
            assert!(made <= 1 && freed <= 1, "a steady pattern moves pages");
        })
        .expect("spawn_on")
        .join();
    }
);
