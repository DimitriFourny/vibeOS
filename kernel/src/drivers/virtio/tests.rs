//! Driver self-tests. `cargo xtask test` boots with a GPU, keyboard, tablet, rng, a scratch
//! disk (`vda`, 16 MiB, zeroed) and a read-only disk (`vdb`, 64 KiB of a known pattern); device
//! tests skip with a note when their device is absent.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering, fence};

use super::dma::DmaBuf;
use super::mmio::{MmioTransport, feature};
use super::pci::PciTransport;
use super::queue::{Buf, Virtqueue, VqError, need_event};
use super::transport::Transport;
use crate::drivers::block::{self, BlockError};
use crate::drivers::display::{self, CURSOR_SIZE, DisplayError, Rect};
use crate::drivers::input::{self, AbsInfo, DeviceKind, InputEvent, ev};
use crate::drivers::{entropy, observer::Observer};
use crate::dtb::{IrqSpec, Trigger};
use crate::mm::mmio::MmioRegion;
use crate::mm::{PhysAddr, frame};
use crate::time::Instant;
use crate::{kprint, ktest, sched};

// --- virtqueue mechanics against a fake device -------------------------------------------------

/// A descriptor as the device sees it: (address, length, flags).
type Desc = (u64, u32, u16);

/// Plays the device side of a queue directly on its ring memory.
struct FakeDevice<'a> {
    vq: &'a Virtqueue,
    mem: &'a DmaBuf,
    avail: usize,
    used: usize,
    size: u16,
    last_avail: u16,
    used_idx: u16,
}

impl<'a> FakeDevice<'a> {
    fn new(vq: &'a Virtqueue) -> Self {
        let (mem, avail, used) = vq.ring_mem();
        Self {
            vq,
            mem,
            avail,
            used,
            size: vq.size(),
            last_avail: 0,
            used_idx: 0,
        }
    }

    /// Next available chain: (head, [(addr, len, flags)]).
    fn pop(&mut self) -> Option<(u16, Vec<Desc>)> {
        let idx = self.mem.read::<u16>(self.avail + 2);
        if idx == self.last_avail {
            return None;
        }
        fence(Ordering::Acquire);
        let head = self
            .mem
            .read::<u16>(self.avail + 4 + 2 * (self.last_avail % self.size) as usize);
        self.last_avail = self.last_avail.wrapping_add(1);
        let mut chain = Vec::new();
        let mut d = head;
        loop {
            let o = 16 * d as usize;
            let flags = self.mem.read::<u16>(o + 12);
            chain.push((self.mem.read::<u64>(o), self.mem.read::<u32>(o + 8), flags));
            if flags & 1 == 0 {
                break;
            }
            d = self.mem.read::<u16>(o + 14);
            assert!(chain.len() <= self.size as usize, "descriptor loop");
        }
        Some((head, chain))
    }

    fn push(&mut self, head: u16, len: u32) {
        let o = self.used + 4 + 8 * (self.used_idx % self.size) as usize;
        self.mem.write::<u32>(o, head as u32);
        self.mem.write::<u32>(o + 4, len);
        fence(Ordering::Release);
        self.used_idx = self.used_idx.wrapping_add(1);
        self.mem.write::<u16>(self.used + 2, self.used_idx);
    }

    fn used_event(&self) -> u16 {
        self.mem
            .read::<u16>(self.avail + 4 + 2 * self.size as usize)
    }

    fn set_avail_event(&self, v: u16) {
        self.mem
            .write::<u16>(self.used + 4 + 8 * self.size as usize, v);
    }

    fn free(&self) -> u16 {
        self.vq.num_free()
    }
}

fn b(pa: usize, len: u32, w: bool) -> Buf {
    Buf {
        pa: PhysAddr::new(pa),
        len,
        writable: w,
    }
}

ktest!(
    fn virtqueue_need_event() {
        // Device must notify when `event` lies in [old, new), with u16 wrap-around.
        assert!(need_event(0, 1, 0));
        assert!(!need_event(1, 1, 0));
        assert!(need_event(5, 10, 3));
        assert!(!need_event(10, 10, 3));
        assert!(!need_event(2, 10, 3));
        assert!(need_event(0xffff, 2, 0xfffe));
        assert!(need_event(1, 2, 0xfffe));
        assert!(!need_event(2, 2, 0xfffe));
    }
);

ktest!(
    fn virtqueue_chains_and_completion() {
        let vq = Virtqueue::new(0, 8, true, None).expect("vq");
        let mut dev = FakeDevice::new(&vq);
        assert_eq!(vq.add(&[], 0), Err(VqError::BadChain));
        let h0 = vq
            .add(
                &[
                    b(0x1000, 16, false),
                    b(0x2000, 512, false),
                    b(0x3000, 1, true),
                ],
                7,
            )
            .expect("add");
        assert_eq!(dev.free(), 5);
        let (head, chain) = dev.pop().expect("published");
        assert_eq!(head, h0);
        assert_eq!(
            chain,
            vec![(0x1000, 16, 1), (0x2000, 512, 1), (0x3000, 1, 2)],
            "descriptor flags NEXT/WRITE"
        );
        let h1 = vq
            .add(&[b(0x4000, 8, true), b(0x5000, 8, true)], 8)
            .expect("add");
        let h2 = vq
            .add(&[b(0x6000, 8, false), b(0x7000, 8, true)], 9)
            .expect("add");
        assert_eq!(dev.free(), 1);
        assert_eq!(
            vq.add(&[b(0, 1, false), b(0, 1, false)], 0),
            Err(VqError::Full)
        );
        // Notification: needed at first, suppressed once the device asks for a later index.
        assert!(vq.kick());
        assert!(!vq.kick(), "nothing new since the last kick");
        dev.set_avail_event(10);
        let h3 = vq.add(&[b(0x8000, 4, false)], 10).expect("add");
        assert!(!vq.kick(), "device asked to be notified only at index 10");
        // Out-of-order completion; request/response style.
        let (p1, _) = dev.pop().unwrap();
        let (p2, _) = dev.pop().unwrap();
        let (p3, _) = dev.pop().unwrap();
        assert_eq!((p1, p2, p3), (h1, h2, h3));
        dev.push(h2, 8);
        dev.push(h0, 1);
        assert_eq!(vq.complete_irq(), 2);
        assert_eq!(dev.used_event(), 2, "next interrupt on the next used entry");
        assert!(vq.is_done(h0) && vq.is_done(h2) && !vq.is_done(h1));
        assert_eq!(vq.try_take(h1), None);
        assert_eq!(vq.try_take(h2), Some(8));
        assert_eq!(vq.wait(h0), 1);
        assert_eq!(dev.free(), 5);
        // Batch interrupt: used_event moves to the last chain.
        vq.defer_irq_to_last();
        assert_eq!(
            dev.used_event(),
            3,
            "interrupt when the 4th chain (h3) is used"
        );
        dev.push(h1, 16);
        dev.push(h3, 0);
        assert_eq!(vq.complete_irq(), 2);
        assert_eq!(dev.used_event(), 4);
        assert_eq!(vq.try_take(h1), Some(16));
        assert_eq!(vq.try_take(h3), Some(0));
        assert_eq!(dev.free(), 8);
    }
);

ktest!(
    fn virtqueue_late_defer_keeps_interrupts() {
        // Regression: a batch completed by the device *and consumed by the interrupt handler*
        // before the submitting thread calls `defer_irq_to_last` must not move `used_event`
        // back behind the device (seen as a hung synchronous command under SMP + HVF).
        let vq = Virtqueue::new(0, 8, true, None).expect("vq");
        let mut dev = FakeDevice::new(&vq);
        let h0 = vq.add(&[b(0x1000, 8, false)], 0).expect("add");
        let h1 = vq.add(&[b(0x2000, 8, false)], 0).expect("add");
        for _ in 0..2 {
            let (h, _) = dev.pop().expect("published");
            dev.push(h, 0);
        }
        assert_eq!(
            vq.complete_irq(),
            2,
            "handler on another CPU consumed the batch"
        );
        assert_eq!(dev.used_event(), 2);
        vq.defer_irq_to_last();
        assert_eq!(dev.used_event(), 2, "late defer must not rewind used_event");
        // The next request still raises its interrupt.
        let h2 = vq.add(&[b(0x3000, 8, true)], 0).expect("add");
        let (h, _) = dev.pop().expect("published");
        dev.push(h, 4);
        assert!(
            need_event(dev.used_event(), 3, 2),
            "device must interrupt for h2"
        );
        assert_eq!(vq.complete_irq(), 1);
        assert_eq!(vq.try_take(h2), Some(4));
        assert_eq!(vq.try_take(h0), Some(0));
        assert_eq!(vq.try_take(h1), Some(0));
        // A defer for a batch not yet consumed still batches.
        let h3 = vq.add(&[b(0x4000, 8, false)], 0).expect("add");
        let h4 = vq.add(&[b(0x5000, 8, false)], 0).expect("add");
        vq.defer_irq_to_last();
        assert_eq!(
            dev.used_event(),
            4,
            "interrupt when the last chain of the batch is used"
        );
        for _ in 0..2 {
            let (h, _) = dev.pop().expect("published");
            dev.push(h, 0);
        }
        assert_eq!(vq.complete_irq(), 2);
        assert_eq!((vq.try_take(h3), vq.try_take(h4)), (Some(0), Some(0)));
        assert_eq!(dev.free(), 8);
    }
);

ktest!(
    fn virtqueue_stream_wraparound() {
        // Stream style (tokens + pop_used) over more than 2^16 ring positions.
        let vq = Virtqueue::new(1, 4, true, None).expect("vq");
        let mut dev = FakeDevice::new(&vq);
        for slot in 0..4usize {
            vq.add(&[b(0x1000 * slot, 8, true)], slot).expect("post");
        }
        vq.disable_irq();
        let mut seen = [0u32; 4];
        for i in 0..70_000u32 {
            let (head, chain) = dev.pop().expect("buffer posted");
            let slot = (chain[0].0 / 0x1000) as usize;
            dev.push(head, i % 9);
            let (tok, len) = vq.pop_used().expect("used");
            assert_eq!((tok, len), (slot, i % 9));
            seen[tok] += 1;
            vq.add(&[b(0x1000 * tok, 8, true)], tok).expect("repost");
        }
        assert_eq!(seen.iter().sum::<u32>(), 70_000);
        assert!(vq.pop_used().is_none());
        // Interrupts off: used_event sits just behind the consumer.
        assert_eq!(dev.used_event(), (70_000u32 as u16).wrapping_sub(1));
        assert!(vq.enable_irq(), "nothing pending");
        assert_eq!(dev.used_event(), 70_000u32 as u16);
        let (head, _) = dev.pop().unwrap();
        dev.push(head, 1);
        assert!(!vq.enable_irq(), "a used entry raced with re-arming");
    }
);

// --- gpu --------------------------------------------------------------------------------------

fn pattern(x: u32, y: u32, k: u32) -> u32 {
    0xff00_0000 | ((x ^ k) & 0xff) << 16 | ((y + k) & 0xff) << 8 | ((x + y) & 0xff)
}

ktest!(
    fn gpu_present_and_cursor() {
        let Some(d) = display::get().filter(|d| d.name() == "virtio-gpu") else {
            kprint!("  no virtio-gpu display, skipped\n");
            return;
        };
        let gpu = super::gpu::device().expect("virtio-gpu");
        let fb = d.framebuffer();
        let m = d.mode();
        assert_eq!(m, fb.mode());
        assert_eq!((m.stride, m.width), (m.width * 4, m.width));
        assert!(fb.page_count() * 4096 >= fb.size_bytes());
        assert_eq!(display::screen_size(), Some((m.width, m.height)));
        // SAFETY: tests run alone; nothing else references the pixels.
        let px = unsafe { fb.pixels_mut() };
        for y in 0..m.height {
            for x in 0..m.width {
                px[(y * m.width + x) as usize] = pattern(x, y, 0);
            }
        }
        let full = Rect::new(0, 0, m.width, m.height);
        let seq0 = d.presented_seq();
        let t = Instant::now();
        let s = d.present(&[full]).expect("present");
        let submit_full = t.elapsed().as_micros();
        d.wait_presented();
        let full_us = t.elapsed().as_micros();
        assert!(d.presented_seq() >= s && s > seq0);
        // Small rects: submit cost and round trip.
        const N: u32 = 200;
        let t = Instant::now();
        let mut submit_ns = 0u64;
        for i in 0..N {
            let r = Rect::new(
                (i * 37) % (m.width - 64),
                (i * 13) % (m.height - 64),
                64,
                64,
            );
            fb.fill_rect(r, pattern(i, i, 1));
            let ts = Instant::now();
            d.present(&[r]).expect("present");
            submit_ns += ts.elapsed().as_nanos() as u64;
        }
        d.wait_presented();
        let small_avg = t.elapsed().as_micros() as u64 / N as u64;
        let t = Instant::now();
        for _ in 0..20 {
            d.present(&[Rect::new(10, 10, 64, 64)]).expect("present");
            d.wait_presented();
        }
        let small_rt = t.elapsed().as_micros() / 20;
        // Many rects in one present (over MAX_RECTS: merged), clipping, empty lists.
        let rects: Vec<Rect> = (0..24).map(|i| Rect::new(i * 50, i * 30, 40, 20)).collect();
        d.present(&rects).expect("multi-rect present");
        d.present(&[Rect::new(m.width - 10, m.height - 10, 100, 100)])
            .expect("clipped");
        let before = d.present(&[]).expect("empty");
        assert_eq!(
            d.present(&[Rect::new(m.width, 0, 5, 5)])
                .expect("offscreen"),
            before
        );
        d.wait_presented();
        assert_eq!(gpu.errors(), 0, "device rejected commands");
        // Cursor.
        let img = vec![0x80ff_0000u32; (CURSOR_SIZE * CURSOR_SIZE) as usize];
        assert_eq!(
            d.set_cursor(&img[1..], 0, 0),
            Err(DisplayError::InvalidArgument)
        );
        assert_eq!(
            d.set_cursor(&img, 64, 0),
            Err(DisplayError::InvalidArgument)
        );
        d.set_cursor(&img, 3, 4).expect("set_cursor");
        let t = Instant::now();
        for i in 0..100 {
            d.move_cursor(i * 7, i * 5).expect("move_cursor");
        }
        let mv = t.elapsed().as_nanos() / 100;
        // Spaced out, so every move is a real queue submission + notify.
        let mut mv1 = 0;
        for i in 0..20 {
            sched::sleep(core::time::Duration::from_micros(500));
            let t = Instant::now();
            d.move_cursor(100 + i, 100).expect("move_cursor");
            mv1 += t.elapsed().as_nanos();
        }
        d.hide_cursor().expect("hide");
        assert_eq!(gpu.errors(), 0);
        kprint!(
            "  present full {}x{}: submit {} us, complete {} us; 64x64: submit {} us, \
             pipelined {} us/present, round trip {} us; move_cursor {} ns (burst) {} ns (single)\n",
            m.width,
            m.height,
            submit_full,
            full_us,
            submit_ns / N as u64 / 1000,
            small_avg,
            small_rt,
            mv,
            mv1 / 20
        );
    }
);

ktest!(
    fn gpu_mode_change_and_observer() {
        let Some(d) = display::get().filter(|d| d.name() == "virtio-gpu") else {
            kprint!("  no virtio-gpu display, skipped\n");
            return;
        };
        static NOTES: AtomicU64 = AtomicU64::new(0);
        fn note(_: usize) {
            NOTES.fetch_add(1, Ordering::Relaxed);
        }
        d.set_observer(Some(Observer { func: note, ctx: 0 }));
        let orig = d.mode();
        let old_fb = d.framebuffer();
        let m = d.set_mode(800, 600).expect("set_mode");
        assert_eq!((m.width, m.height, m.stride), (800, 600, 3200));
        assert_eq!(display::screen_size(), Some((800, 600)));
        let fb = d.framebuffer();
        assert_ne!(fb.phys_base(), old_fb.phys_base());
        fb.fill_rect(Rect::new(0, 0, 800, 600), 0x00336699);
        d.present(&[Rect::new(0, 0, 800, 600)]).expect("present");
        d.wait_presented();
        assert!(NOTES.load(Ordering::Relaxed) > 0, "observer not called");
        assert_eq!(d.set_mode(0, 10), Err(DisplayError::InvalidArgument));
        drop(old_fb);
        let m = d.set_mode(orig.width, orig.height).expect("restore mode");
        assert_eq!(m, orig);
        d.set_observer(None);
        assert_eq!(d.preferred_mode(), None);
        assert_eq!(super::gpu::device().unwrap().errors(), 0);
    }
);

ktest!(
    fn display_mode_set_with_fragmented_memory() {
        // The soak failure: after long uptime nearly all RAM was free, but long-lived pages were
        // scattered so that no free run was as large as the new framebuffer.
        let Some(d) = display::get().filter(|d| !d.fixed_mode()) else {
            kprint!("  no display with mode changes, skipped\n");
            return;
        };
        let orig = d.mode();
        let (w, h): (u32, u32) = if (orig.width, orig.height) == (1024, 768) {
            (1280, 800)
        } else {
            (1024, 768)
        };
        let pages = (w * h * 4).div_ceil(4096) as usize;
        // No free run above 16 pages (64 KiB): the framebuffer takes dozens of runs.
        const ORDER: usize = 5;
        let free0 = frame::stats().free_pages;
        let held = frame::fragment(ORDER);
        assert!(frame::fragmentation().1 < Some(ORDER));
        assert!(frame::stats().free_pages > free0 * 9 / 10);
        let t = Instant::now();
        let r = d.set_mode(w, h);
        let pieced_us = t.elapsed().as_micros();
        if d.name() != "virtio-gpu" {
            // ramfb needs one run (fw_cfg takes one address): it fails closed and the old mode
            // keeps working.
            assert_eq!(r, Err(DisplayError::NoMemory));
            drop(held);
            assert_eq!(d.mode(), orig);
            let full = Rect::new(0, 0, orig.width, orig.height);
            d.present(&[full]).expect("present after a failed mode set");
            return;
        }
        let m = r.expect("virtio-gpu mode set with fragmented free memory");
        assert_eq!((m.width, m.height), (w, h));
        drop(held);
        let fb = d.framebuffer();
        let runs: Vec<(PhysAddr, usize)> = fb.runs().collect();
        assert!(runs.len() >= pages >> ORDER, "{} runs", runs.len());
        assert_eq!(runs.iter().map(|r| r.1).sum::<usize>(), fb.page_count());
        assert!(fb.page_count() * 4096 >= fb.size_bytes());
        // Pages in run order; the kernel's linear view writes the pages the device and
        // userspace see.
        let mut i = 0;
        for &(pa, n) in &runs {
            for j in 0..n {
                assert_eq!(fb.page(i), pa.add(j * 4096));
                i += 1;
            }
        }
        // SAFETY: tests run alone; nothing else references the pixels.
        let px = unsafe { fb.pixels_mut() };
        for (k, p) in px.iter_mut().enumerate() {
            *p = pattern(k as u32 % w, k as u32 / w, 3);
        }
        // A private display object: the global one paces presents made through it.
        let o = crate::object::display::Display::new(d);
        let v = o
            .framebuffer_vmo(vibe_abi::display::CACHE_DEFAULT)
            .expect("vmo");
        assert_eq!(v.size(), fb.page_count() * 4096);
        for i in 0..fb.page_count() {
            let pa = v.page(i).expect("vmo page");
            assert_eq!(pa, fb.page(i));
            let first = pa.to_virt().as_ptr::<u32>();
            let k = i * 1024;
            if k < px.len() {
                // SAFETY: a framebuffer page, kept alive by `fb`, read through the direct map.
                let got = unsafe { first.read_volatile() };
                assert_eq!(got, pattern(k as u32 % w, k as u32 / w, 3), "page {}", i);
            }
        }
        drop((v, o));
        d.present(&[Rect::new(0, 0, w, h)]).expect("present");
        d.wait_presented();
        assert_eq!(super::gpu::device().unwrap().errors(), 0);
        drop(fb);
        let t = Instant::now();
        let back = d.set_mode(orig.width, orig.height).expect("restore mode");
        kprint!(
            "  mode set in {} runs: {} us (one run: {} us)\n",
            runs.len(),
            pieced_us,
            t.elapsed().as_micros()
        );
        assert_eq!(back, orig);
        assert_eq!(super::gpu::device().unwrap().errors(), 0);
    }
);

// --- block ------------------------------------------------------------------------------------

fn blk_byte(lba: u64, i: usize, salt: u8) -> u8 {
    (lba as u8).wrapping_mul(7) ^ (i as u8).wrapping_add(salt) ^ (lba >> 8) as u8
}

ktest!(
    fn blk_concurrent_write_read_verify() {
        let Some(dev) = block::find("vda") else {
            kprint!("  no vda, skipped\n");
            return;
        };
        let bs = dev.block_size();
        assert!(!dev.read_only());
        assert!(dev.num_blocks() >= 8192, "test disk too small");
        const THREADS: u64 = 4;
        const PER: u64 = 2048; // blocks per thread
        let handles: Vec<_> = (0..THREADS)
            .map(|t| {
                let dev = dev.clone();
                sched::spawn("blk-test", move || {
                    let base = t * PER;
                    let salt = t as u8 * 41;
                    // Write the region in requests of 1..=64 blocks.
                    let mut lba = base;
                    let mut n = 1 + t;
                    while lba < base + PER {
                        let cnt = n.min(base + PER - lba);
                        let mut buf = vec![0u8; cnt as usize * bs];
                        for (i, x) in buf.iter_mut().enumerate() {
                            *x = blk_byte(lba + (i / bs) as u64, i % bs, salt);
                        }
                        dev.write_blocks(lba, &buf).expect("write");
                        lba += cnt;
                        n = n % 64 + 7;
                    }
                    // Unaligned stack buffer (vmapped kernel stack: per-page translation).
                    let mut stack = [0u8; 2 * 512 + 3];
                    let sbuf = &mut stack[3..];
                    dev.read_blocks(base + 5, sbuf).expect("stack read");
                    for (i, x) in sbuf.iter().enumerate() {
                        assert_eq!(*x, blk_byte(base + 5 + (i / bs) as u64, i % bs, salt));
                    }
                    // Read back in different chunk sizes and verify.
                    let mut lba = base;
                    while lba < base + PER {
                        let cnt = 100.min(base + PER - lba);
                        let mut buf = vec![0u8; cnt as usize * bs];
                        dev.read_blocks(lba, &mut buf).expect("read");
                        for (i, x) in buf.iter().enumerate() {
                            let want = blk_byte(lba + (i / bs) as u64, i % bs, salt);
                            assert_eq!(*x, want, "mismatch at lba {} byte {}", lba, i);
                        }
                        lba += cnt;
                    }
                })
                .expect("spawn")
            })
            .collect();
        for h in handles {
            assert_eq!(h.join(), 0);
        }
        dev.flush().expect("flush");
        // Sequential throughput with 256 KiB requests on a heap buffer.
        let mib = 8usize;
        let chunk = 256 * 1024;
        let mut buf = vec![0x5au8; chunk];
        let blocks = (chunk / bs) as u64;
        let t = Instant::now();
        for i in 0..(mib * 4) as u64 {
            dev.write_blocks(i * blocks, &buf).expect("seq write");
        }
        dev.flush().expect("flush");
        let w_us = t.elapsed().as_micros().max(1);
        let t = Instant::now();
        for i in 0..(mib * 4) as u64 {
            dev.read_blocks(i * blocks, &mut buf).expect("seq read");
        }
        let r_us = t.elapsed().as_micros().max(1);
        assert!(buf.iter().all(|&x| x == 0x5a));
        // 4 KiB random-ish reads: per-request latency.
        let mut small = vec![0u8; 4096];
        let t = Instant::now();
        for i in 0..256u64 {
            dev.read_blocks((i * 977) % (dev.num_blocks() - 8), &mut small)
                .expect("4k read");
        }
        let lat = t.elapsed().as_micros() / 256;
        kprint!(
            "  seq write {} MiB/s, seq read {} MiB/s (256 KiB requests), 4 KiB read {} us\n",
            mib as u128 * 1_000_000 / w_us,
            mib as u128 * 1_000_000 / r_us,
            lat
        );
    }
);

ktest!(
    fn blk_errors_and_read_only() {
        let Some(dev) = block::find("vda") else {
            kprint!("  no vda, skipped\n");
            return;
        };
        let bs = dev.block_size();
        let n = dev.num_blocks();
        let mut buf = vec![0u8; 2 * bs];
        assert_eq!(
            dev.read_blocks(n, &mut buf[..bs]),
            Err(BlockError::OutOfRange)
        );
        assert_eq!(
            dev.read_blocks(n - 1, &mut buf),
            Err(BlockError::OutOfRange)
        );
        assert_eq!(
            dev.write_blocks(u64::MAX, &buf),
            Err(BlockError::OutOfRange)
        );
        assert_eq!(
            dev.read_blocks(0, &mut buf[..bs - 1]),
            Err(BlockError::Unaligned)
        );
        dev.read_blocks(n - 2, &mut buf).expect("last blocks");
        dev.read_blocks(0, &mut buf[..0]).expect("empty read");
        let Some(ro) = block::find("vdb") else {
            kprint!("  no vdb, read-only part skipped\n");
            return;
        };
        assert!(ro.read_only());
        let mut data = vec![0u8; ro.num_blocks() as usize * ro.block_size()];
        ro.read_blocks(0, &mut data).expect("read ro disk");
        for (i, x) in data.iter().enumerate() {
            let i = i as u64;
            assert_eq!(
                *x,
                (i.wrapping_mul(31) ^ (i >> 9)) as u8,
                "ro pattern at {}",
                i
            );
        }
        assert_eq!(ro.write_blocks(0, &data[..512]), Err(BlockError::ReadOnly));
        ro.flush().expect("flush ro");
    }
);

// --- input ------------------------------------------------------------------------------------

ktest!(
    fn input_devices_and_scaling() {
        let devs = input::devices();
        let Some(tab) = devs.iter().find(|d| d.kind == DeviceKind::Tablet) else {
            kprint!("  no tablet, skipped\n");
            return;
        };
        let kbd = devs
            .iter()
            .find(|d| d.kind == DeviceKind::Keyboard)
            .expect("keyboard");
        assert!(kbd.keys > 100, "keyboard reports {} keys", kbd.keys);
        assert!(!kbd.name.is_empty() && !kbd.name.contains('\0'));
        let (x, y) = (tab.abs[0].expect("ABS_X"), tab.abs[1].expect("ABS_Y"));
        assert_eq!((x.min, x.max, y.min, y.max), (0, 0x7fff, 0, 0x7fff));
        // QEMU encodes pixel p of an n-pixel axis as p * 0x7fff / n; we must get p back.
        for n in [640u32, 800, 1024, 1280, 1920, 2560] {
            for p in 0..n {
                let raw = (p as u64 * 0x7fff / n as u64) as i32;
                assert_eq!(input::scale_abs(raw, &x, n), p as i32, "n={} p={}", n, p);
            }
            assert_eq!(input::scale_abs(0x7fff, &x, n), n as i32 - 1);
            assert_eq!(input::scale_abs(-5, &x, n), 0);
        }
        let flat = AbsInfo::default();
        assert_eq!(
            input::scale_abs(17, &flat, 100),
            17,
            "degenerate range passes through"
        );
    }
);

ktest!(
    fn input_queue_order_overflow_and_wakeup() {
        let q = input::subscribe();
        let ev = |code: u16, value: i32| InputEvent {
            time_ns: 1,
            device: 0,
            kind: DeviceKind::Keyboard as u8,
            ev_type: ev::EV_KEY,
            code,
            _reserved: 0,
            value,
            raw: value,
        };
        assert!(!q.is_readable());
        // A reader thread blocks until events arrive.
        let q2 = q.clone();
        let reader = sched::spawn("input-reader", move || {
            let mut out = [InputEvent::default(); 4];
            let n = q2.read(&mut out);
            assert!(n >= 1);
            assert_eq!(out[0].code, 1);
        })
        .expect("spawn");
        sched::sleep(core::time::Duration::from_millis(2));
        input::publish(&[ev(1, 1)]);
        assert_eq!(reader.join(), 0);
        // Order preserved; overflow drops new events and reports SYN_DROPPED later.
        let batch: Vec<InputEvent> = (0..300).map(|i| ev(i as u16, i)).collect();
        for _ in 0..4 {
            input::publish(&batch); // 1200 > capacity 1024
        }
        assert!(q.dropped() > 0);
        let mut out = vec![InputEvent::default(); 2048];
        let n = q.try_read(&mut out);
        assert_eq!(n, 1024);
        for (i, e) in out[..n].iter().enumerate() {
            assert_eq!(e.code as usize, i % 300);
        }
        input::publish(&[ev(9, 9)]);
        let n = q.try_read(&mut out);
        assert_eq!(n, 2);
        assert_eq!((out[0].ev_type, out[0].code), (ev::EV_SYN, ev::SYN_DROPPED));
        assert_eq!(out[1].code, 9);
        input::unsubscribe(&q);
        assert_eq!(Arc::strong_count(&q), 1);
    }
);

// --- rng --------------------------------------------------------------------------------------

ktest!(
    fn rng_fill() {
        if !entropy::available() {
            kprint!("  no rng, skipped\n");
            return;
        }
        let mut a = [0u8; 600];
        let mut b = [0u8; 64];
        assert_eq!(entropy::fill(&mut a), 600);
        assert_eq!(entropy::fill(&mut b), 64);
        assert!(a.iter().any(|&x| x != 0) && a[..64] != b);
    }
);

// --- transports against fake register files ------------------------------------------------

/// Plain memory standing in for a device's registers: what the driver writes stays, so the
/// test checks the final register state (the real devices are exercised by the tests below).
fn fake_regs(len: usize) -> (&'static DmaBuf, MmioRegion) {
    let mem: &'static DmaBuf = super::leak(DmaBuf::new(len).expect("dma"));
    // SAFETY: `mem` is leaked kernel RAM, mapped for the kernel's lifetime; byte/half/word
    // accesses to normal memory are fine.
    let r = unsafe { MmioRegion::from_raw(mem.va(0), len) };
    (mem, r)
}

const NO_IRQ: IrqSpec = IrqSpec {
    intid: 1019,
    trigger: Trigger::Level,
};

ktest!(
    fn transport_mmio_fake_device() {
        let (m, regs) = fake_regs(0x200);
        assert!(matches!(
            MmioTransport::from_regs(regs, NO_IRQ, 0),
            Err(super::VirtioError::NotVirtio)
        ));
        m.write::<u32>(0x000, 0x7472_6976);
        m.write::<u32>(0x004, 2);
        m.write::<u32>(0x008, 4);
        // Every feature window reads 1: bit 0 and VERSION_1 (bit 32).
        m.write::<u32>(0x010, 1);
        m.write::<u32>(0x034, 64);
        m.write::<u32>(0x100, 0xdead_beef);
        let mut t = MmioTransport::from_regs(regs, NO_IRQ, 0)
            .expect("probe")
            .expect("device");
        assert_eq!(t.device_id(), 4);
        assert_eq!(t.negotiate(feature::RING_EVENT_IDX), Ok(feature::VERSION_1));
        assert_eq!(
            m.read::<u32>(0x070),
            1 | 2 | 8,
            "ACKNOWLEDGE|DRIVER|FEATURES_OK"
        );
        assert_eq!(m.read::<u32>(0x020), 1, "driver features, high word");
        let q0 = t.setup_queue(0, 256).expect("queue 0");
        assert_eq!(q0.size(), 64, "device maximum wins");
        assert_eq!(m.read::<u32>(0x038), 64);
        assert_eq!(m.read::<u32>(0x080) as u64, q0.desc_pa() & 0xffff_ffff);
        assert_eq!(m.read::<u32>(0x094) as u64, q0.avail_pa() >> 32);
        assert_eq!(m.read::<u32>(0x0a0) as u64, q0.used_pa() & 0xffff_ffff);
        assert_eq!(m.read::<u32>(0x044), 1, "queue ready");
        assert_eq!(
            t.setup_queue(0, 8).err(),
            Some(super::VirtioError::QueueUnavailable),
            "a live queue is not set up twice"
        );
        m.write::<u32>(0x044, 0);
        let q1 = t.setup_queue(1, 4).expect("queue 1");
        assert_eq!(q1.size(), 4);
        q1.add(&[b(0x1000, 4, false)], 0).expect("add");
        assert!(q1.kick());
        assert_eq!(m.read::<u32>(0x050), 1, "QueueNotify = queue index");
        t.driver_ok();
        assert_eq!(m.read::<u32>(0x070) & 4, 4);
        assert_eq!(t.config_read32(0), 0xdead_beef);
        assert_eq!(
            t.config_read16(0x100),
            0,
            "beyond the config window: zero, no fault"
        );
        drop((q0, q1));
        drop(t);
        assert_eq!(
            m.read::<u32>(0x070),
            0,
            "dropping a transport resets the device"
        );
    }
);

static FAKE_ACK: AtomicU64 = AtomicU64::new(0);

fn fake_handler(_intid: u32, ctx: usize) {
    // SAFETY: the test passes a leaked `Transport`.
    let t: &Transport = unsafe { super::irq_ctx(ctx) };
    FAKE_ACK.store(t.ack_interrupt() as u64 | 1 << 32, Ordering::Relaxed);
}

ktest!(
    fn transport_pci_fake_device() {
        let (cm, common) = fake_regs(0x40);
        let (nm, notify) = fake_regs(0x40);
        let (im, isr) = fake_regs(4);
        let (dm, dev) = fake_regs(0x10);
        cm.write::<u32>(0x04, 1); // device features: bit 0 and VERSION_1
        cm.write::<u16>(0x12, 2); // num_queues
        cm.write::<u16>(0x18, 128); // queue_size (max)
        cm.write::<u16>(0x1e, 3); // queue_notify_off
        dm.write::<u32>(0, 0x1234_5678);
        dm.write::<u32>(4, 0x9abc_def0);
        let mut t = PciTransport::from_regions(common, notify, 4, isr, Some(dev), 1, NO_IRQ);
        assert_eq!(t.negotiate(0), Ok(feature::VERSION_1));
        assert_eq!(cm.read::<u8>(0x14), 1 | 2 | 8);
        assert_eq!(t.config_read64(0), 0x9abc_def0_1234_5678);
        assert_eq!(t.config_read32(0x10), 0, "past the device config: zero");
        let q = t.setup_queue(1, 64).expect("queue 1");
        assert_eq!(
            (q.size(), cm.read::<u16>(0x16), cm.read::<u16>(0x18)),
            (64, 1, 64)
        );
        let lohi = |off| cm.read::<u32>(off) as u64 | (cm.read::<u32>(off + 4) as u64) << 32;
        assert_eq!(lohi(0x20), q.desc_pa());
        assert_eq!(lohi(0x28), q.avail_pa());
        assert_eq!(lohi(0x30), q.used_pa());
        assert_eq!(cm.read::<u16>(0x1c), 1, "queue enabled");
        q.add(&[b(0x1000, 4, false)], 0).expect("add");
        q.kick();
        // queue_notify_off 3 x notify_off_multiplier 4: a 16-bit store at 12.
        assert_eq!(nm.read::<u32>(12), 1);
        assert_eq!(
            nm.read::<u32>(8) | nm.read::<u32>(16),
            0,
            "nothing else written"
        );
        // Hostile notify offset, queue beyond num_queues: refused.
        cm.write::<u16>(0x1c, 0);
        cm.write::<u16>(0x1e, 0xffff);
        assert_eq!(
            t.setup_queue(0, 8).err(),
            Some(super::VirtioError::QueueUnavailable)
        );
        assert_eq!(
            t.setup_queue(2, 8).err(),
            Some(super::VirtioError::QueueUnavailable)
        );
        drop(q);
        // INTx on a shared line: the trampoline reads the ISR; zero means another device's.
        let t: &'static Transport = super::leak(t);
        let super::transport::Bus::Pci(p) = &t.bus else {
            unreachable!()
        };
        let tr = |cause| {
            super::leak(super::pci::Trampoline {
                t: p,
                handler: fake_handler,
                ctx: t as *const Transport as usize,
                cause,
            }) as *const super::pci::Trampoline as usize
        };
        let intx = tr(0);
        FAKE_ACK.store(0, Ordering::Relaxed);
        super::pci::trampoline(40, intx);
        assert_eq!(
            FAKE_ACK.load(Ordering::Relaxed),
            0,
            "not ours: handler not called"
        );
        im.write::<u8>(0, 3);
        super::pci::trampoline(40, intx);
        assert_eq!(
            FAKE_ACK.load(Ordering::Relaxed),
            1 << 32 | 3,
            "used + config"
        );
        // MSI-X style vectors carry their cause; the ISR is not read.
        super::pci::trampoline(81, tr(super::transport::INT_USED_BUFFER));
        assert_eq!(FAKE_ACK.load(Ordering::Relaxed), 1 << 32 | 1);
        assert_eq!(t.ack_interrupt(), 0, "taken");
    }
);

ktest!(
    fn display_virtio_gpu_wins_over_firmware_framebuffer() {
        // Under UEFI the device tree may carry a GOP `simple-framebuffer` while a virtio-gpu
        // (either bus) is present: the kernel drives the GPU itself (it resets the device, so
        // a firmware framebuffer tied to it would be dead) and the firmware one goes unused.
        if super::gpu::device().is_none() || !display::wanted("virtio") {
            kprint!("  no virtio-gpu, skipped\n");
            return;
        }
        let fw = crate::dtb::get()
            .find_compatible("simple-framebuffer")
            .next()
            .is_some();
        assert_eq!(display::get().map(|d| d.name()), Some("virtio-gpu"));
        kprint!(
            "  firmware framebuffer {}\n",
            if fw { "present, not used" } else { "absent" }
        );
    }
);
