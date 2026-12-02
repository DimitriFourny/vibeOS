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
            "  PerCpu: {} bytes, align {}, heap cache at {} ({} bytes)\n",
            core::mem::size_of::<percpu::PerCpu>(),
            core::mem::align_of::<percpu::PerCpu>(),
            core::mem::offset_of!(percpu::PerCpu, heap),
            core::mem::size_of::<crate::mm::heap::CpuCache>()
        );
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
                let free0 = crate::test::settled_free_bytes();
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
                        // SAFETY: just allocated, `size` bytes.
                        unsafe { stamp(p, size, objs.len()) };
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
                // Every object kept its contents: no page or object was handed out twice.
                for (i, &(p, l)) in objs.iter().enumerate() {
                    // SAFETY: allocated and stamped above.
                    let ok = unsafe { stamped(p as *const u8, l.size(), i) };
                    assert!(ok, "object {} ({} bytes) overwritten", i, l.size());
                }
                for (p, l) in objs {
                    // SAFETY: allocated above with this layout.
                    unsafe { alloc::alloc::dealloc(p as *mut u8, l) };
                }
                // Exited threads are reaped at their CPU's next switch; then every CPU gives
                // its cached objects back, so no cache keeps a fallback slab alive.
                sched::sleep(core::time::Duration::from_millis(5));
                drain_all_cpus();
                drop(held);
                if check {
                    // What can remain: objects other code allocated during the window and
                    // still holds (scheduler bookkeeping nodes: measured 2 pages).
                    let left = kpage::stats().fallback_pages;
                    kprint!("  fallback pages left: {}\n", left);
                    assert!(left <= 4, "{} fallback pages kept", left);
                    crate::test::expect_free_back(free0, 64 << 10, "fragmented RAM workload");
                }
            };
            work(false); // warm up (kernel stack cache, slabs of the scheduler)
            work(true);
        })
        .expect("spawn_on")
        .join();
    }
);

/// Fills `size` bytes at `p` with a pattern of `seed`.
///
/// # Safety
/// `p` points to `size` writable bytes owned by the caller.
unsafe fn stamp(p: *mut u8, size: usize, seed: usize) {
    for i in 0..size {
        // SAFETY: inside the object (the contract).
        unsafe {
            p.add(i)
                .write((seed.wrapping_mul(131) ^ i.wrapping_mul(7)) as u8)
        };
    }
}

/// The pattern [`stamp`] wrote is intact.
///
/// # Safety
/// `p` points to `size` readable bytes.
unsafe fn stamped(p: *const u8, size: usize, seed: usize) -> bool {
    // SAFETY: inside the object (the contract).
    (0..size)
        .all(|i| unsafe { p.add(i).read() } == (seed.wrapping_mul(131) ^ i.wrapping_mul(7)) as u8)
}

use crate::test::drain_all_cpus;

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

// --- integrity checks (M2): each check proven on a deliberately bad free ----------------------

ktest!(
    fn heap_integrity_checks_catch_bad_frees() {
        use crate::mm::heap;
        use crate::mm::kpage::{self, Use};
        let cpu = percpu::online_cpus().next().unwrap().id();
        sched::spawn_on(cpu, "heap-checks", || {
            // kpage::free: a page not handed out; a page first on its arena's free list.
            let pa = kpage::alloc(Use::HeapPage).expect("page");
            assert_eq!(kpage::check_free(pa, Use::HeapPage), Ok(()));
            kpage::free(pa, Use::HeapPage);
            assert!(
                kpage::check_free(pa, Use::HeapPage).is_err(),
                "double free of a page not caught"
            );
            let mut caught = false;
            for _ in 0..10 {
                let pa = kpage::alloc(Use::HeapPage).expect("page");
                kpage::free(pa, Use::HeapPage);
                // Pretend it is still handed out: only the free-list check can catch it now
                // (unless another CPU freed a page into the same arena in between).
                kpage::set_kind_for_test(pa, Use::HeapPage);
                let r = kpage::check_free(pa, Use::HeapPage);
                kpage::set_kind_for_test(pa, Use::None);
                if r.is_err() {
                    caught = true;
                    break;
                }
            }
            assert!(
                caught,
                "a page first on its arena's free list was not caught"
            );
            // A page freed as another use than it was taken for.
            let pa = kpage::alloc(Use::PageTable).expect("page");
            assert!(
                kpage::check_free(pa, Use::HeapPage).is_err(),
                "a page table freed as a heap page not caught"
            );
            assert_eq!(kpage::check_free(pa, Use::PageTable), Ok(()));
            kpage::free(pa, Use::PageTable);
            // Heap: wrong class, not a slab, first in this CPU's cache, first free in its slab.
            let l32 = Layout::from_size_align(32, 8).unwrap();
            let l16 = Layout::from_size_align(16, 8).unwrap();
            // SAFETY: non-zero sizes; every object is freed below with its layout.
            unsafe {
                let a = alloc::alloc::alloc(l32) as usize;
                let b = alloc::alloc::alloc(l32) as usize;
                // The cache then holds `a` alone once it is freed.
                heap::drain_this_cpu();
                assert_eq!(heap::check_free(l32, a), Ok(()));
                assert!(heap::check_free(l16, a).is_err(), "wrong class not caught");
                let page = alloc::alloc::alloc(Layout::from_size_align(4096, 8).unwrap());
                assert!(
                    heap::check_free(l32, page as usize).is_err(),
                    "a page object freed as a slab object not caught"
                );
                // The reverse: a slab object freed with a page-sized layout (it would send a
                // slab with live objects back to its arena), and a pointer inside a page.
                assert_eq!(heap::check_free_page(page as usize), Ok(()));
                assert!(
                    heap::check_free_page(a & !(crate::mm::PAGE_SIZE - 1)).is_err(),
                    "a slab page freed as a page object not caught"
                );
                assert!(
                    heap::check_free_page(page as usize + 64).is_err(),
                    "an unaligned page-object free not caught"
                );
                alloc::alloc::dealloc(page, Layout::from_size_align(4096, 8).unwrap());
                alloc::alloc::dealloc(a as *mut u8, l32);
                assert!(
                    heap::check_free(l32, a).is_err(),
                    "a free of the cache's first object not caught"
                );
                // Back in its slab (b keeps the slab alive): `a` is its first free object.
                heap::drain_this_cpu();
                assert!(
                    heap::check_free(l32, a).is_err(),
                    "a free of the slab's first free object not caught"
                );
                alloc::alloc::dealloc(b as *mut u8, l32);
            }
        })
        .expect("spawn_on")
        .join();
    }
);

// --- arenas come back (S3a) -------------------------------------------------------------------

fn xorshift(x: &mut u64) -> u64 {
    *x ^= *x << 13;
    *x ^= *x >> 7;
    *x ^= *x << 17;
    *x
}

fn shuffle<T>(v: &mut [T], seed: u64) {
    let mut x = seed;
    for i in (1..v.len()).rev() {
        v.swap(i, (xorshift(&mut x) % (i as u64 + 1)) as usize);
    }
}

ktest!(
    fn kpage_arenas_come_back() {
        use crate::mm::frame;
        use crate::mm::kpage::{self, Use};
        let s0 = kpage::stats();
        kpage::audit().expect("audit before");
        // Past the free pages the arenas already have: five new arenas.
        let n = s0.arena_free_pages + 5 * 512;
        let mut pages: Vec<_> = (0..n)
            .map(|_| kpage::alloc(Use::HeapPage).expect("kernel page"))
            .collect();
        kpage::audit().expect("audit with 5 arenas in use");
        shuffle(&mut pages, 0x5eed);
        pages.drain(..).for_each(|p| kpage::free(p, Use::HeapPage));
        kpage::audit().expect("audit after");
        let s1 = kpage::stats();
        let taken = s1.arenas_taken - s0.arenas_taken;
        let returned = s1.arenas_returned - s0.arenas_returned;
        kprint!(
            "  {} kernel pages: {} arenas taken, {} returned, {} -> {} arenas\n",
            n,
            taken,
            returned,
            s0.arenas,
            s1.arenas
        );
        assert!(taken >= 5, "only {} arenas taken for {} pages", taken, n);
        assert!(
            returned + 1 >= taken,
            "arenas kept: {} taken, {} returned",
            taken,
            returned
        );
        assert!(s1.arenas <= s0.arenas + 1);
        // Again with no free 1 MiB block: fallback pages, all given back.
        let n = s1.arena_free_pages + 5 * 512;
        let mut pages = Vec::with_capacity(n);
        let held = frame::fragment(8);
        for _ in 0..n {
            pages.push(kpage::alloc(Use::HeapPage).expect("kernel page"));
        }
        let mid = kpage::stats();
        shuffle(&mut pages, 0xfeed);
        pages.drain(..).for_each(|p| kpage::free(p, Use::HeapPage));
        drop(held);
        let s2 = kpage::stats();
        kpage::audit().expect("audit after fallback pages");
        assert!(
            mid.fallback_pages > s1.fallback_pages,
            "no fallback page used"
        );
        assert_eq!(s2.fallback_pages, s1.fallback_pages, "fallback pages kept");
    }
);

// --- alignment and realloc matrix (S3b) ---------------------------------------------------

ktest!(
    fn heap_alignment_and_realloc_matrix() {
        const SIZES: [usize; 26] = [
            1,
            8,
            15,
            16,
            17,
            24,
            31,
            32,
            33,
            48,
            100,
            127,
            128,
            129,
            1000,
            1360,
            1361,
            2047,
            2048,
            2049,
            4095,
            4096,
            4097,
            8191,
            8193,
            1 << 20,
        ];
        let mut n = 0;
        for shift in 0..=13 {
            let align = 1usize << shift;
            for (k, &size) in SIZES.iter().enumerate() {
                let l = Layout::from_size_align(size, align).unwrap();
                // SAFETY: non-zero size; each block is used within its size and freed with
                // the layout it has at that point.
                unsafe {
                    let p = alloc::alloc::alloc(l);
                    assert!(!p.is_null(), "alloc {} align {}", size, align);
                    assert!(
                        (p as usize).is_multiple_of(align),
                        "{} align {}",
                        size,
                        align
                    );
                    stamp(p, size, k);
                    // Smaller, then the same class (when there is one), then larger.
                    let mut cur = size;
                    let mut p = p;
                    for new in [size.div_ceil(2), size + 1, size * 2 + 100] {
                        let q = alloc::alloc::realloc(
                            p,
                            Layout::from_size_align(cur, align).unwrap(),
                            new,
                        );
                        assert!(!q.is_null(), "realloc {} -> {} align {}", cur, new, align);
                        assert!((q as usize).is_multiple_of(align));
                        let kept = cur.min(new);
                        assert!(stamped(q, kept, k), "realloc {} -> {} lost data", cur, new);
                        stamp(q, new, k);
                        p = q;
                        cur = new;
                    }
                    alloc::alloc::dealloc(p, Layout::from_size_align(cur, align).unwrap());
                }
                n += 1;
            }
        }
        kprint!("  {} layouts allocated, reallocated 3 times, freed\n", n);
    }
);

// --- integrity hammer (S3c) -----------------------------------------------------------------

const HAMMER_SIZES: [usize; 12] = [16, 24, 48, 80, 112, 200, 256, 600, 1300, 2048, 4096, 8192];

/// An object of the hammer: address, size, stamp seed.
type Obj = (usize, usize, usize);

fn hammer_free(o: Obj) {
    // SAFETY: a hammer object, stamped and owned by the caller.
    unsafe {
        assert!(
            stamped(o.0 as *const u8, o.1, o.2),
            "object {:#x} ({} bytes) overwritten",
            o.0,
            o.1
        );
        alloc::alloc::dealloc(o.0 as *mut u8, Layout::from_size_align(o.1, 8).unwrap());
    }
}

static IRQ_PENDING: AtomicUsize = AtomicUsize::new(0);
static IRQ_FREED: AtomicUsize = AtomicUsize::new(0);

/// Timer callback (IRQ context): verifies and frees a batch of objects.
fn irq_free(arg: usize) {
    // SAFETY: `arg` is a `Box<Vec<Obj>>` leaked by `hammer_round` for this callback only.
    let batch = unsafe { alloc::boxed::Box::from_raw(arg as *mut Vec<Obj>) };
    IRQ_FREED.fetch_add(batch.len(), Ordering::Relaxed);
    batch.into_iter().for_each(hammer_free);
    IRQ_PENDING.fetch_sub(1, Ordering::Release);
}

fn hammer_round(cpu: usize, ops: usize, out: &SpinLock<Vec<Obj>>) {
    let mut x = 0x9e37_79b9_7f4a_7c15 ^ (cpu as u64 + 1);
    let mut live: Vec<Obj> = Vec::new();
    let mut batch: Vec<Obj> = Vec::new();
    for seq in 0..ops {
        let r = xorshift(&mut x) as usize;
        // Between 64 and 512 live objects per CPU (up to ~3 MiB with the 8 KiB ones).
        if live.len() < 64 || (!r.is_multiple_of(3) && live.len() < 512) {
            let size = HAMMER_SIZES[r % HAMMER_SIZES.len()];
            let seed = cpu << 40 | seq;
            // SAFETY: non-zero size; stamped over its whole length.
            let p = unsafe { alloc::alloc::alloc(Layout::from_size_align(size, 8).unwrap()) };
            assert!(!p.is_null());
            // SAFETY: just allocated, `size` bytes.
            unsafe { stamp(p, size, seed) };
            live.push((p as usize, size, seed));
        } else {
            let o = live.swap_remove(r % live.len());
            if r.is_multiple_of(7) {
                batch.push(o);
                if batch.len() == 16 {
                    let arg = alloc::boxed::Box::into_raw(alloc::boxed::Box::new(core::mem::take(
                        &mut batch,
                    ))) as usize;
                    IRQ_PENDING.fetch_add(1, Ordering::AcqRel);
                    crate::time::timer::add(
                        Instant::now() + core::time::Duration::from_micros(200),
                        crate::time::timer::TimerAction::Call(irq_free, arg),
                    );
                }
            } else {
                hammer_free(o);
            }
        }
    }
    batch.into_iter().for_each(hammer_free);
    // Half of what is left is freed by another CPU.
    let half = live.len() / 2;
    out.lock().extend(live.drain(..half));
    live.into_iter().for_each(hammer_free);
}

ktest!(
    fn heap_integrity_hammer() {
        let secs = crate::bootargs::value("soak").and_then(|v| v.parse::<u64>().ok());
        let ops = if secs.is_some() { 400_000 } else { 20_000 };
        let cpus: Vec<usize> = percpu::online_cpus().map(|c| c.id()).collect();
        let n = cpus.len();
        let handoff: Arc<Vec<SpinLock<Vec<Obj>>>> =
            Arc::new((0..n).map(|_| SpinLock::new(Vec::new())).collect());
        let t = Instant::now();
        let hs: Vec<_> = cpus
            .iter()
            .enumerate()
            .map(|(k, &cpu)| {
                let h = handoff.clone();
                sched::spawn_on(cpu, "hammer", move || hammer_round(cpu, ops, &h[k]))
                    .expect("spawn_on")
            })
            .collect();
        hs.into_iter().for_each(|h| {
            h.join();
        });
        // Each CPU frees the objects its neighbour handed off.
        let hs: Vec<_> = cpus
            .iter()
            .enumerate()
            .map(|(k, &cpu)| {
                let h = handoff.clone();
                sched::spawn_on(cpu, "hammer-free", move || {
                    let theirs = core::mem::take(&mut *h[(k + 1) % n].lock());
                    theirs.into_iter().for_each(hammer_free);
                })
                .expect("spawn_on")
            })
            .collect();
        hs.into_iter().for_each(|h| {
            h.join();
        });
        let deadline = Instant::now() + core::time::Duration::from_secs(2);
        while IRQ_PENDING.load(Ordering::Acquire) != 0 {
            assert!(Instant::now() < deadline, "timer frees never ran");
            sched::sleep(core::time::Duration::from_millis(1));
        }
        kprint!(
            "  {} CPUs x {} operations in {} ms, {} objects freed in interrupt context\n",
            n,
            ops,
            t.elapsed().as_millis(),
            IRQ_FREED.load(Ordering::Relaxed)
        );
        assert!(IRQ_FREED.load(Ordering::Relaxed) > 0);
    }
);

// --- kernel pages with many arenas (M3) -----------------------------------------------------

/// Nanoseconds per `kpage::alloc` + `free` pair, `n` pairs.
fn kpage_pairs(n: usize) -> u64 {
    use crate::mm::kpage::{self, Use};
    let t = Instant::now();
    for _ in 0..n {
        let pa = kpage::alloc(Use::HeapPage).expect("kernel page");
        kpage::free(pa, Use::HeapPage);
    }
    t.elapsed().as_nanos() as u64 / n as u64
}

ktest!(
    fn bench_kpage_many_arenas() {
        use crate::mm::kpage::{self, ARENA_PAGES, Use};
        use crate::mm::{PhysAddr, frame};
        let one = kpage_pairs(20_000);
        // 150 arenas, all full but the top one: a walk from the lowest arena would cross them
        // on every allocation.
        let n = 150 * ARENA_PAGES;
        let mut pages: Vec<PhysAddr> = Vec::with_capacity(n);
        for _ in 0..n {
            pages.push(kpage::alloc(Use::HeapPage).expect("kernel page"));
        }
        let arenas = kpage::stats().arenas;
        for pa in pages.drain(n - 100..) {
            kpage::free(pa, Use::HeapPage);
        }
        let full = kpage_pairs(20_000);
        // Then each arena pinned by one page only.
        pages.sort_unstable_by_key(|p| p.as_usize());
        let mut last = usize::MAX;
        let mut kept = Vec::new();
        for pa in pages.drain(..) {
            let slot = pa.as_usize() >> 21;
            if slot != last {
                last = slot;
                kept.push(pa);
            } else {
                kpage::free(pa, Use::HeapPage);
            }
        }
        let pinned = kpage_pairs(20_000);
        kept.into_iter().for_each(|p| kpage::free(p, Use::HeapPage));
        kpage::audit().expect("audit");
        // The lowest-block search of the buddy (6 lists x 64 blocks at most) with a long
        // order-9 list: 128 order-9 blocks, every other one free.
        let blocks: Vec<_> = (0..128).filter_map(|_| frame::alloc_order(9)).collect();
        for b in blocks.iter().step_by(2) {
            frame::free_order(*b, 9);
        }
        let t = Instant::now();
        for _ in 0..100 {
            let b = frame::alloc_lowest(9).expect("block");
            frame::free_order(b, 9);
        }
        let lowest = t.elapsed().as_nanos() as u64 / 100;
        for b in blocks.iter().skip(1).step_by(2) {
            frame::free_order(*b, 9);
        }
        kprint!(
            "  bench kpage alloc+free: {} ns with few arenas, {} ns with {} arenas (149 full), {} ns with them each pinned by one page; buddy alloc_lowest(9)+free: {} ns\n",
            one,
            full,
            arenas,
            pinned,
            lowest
        );
    }
);

// --- the spare arena goes back before a user page is refused (P4) ---------------------------

ktest!(
    fn spare_arena_returns_before_user_memory_fails() {
        use crate::mm::frame::{self, RESERVE_PAGES};
        use crate::mm::kpage::{self, ARENA_PAGES, Use};
        use crate::object::vmo::Vmo;
        // A spare: past the arenas' free pages plus two arenas of pages, freed.
        let n = kpage::stats().arena_free_pages + 2 * ARENA_PAGES;
        let pages: Vec<_> = (0..n)
            .map(|_| kpage::alloc(Use::HeapPage).expect("kernel page"))
            .collect();
        pages
            .into_iter()
            .for_each(|p| kpage::free(p, Use::HeapPage));
        assert!(kpage::stats().spare_arenas >= 1, "no spare arena kept");
        // The buddy down to just under the user reserve.
        let mut held = Vec::with_capacity(frame::stats().free_pages);
        while frame::stats().free_pages >= RESERVE_PAGES {
            held.push(frame::alloc_frame().expect("frame"));
        }
        let v = Vmo::new_anon(4096).expect("vmo");
        let r = v.page(0);
        let spares = kpage::stats().spare_arenas;
        drop(v);
        held.into_iter().for_each(frame::free_frame);
        kpage::audit().expect("audit");
        assert!(r.is_ok(), "a user page was refused with a spare arena idle");
        assert_eq!(spares, 0, "the spare arena stayed");
    }
);

/// Nanoseconds per page-object alloc+free on each of `n` CPUs at once (`batch` pages taken,
/// then given back, as a TCP ring does while data flows), from the slowest CPU.
fn page_objects_smp(n: usize, rounds: usize, batch: usize) -> u64 {
    let l = Layout::from_size_align(4096, 8).unwrap();
    let cpus: Vec<usize> = percpu::online_cpus().map(|c| c.id()).take(n).collect();
    let n = cpus.len();
    let arrived = Arc::new(AtomicUsize::new(0));
    let worst = Arc::new(AtomicUsize::new(0));
    let hs: Vec<_> = cpus
        .iter()
        .map(|&cpu| {
            let (arrived, worst) = (arrived.clone(), worst.clone());
            sched::spawn_on(cpu, "pagebench", move || {
                let mut v = Vec::with_capacity(batch);
                arrived.fetch_add(1, Ordering::AcqRel);
                while arrived.load(Ordering::Acquire) < n {
                    core::hint::spin_loop();
                }
                let t = Instant::now();
                for _ in 0..rounds {
                    for _ in 0..batch {
                        // SAFETY: non-zero size; freed below with the same layout.
                        v.push(unsafe { alloc::alloc::alloc(l) });
                    }
                    for p in v.drain(..) {
                        assert!(!p.is_null());
                        // SAFETY: allocated just above with this layout.
                        unsafe { alloc::alloc::dealloc(p, l) };
                    }
                }
                worst.fetch_max(t.elapsed().as_nanos() as usize, Ordering::Relaxed);
            })
            .expect("spawn_on")
        })
        .collect();
    hs.into_iter().for_each(|h| {
        h.join();
    });
    worst.load(Ordering::Relaxed) as u64 / (rounds * batch) as u64
}

ktest!(
    fn bench_page_objects_smp() {
        let n = percpu::online_count();
        page_objects_smp(n, 10, 16); // warm up
        let one = page_objects_smp(1, 2000, 16);
        let all = page_objects_smp(n, 2000, 16);
        kprint!(
            "  bench page objects (4 KiB, kpage under ARENAS): alloc+free {} ns on 1 CPU, {} ns each on {} CPUs at once\n",
            one,
            all,
            n
        );
    }
);
