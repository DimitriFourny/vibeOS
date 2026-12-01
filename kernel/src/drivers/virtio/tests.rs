//! Driver self-tests. `cargo xtask test` boots with a GPU, keyboard, tablet, rng, a scratch
//! disk (`vda`, 16 MiB, zeroed) and a read-only disk (`vdb`, 64 KiB of a known pattern); device
//! tests skip with a note when their device is absent.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering, fence};

use super::dma::DmaBuf;
use super::queue::{Buf, Virtqueue, VqError, need_event};
use crate::drivers::block::{self, BlockError};
use crate::drivers::display::{self, CURSOR_SIZE, DisplayError, Rect};
use crate::drivers::input::{self, AbsInfo, DeviceKind, InputEvent, ev};
use crate::drivers::{entropy, observer::Observer};
use crate::mm::PhysAddr;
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
