//! Memory management self-tests.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::alloc::Layout;

use crate::ktest;
use crate::mm::buddy::Buddy;
use crate::mm::frame::{self, PhysPages};
use crate::mm::{AddressSpace, MapError, MapFlags, PAGE_SIZE, VirtAddr, kernel_space, vm};
use crate::sync::IrqGuard;

fn fill(pa: crate::mm::PhysAddr, pages: usize, seed: u64) {
    let p = pa.to_virt().as_mut_ptr::<u64>();
    for i in 0..pages * PAGE_SIZE / 8 {
        // SAFETY: the test owns these frames.
        unsafe { p.add(i).write(seed ^ i as u64) };
    }
}

fn check(pa: crate::mm::PhysAddr, pages: usize, seed: u64) {
    let p = pa.to_virt().as_ptr::<u64>();
    for i in 0..pages * PAGE_SIZE / 8 {
        // SAFETY: the test owns these frames.
        assert_eq!(
            unsafe { p.add(i).read() },
            seed ^ i as u64,
            "frame contents corrupted"
        );
    }
}

ktest!(
    fn frame_alloc_free() {
        // IRQs off so timer/heap activity cannot change the free count under us.
        let _irq = IrqGuard::new();
        let before = frame::stats().free_pages;
        let a = frame::alloc_frame().expect("alloc a");
        let b = frame::alloc_frame().expect("alloc b");
        assert_ne!(a, b);
        assert!(a.is_aligned(PAGE_SIZE) && b.is_aligned(PAGE_SIZE));
        fill(a, 1, 1);
        fill(b, 1, 2);
        check(a, 1, 1);
        check(b, 1, 2);
        frame::free_frame(a);
        frame::free_frame(b);
        assert_eq!(frame::stats().free_pages, before);
    }
);

ktest!(
    fn frame_alloc_contiguous() {
        let _irq = IrqGuard::new();
        let before = frame::stats().free_pages;
        let a = frame::alloc_pages(17).expect("17 contiguous pages");
        let b = frame::alloc_pages(3).expect("3 contiguous pages");
        assert!(
            b.as_usize() >= a.as_usize() + 17 * PAGE_SIZE
                || b.as_usize() + 3 * PAGE_SIZE <= a.as_usize()
        );
        fill(a, 17, 7);
        fill(b, 3, 9);
        check(a, 17, 7);
        check(b, 3, 9);
        assert_eq!(
            frame::stats().free_pages,
            before - 20,
            "exact-size allocation must return the slack"
        );
        frame::free_pages(a, 17);
        frame::free_pages(b, 3);
        let c = frame::alloc_order(5).expect("order-5 block");
        assert!(
            c.is_aligned(PAGE_SIZE << 5),
            "order blocks are naturally aligned"
        );
        frame::free_order(c, 5);
        assert_eq!(frame::stats().free_pages, before);
    }
);

ktest!(
    fn buddy_exhaustion() {
        // A private allocator over a 1 MiB region, so exhausting it cannot starve the kernel.
        const ORDER: usize = 8;
        const PAGES: usize = 1 << ORDER;
        let region = frame::alloc_order(ORDER).expect("1 MiB region");
        let mut meta = alloc::vec![0u8; PAGES];
        let base = region.pfn();
        // SAFETY: the region and metadata are owned by this test for the allocator's lifetime.
        let mut b = unsafe { Buddy::new(base, base + PAGES, meta.as_mut_ptr()) };
        b.add_range(base, base + PAGES);
        assert_eq!(b.free_count(), PAGES);

        let mut got: Vec<(usize, usize)> = Vec::new();
        for order in [3usize, 1, 0] {
            while let Some(p) = b.alloc(order) {
                got.push((p, 1 << order));
            }
        }
        assert_eq!(b.free_count(), 0);
        assert!(
            b.alloc(0).is_none() && b.alloc_pages(1).is_none(),
            "exhausted allocator must fail cleanly"
        );
        let total: usize = got.iter().map(|g| g.1).sum();
        assert_eq!(total, PAGES);
        got.sort_unstable();
        for w in got.windows(2) {
            assert!(w[0].0 + w[0].1 <= w[1].0, "overlapping blocks");
        }
        // Free in an interleaved order; everything must coalesce back into one block.
        for &(p, n) in got.iter().step_by(2) {
            b.free_pages(p, n);
        }
        for &(p, n) in got.iter().skip(1).step_by(2) {
            b.free_pages(p, n);
        }
        assert_eq!(b.free_count(), PAGES);
        let all = b.alloc(ORDER).expect("full coalescing");
        assert_eq!(all, base);
        b.free(all, ORDER);
        // Exact-size allocations give their slack back.
        let p = b.alloc_pages(5).expect("5 pages");
        assert_eq!(b.free_count(), PAGES - 5);
        b.free_pages(p, 5);
        assert_eq!(b.alloc(ORDER), Some(base));
        frame::free_order(region, ORDER);
    }
);

ktest!(
    fn buddy_alloc_upto_takes_largest_runs() {
        const ORDER: usize = 6;
        const PAGES: usize = 1 << ORDER;
        let region = frame::alloc_order(ORDER).expect("256 KiB region");
        let mut meta = alloc::vec![0u8; PAGES];
        let base = region.pfn();
        // SAFETY: the region and metadata are owned by this test for the allocator's lifetime.
        let mut b = unsafe { Buddy::new(base, base + PAGES, meta.as_mut_ptr()) };
        b.add_range(base, base + PAGES);
        // A large enough block: exactly `n` pages, the slack given back.
        let (p, n) = b.alloc_upto(20).expect("20 pages");
        assert_eq!((p, n), (base, 20));
        assert_eq!(b.free_count(), PAGES - 20);
        b.free_pages(p, n);
        // Pin the first page of every 8: the largest free blocks are then 4 pages.
        let pins: Vec<usize> = (0..PAGES / 8).map(|i| base + i * 8).collect();
        let all = b.alloc(ORDER).expect("whole region");
        for &pin in &pins {
            b.free_pages(pin + 1, 7);
        }
        assert_eq!(b.largest_free_order(), Some(2));
        assert_eq!(b.histogram()[..3], [8, 8, 8]);
        let mut got = 0;
        let mut runs = Vec::new();
        while got < 30 {
            let (p, n) = b.alloc_upto(30 - got).expect("a run");
            assert!(n <= 4 && n <= 30 - got, "run of {} pages", n);
            assert!(!pins.contains(&p));
            runs.push((p, n));
            got += n;
        }
        assert_eq!(got, 30);
        assert_eq!(
            runs.iter().filter(|r| r.1 == 4).count(),
            7,
            "largest runs first"
        );
        assert_eq!(b.alloc_upto(0), None);
        for (p, n) in runs {
            b.free_pages(p, n);
        }
        for &pin in &pins {
            b.free_pages(pin, 1);
        }
        assert_eq!(b.alloc(ORDER), Some(all));
        frame::free_order(region, ORDER);
    }
);

ktest!(
    fn fragment_leaves_free_memory_without_large_blocks() {
        let free0 = frame::stats().free_pages;
        let held = frame::fragment(10);
        let (hist, largest) = frame::fragmentation();
        assert!(largest < Some(10), "largest free order {:?}", largest);
        assert!(hist[10..].iter().all(|&n| n == 0));
        // One page held per 4 MiB: memory is fragmented, not used up.
        assert!(frame::stats().free_pages + (free0 >> 9) >= free0);
        assert!(frame::alloc_order(10).is_none());
        let small = frame::alloc_pages(300).expect("300 contiguous pages still free");
        frame::free_pages(small, 300);
        drop(held);
        assert!(frame::fragmentation().1 >= Some(10));
    }
);

ktest!(
    fn buddy_alloc_lowest_takes_the_lowest_block() {
        const ORDER: usize = 6;
        const PAGES: usize = 1 << ORDER;
        let region = frame::alloc_order(ORDER).expect("256 KiB region");
        let mut meta = alloc::vec![0u8; PAGES];
        let base = region.pfn();
        // SAFETY: the region and metadata are owned by this test for the allocator's lifetime.
        let mut b = unsafe { Buddy::new(base, base + PAGES, meta.as_mut_ptr()) };
        b.add_range(base, base + PAGES);
        // Free blocks of order 2 at 8 and 40, of order 3 at 16 (the rest held).
        let all = b.alloc(ORDER).unwrap();
        b.free_pages(all + 40, 4);
        b.free_pages(all + 16, 8);
        b.free_pages(all + 8, 4);
        assert_eq!(b.alloc_lowest(2), Some(base + 8));
        // From the order-3 block at 16: its lower half, the upper one stays free.
        assert_eq!(b.alloc_lowest(2), Some(base + 16));
        assert_eq!(b.alloc_lowest(2), Some(base + 20));
        assert_eq!(b.alloc_lowest(2), Some(base + 40));
        assert_eq!(b.alloc_lowest(2), None);
        frame::free_order(region, ORDER);
    }
);

ktest!(
    fn frame_metadata_placement() {
        use crate::mm::place_top_for_test as place;
        const G: usize = 1 << 30;
        const M: usize = 1 << 20;
        // QEMU `-kernel` with 32 GiB: kernel at +2 MiB, DTB and initrd ~128 MiB up. The ~136 MiB
        // of metadata go to the top of RAM, not under the initrd.
        let ram = [(G, G + 32 * G)];
        let holes = [(G + 2 * M, G + 4 * M), (G + 128 * M, G + 138 * M)];
        assert_eq!(place(&ram, &holes, 136 * M), Some(G + 32 * G - 136 * M));
        // A reservation at the very top: the highest gap that still holds it.
        let holes2 = [(G + 2 * M, G + 4 * M), (G + 32 * G - M, G + 32 * G)];
        assert_eq!(
            place(&ram, &holes2, 136 * M),
            Some(G + 32 * G - M - 136 * M)
        );
        // Too big for the top gap: the next one down.
        let holes3 = [
            (G + 4 * M, G + 6 * M),
            (G + 32 * G - 100 * M, G + 32 * G - 99 * M),
        ];
        assert_eq!(
            place(&ram, &holes3, 200 * M),
            Some(G + 32 * G - 100 * M - 200 * M)
        );
        // Two RAM banks: the higher one.
        let banks = [(G, 2 * G), (4 * G, 5 * G)];
        assert_eq!(place(&banks, &[], 64 * M), Some(5 * G - 64 * M));
        // Nothing large enough.
        assert_eq!(
            place(&[(G, G + 8 * M)], &[(G + 2 * M, G + 3 * M)], 6 * M),
            None
        );
        // Exactly fits.
        assert_eq!(place(&[(G, G + 8 * M)], &[], 8 * M), Some(G));
    }
);

ktest!(
    fn heap_churn() {
        let mut v: Vec<u64> = Vec::new();
        for i in 0..20_000 {
            v.push(i * 3);
        }
        assert_eq!(v.iter().sum::<u64>(), 3 * (20_000 * 19_999 / 2));
        let boxes: Vec<Box<[u8; 100]>> = (0..500).map(|i| Box::new([i as u8; 100])).collect();
        assert!(boxes.iter().enumerate().all(|(i, b)| b[99] == i as u8));
        drop(boxes);
        let mut m = BTreeMap::new();
        for round in 0..4u64 {
            for i in 0..2000u64 {
                m.insert(i * 7 + round, i);
            }
            for i in (0..2000u64).step_by(2) {
                m.remove(&(i * 7 + round));
            }
        }
        assert_eq!(m.len(), 4 * 1000);
        // Large and over-aligned allocations.
        for &(size, align) in &[(64 * 1024, 8), (8192, 8192), (3000, 1024), (1 << 20, 4096)] {
            let layout = Layout::from_size_align(size, align).expect("layout");
            // SAFETY: non-zero size layout; freed with the same layout below.
            let p = unsafe { alloc::alloc::alloc(layout) };
            assert!(!p.is_null(), "allocation of {size} bytes failed");
            assert_eq!(p as usize % align, 0, "misaligned allocation");
            // SAFETY: we own `size` bytes at `p`.
            unsafe {
                p.write_bytes(0xa5, size);
                assert_eq!(*p.add(size - 1), 0xa5);
                alloc::alloc::dealloc(p, layout);
            }
        }
        let s = alloc::format!("{}-{}", "heap", 42);
        assert_eq!(s, "heap-42");
    }
);

ktest!(
    fn page_table_user_map_unmap() {
        let mut asp = AddressSpace::new().expect("address space");
        let frames = PhysPages::zeroed(2).expect("frames");
        let va = VirtAddr::new(0x4000_0000);
        asp.map(
            va,
            frames.pa(),
            2 * PAGE_SIZE,
            MapFlags::RW | MapFlags::USER,
        )
        .expect("map");
        let (pa, flags) = asp.translate(va.add(0x1234)).expect("translate");
        assert_eq!(pa, frames.pa().add(0x1234));
        assert!(
            flags.contains(MapFlags::USER | MapFlags::WRITE) && !flags.contains(MapFlags::EXEC)
        );
        assert_eq!(
            asp.map(va, frames.pa(), PAGE_SIZE, MapFlags::RW),
            Err(MapError::AlreadyMapped)
        );

        // Exercise the hardware walk: write through the user mapping from EL1.
        {
            let _irq = IrqGuard::new(); // keep our TTBR0 installed
            asp.activate();
            // Through the user-access routine (the kernel runs with PAN where available).
            crate::proc::usercopy::copy_to_user(
                va.add(PAGE_SIZE).as_usize(),
                &0x5eed_cafe_u64.to_le_bytes(),
            )
            .expect("user write");
            vm::activate_kernel_only();
        }
        // SAFETY: reading our own frame through the direct map.
        let seen = unsafe { (frames.as_mut_ptr().add(PAGE_SIZE) as *const u64).read_volatile() };
        assert_eq!(seen, 0x5eed_cafe);

        asp.protect(va, 2 * PAGE_SIZE, MapFlags::READ | MapFlags::USER)
            .expect("protect");
        assert!(
            !asp.translate(va)
                .expect("still mapped")
                .1
                .contains(MapFlags::WRITE)
        );
        let mut n = 0;
        asp.unmap(va, 2 * PAGE_SIZE, |_, pa| {
            assert!(pa == frames.pa() || pa == frames.pa().add(PAGE_SIZE));
            n += 1;
        })
        .expect("unmap");
        assert_eq!(n, 2);
        assert!(asp.translate(va).is_none());
    }
);

ktest!(
    fn page_table_kernel_vmap() {
        let frame = PhysPages::zeroed(1).expect("frame");
        let va = vm::vmap_reserve(PAGE_SIZE).expect("vmap VA");
        kernel_space()
            .map(va, frame.pa(), PAGE_SIZE, MapFlags::RW)
            .expect("map");
        // SAFETY: just mapped RW to a frame we own.
        unsafe { va.as_mut_ptr::<u32>().write_volatile(0x1234_5678) };
        // SAFETY: same frame through the direct map.
        assert_eq!(
            unsafe { (frame.as_mut_ptr() as *const u32).read_volatile() },
            0x1234_5678
        );
        assert_eq!(vm::virt_to_phys(va), Some(frame.pa()));
        kernel_space()
            .unmap(va, PAGE_SIZE, |_, _| {})
            .expect("unmap");
        assert!(kernel_space().translate(va).is_none());
        // Kernel text must be mapped read-only + executable, data non-executable.
        let text = VirtAddr::new(crate::test::all as *const () as usize);
        let (_, f) = kernel_space().translate(text).expect("text mapped");
        assert!(
            f.contains(MapFlags::EXEC) && !f.contains(MapFlags::WRITE),
            "kernel text must be RX"
        );
    }
);

ktest!(
    fn page_table_tables_freed_on_unmap() {
        let mut asp = AddressSpace::new().expect("address space");
        let page = PhysPages::zeroed(1).expect("frame");
        let _irq = IrqGuard::new();
        let before = crate::mm::free_pages();
        // Scattered single pages: every one needs its own L3 (and often L2/L1) table.
        let mut va = 0x20_0000usize;
        let mut addrs = Vec::new();
        for i in 0..64usize {
            va = (va + (1 << 21) * (1 + i % 5) + (1 << 30) * (i % 3) + (i << 12)) % (1 << 46);
            let v = VirtAddr::new(va.max(0x20_0000) & !(PAGE_SIZE - 1));
            if asp
                .map(v, page.pa(), PAGE_SIZE, MapFlags::RW | MapFlags::USER)
                .is_ok()
            {
                addrs.push(v);
            }
        }
        assert!(crate::mm::free_pages() < before - 64, "tables allocated");
        // Unmap half one page at a time, the rest with one range call each.
        for (i, v) in addrs.iter().enumerate() {
            if i % 2 == 0 {
                asp.unmap(*v, PAGE_SIZE, |_, _| {}).expect("unmap");
            }
        }
        for (i, v) in addrs.iter().enumerate() {
            if i % 2 == 1 {
                let base = VirtAddr::new(v.as_usize() & !((1 << 21) - 1));
                asp.unmap(base, 1 << 21, |_, _| {}).expect("unmap range");
            }
        }
        assert_eq!(crate::mm::free_pages(), before, "page tables not freed");
        // Two pages sharing a table: the table survives the first unmap.
        let a = VirtAddr::new(0x7_0000_0000);
        let b = a.add(PAGE_SIZE);
        asp.map(a, page.pa(), PAGE_SIZE, MapFlags::RW | MapFlags::USER)
            .unwrap();
        asp.map(b, page.pa(), PAGE_SIZE, MapFlags::RW | MapFlags::USER)
            .unwrap();
        asp.unmap(a, PAGE_SIZE, |_, _| {}).unwrap();
        assert!(asp.translate(b).is_some());
        assert!(crate::mm::free_pages() < before);
        asp.unmap(b, PAGE_SIZE, |_, _| {}).unwrap();
        assert_eq!(crate::mm::free_pages(), before);
    }
);

ktest!(
    fn frame_alloc_zero_pages_is_none() {
        let _irq = IrqGuard::new();
        let before = frame::stats().free_pages;
        assert!(frame::alloc_pages(0).is_none());
        assert_eq!(frame::stats().free_pages, before);
        let mut meta = alloc::vec![0u8; 64];
        // SAFETY: `meta` covers the 64 PFNs; no page is ever added, so nothing is touched.
        let mut b = unsafe { Buddy::new(0x1000, 0x1040, meta.as_mut_ptr()) };
        assert!(b.alloc_pages(0).is_none());
        assert_eq!(b.free_count(), 0);
    }
);

ktest!(
    fn reserved_memory_never_free() {
        // Everything the device tree says is not ours (memreserve, /reserved-memory, firmware
        // framebuffers) plus what the boot handed over (kernel image, DTB, initrd).
        let fdt = crate::dtb::get();
        let mut ranges: Vec<(u64, u64)> = fdt
            .mem_reservations()
            .chain(fdt.reserved_memory())
            .chain(
                fdt.find_compatible("simple-framebuffer")
                    .flat_map(|n| n.reg().take(1)),
            )
            .map(|(b, s)| (b, b.saturating_add(s)))
            .collect();
        ranges.extend(fdt.initrd());
        let dtb_pa = (fdt.as_ptr() as usize - crate::mm::layout::DIRECT_MAP_BASE) as u64;
        ranges.push((dtb_pa, dtb_pa + fdt.total_size() as u64));
        let kpa = crate::mm::kernel_virt_to_phys(crate::mm::layout::KERNEL_VBASE) as u64;
        ranges.push((kpa, kpa + crate::mm::kernel_image_size() as u64));
        // The boot's own: the early page tables and the frame metadata.
        let boot = crate::mm::boot_reservations();
        assert!(boot[1].1 > boot[1].0, "no frame metadata range recorded");
        ranges.extend(boot.iter().map(|&(s, e)| (s as u64, e as u64)));
        let (mut blocks, mut bad, mut first) = (0usize, 0usize, None);
        frame::for_each_free_block(|pfn, n| {
            blocks += 1;
            let (s, e) = ((pfn * PAGE_SIZE) as u64, ((pfn + n) * PAGE_SIZE) as u64);
            for &(rs, re) in &ranges {
                if s < re && rs < e {
                    bad += 1;
                    first.get_or_insert((s, e, rs, re));
                }
            }
        });
        crate::kprint!(
            "  {} reserved ranges, {} free blocks checked\n",
            ranges.len(),
            blocks
        );
        assert!(blocks > 0);
        assert_eq!(bad, 0, "free block overlaps a reserved range: {:x?}", first);
    }
);
