//! Display, input queue and wall-clock syscalls: behaviour, rights, ownership hand-over and
//! hostile arguments. init lends the suite duplicates of its display and input handles.

use alloc::vec;
use alloc::vec::Vec;

use vibe_rt::abi::{
    DisplayRect, EXIT_FAULT, EXIT_PANIC, InputDeviceInfo, InputEvent, display as dabi,
    input as iabi, rights, signals, sys as nr,
};
use vibe_rt::display::{Display, Rect};
use vibe_rt::error::Error;
use vibe_rt::input::InputQueue;
use vibe_rt::sync::Once;
use vibe_rt::time::{DateTime, Duration, Instant};
use vibe_rt::vmo::{self, Vmo};
use vibe_rt::{AsHandle, Handle, sys};

use crate::{Test, check, check_eq, child, err, raw};

pub static TESTS: &[Test] = &[
    Test {
        name: "display::info",
        f: info,
    },
    Test {
        name: "display::present_pacing",
        f: present_pacing,
    },
    Test {
        name: "display::rights",
        f: rights_enforced,
    },
    Test {
        name: "display::cursor_and_tracking",
        f: cursor_and_tracking,
    },
    Test {
        name: "display::controller_death_resets",
        f: controller_death_resets,
    },
    Test {
        name: "display::mode_change",
        f: mode_change,
    },
    Test {
        name: "display::hostile_args",
        f: hostile_args,
    },
    Test {
        name: "display::fuzz_children",
        f: fuzz_children,
    },
    Test {
        name: "input::queue_and_devices",
        f: input_queue,
    },
    Test {
        name: "time::wall_clock",
        f: wall_clock,
    },
];

struct Devices {
    display: Option<Display>,
    input: Option<InputQueue>,
}

static DEVICES: Once<Devices> = Once::new();

/// Takes the display/input startup handles (call once, early in `main`).
pub fn init() {
    DEVICES.get_or_init(|| Devices {
        display: Display::take_startup(),
        input: InputQueue::take_startup(),
    });
}

pub(crate) fn display() -> Option<&'static Display> {
    let d = DEVICES.get().and_then(|d| d.display.as_ref());
    if d.is_none() {
        vibe_rt::println!("  (no display handle: skipped)");
    }
    d
}

pub(crate) fn input() -> Option<&'static InputQueue> {
    let q = DEVICES.get().and_then(|d| d.input.as_ref());
    if q.is_none() {
        vibe_rt::println!("  (no input handle: skipped)");
    }
    q
}

fn h(x: &impl AsHandle) -> u64 {
    x.raw() as u64
}

/// The cursor state bits of `DisplayInfo::flags` (the others describe the device).
fn cursor_state(flags: u32) -> u32 {
    flags & (dabi::FLAG_CURSOR_VISIBLE | dabi::FLAG_CURSOR_TRACKING)
}

/// True (after checking the clean refusals) if the display has no hardware cursor: a plain
/// framebuffer, where the compositor draws the pointer itself.
fn no_hw_cursor(d: &Display) -> bool {
    if d.info().unwrap().flags & dabi::FLAG_NO_HW_CURSOR == 0 {
        return false;
    }
    check_eq!(d.set_cursor(&arrow(), 0, 0).err(), Some(Error::UNSUPPORTED));
    check_eq!(d.track_cursor(true).err(), Some(Error::UNSUPPORTED));
    check!(!d.track_cursor(false).unwrap());
    d.move_cursor(10, 20).unwrap();
    let j = d.info().unwrap();
    check_eq!((j.cursor_x, j.cursor_y), (10, 20));
    d.hide_cursor().unwrap();
    check_eq!(cursor_state(d.info().unwrap().flags), 0);
    vibe_rt::println!("  (no hardware cursor: refusals checked, cursor tests skipped)");
    true
}

fn info() {
    let Some(d) = display() else { return };
    let i = d.info().unwrap();
    check!(
        i.width >= 320 && i.height >= 200,
        "mode {}x{}",
        i.width,
        i.height
    );
    check!(i.stride >= i.width * 4);
    check_eq!(i.format, dabi::FORMAT_XRGB8888);
    check!(i.fb_size >= i.stride as u64 * i.height as u64 && i.fb_size % 4096 == 0);
    check_eq!(i.refresh_mhz, 60_000);
    check!(i.mode_serial >= 1);
    check!(i.presented_seq <= i.submitted_seq || i.submitted_seq == 0);
    check!(i.cursor_x >= 0 && (i.cursor_x as u32) < i.width);
    let hi = d.as_handle().info().unwrap();
    check_eq!(hi.obj_type, vibe_rt::abi::obj::DISPLAY);
}

fn present_pacing() {
    let Some(d) = display() else { return };
    let mut fb = d.map_framebuffer().unwrap();
    let (w, hgt, stride) = (fb.width(), fb.height(), fb.stride());
    let vmo = d.framebuffer_vmo(dabi::CACHE_DEFAULT).unwrap();
    let vi = vmo.info().unwrap();
    check_eq!(vi.kind, 2);
    check_eq!(vi.size, d.info().unwrap().fb_size);
    let mut last = 0;
    for i in 0..30u32 {
        let r = Rect::new((i * 40) % (w - 64), (i * 17) % (hgt - 64), 64, 64);
        let px = fb.pixels();
        for y in r.y..r.y + r.h {
            for x in r.x..r.x + r.w {
                px[y as usize * stride + x as usize] = 0x0020_4060 + i;
            }
        }
        let seq = d.present(&[r]).unwrap();
        check!(seq > last, "seq {} after {}", seq, last);
        last = seq;
        d.wait_present_done(Some(Instant::after(Duration::from_secs(2))))
            .unwrap();
        check!(d.is_present_done());
        let inf = d.info().unwrap();
        check!(inf.presented_seq >= seq && inf.submitted_seq >= seq);
    }
    // Empty present: no new sequence number; offscreen/empty rects are ignored.
    check_eq!(d.present(&[]).unwrap(), last);
    check_eq!(
        d.present(&[Rect::new(w, 0, 10, 10), Rect::new(0, 0, 0, 5)])
            .unwrap(),
        last
    );
    // Huge rects are clipped; more than RECTS_MAX are split by vibe-rt.
    let s = d
        .present(&[Rect::new(u32::MAX - 5, 3, u32::MAX, u32::MAX)])
        .unwrap();
    check_eq!(s, last);
    let many: Vec<Rect> = (0..dabi::RECTS_MAX as u32 + 10)
        .map(|i| Rect::new(i * 7 % w, i * 5 % hgt, 9, 9))
        .collect();
    let s = d.present(&many).unwrap();
    check!(s >= last + 2);
    d.wait_present_done(Some(Instant::after(Duration::from_secs(2))))
        .unwrap();
    // A full-screen frame too.
    fb.pixels().fill(0x0010_1820);
    let s = d.present(&[Rect::new(0, 0, w, hgt)]).unwrap();
    d.wait_present_done(Some(Instant::after(Duration::from_secs(2))))
        .unwrap();
    check!(d.info().unwrap().presented_seq >= s);
}

fn rights_enforced() {
    let Some(d) = display() else { return };
    let ro = d.duplicate(rights::BASIC | rights::READ).unwrap();
    check!(ro.info().is_ok());
    check_eq!(
        ro.present(&[Rect::new(0, 0, 8, 8)]).err(),
        Some(Error::ACCESS)
    );
    let img = vec![0u32; 64 * 64];
    check_eq!(ro.set_cursor(&img, 0, 0).err(), Some(Error::ACCESS));
    check_eq!(ro.move_cursor(1, 1).err(), Some(Error::ACCESS));
    check_eq!(ro.hide_cursor().err(), Some(Error::ACCESS));
    check_eq!(ro.track_cursor(true).err(), Some(Error::ACCESS));
    check_eq!(ro.set_mode(640, 480).err(), Some(Error::ACCESS));
    check_eq!(ro.framebuffer_vmo(0).err(), Some(Error::ACCESS));
    // Without WAIT nothing can be waited on.
    let nowait = d.duplicate(rights::READ).unwrap();
    check_eq!(
        nowait
            .as_handle()
            .wait(signals::PRESENT_DONE, Some(Instant::now()))
            .err(),
        Some(Error::ACCESS)
    );
    // MAP without WRITE: a read-only framebuffer.
    let rm = d
        .duplicate(rights::BASIC | rights::READ | rights::MAP)
        .unwrap();
    let v = rm.framebuffer_vmo(0).unwrap();
    let vr = v.as_handle().info().unwrap().rights;
    check_eq!(vr & rights::WRITE, 0);
    check_eq!(
        v.map(0, 4096, vmo::READ | vmo::WRITE).err(),
        Some(Error::ACCESS)
    );
    let m = v.map(0, 4096, vmo::READ).unwrap();
    check_eq!(m.len(), 4096);
    check_eq!(
        v.map(0, 4096, vmo::READ | vmo::EXEC).err(),
        Some(Error::ACCESS)
    );
    // WRITE without MANAGE: may draw but not change the mode.
    let wr = d
        .duplicate(rights::BASIC | rights::READ | rights::WRITE | rights::MAP)
        .unwrap();
    check_eq!(wr.set_mode(640, 480).err(), Some(Error::ACCESS));
    check!(wr.present(&[Rect::new(0, 0, 8, 8)]).is_ok());
    // Rights can only shrink.
    check_eq!(
        ro.duplicate(rights::READ | rights::WRITE).err(),
        Some(Error::INVALID)
    );
    // Input queue: READ needed to read, display calls on it are WRONG_TYPE.
    if let Some(q) = input() {
        let nq = q.duplicate(rights::BASIC).unwrap();
        let mut ev = [InputEvent::default(); 4];
        check_eq!(
            sys::input_read(nq.raw(), &mut ev).err(),
            Some(Error::ACCESS)
        );
        check_eq!(
            raw(nr::DISPLAY_INFO, [h(q), 0, 0, 0, 0, 0]),
            err(Error::WRONG_TYPE.0)
        );
        check_eq!(
            raw(nr::INPUT_READ, [h(d), 0, 1, 0, 0, 0]),
            err(Error::WRONG_TYPE.0)
        );
    }
    // Other objects and stale handles.
    let other = Vmo::create(4096).unwrap();
    for n in [
        nr::DISPLAY_INFO,
        nr::DISPLAY_FRAMEBUFFER,
        nr::DISPLAY_PRESENT,
        nr::DISPLAY_SET_CURSOR,
        nr::DISPLAY_MOVE_CURSOR,
        nr::DISPLAY_HIDE_CURSOR,
        nr::DISPLAY_TRACK_CURSOR,
        nr::DISPLAY_SET_MODE,
        nr::INPUT_READ,
        nr::INPUT_DEVICES,
        nr::INPUT_INFO,
    ] {
        check_eq!(raw(n, [h(&other), 0, 0, 0, 0, 0]), err(Error::WRONG_TYPE.0));
        for bad in [0u64, 0x7777, u64::MAX, 1 << 32] {
            check_eq!(raw(n, [bad, 0, 0, 0, 0, 0]), err(Error::BAD_HANDLE.0));
        }
    }
}

/// A white arrow with a black outline, hotspot at the tip.
pub fn arrow() -> Vec<u32> {
    let n = dabi::CURSOR_SIZE as usize;
    let mut img = vec![0u32; n * n];
    for y in 0..18usize {
        for x in 0..=y.min(11) {
            let edge = x == 0 || x == y.min(11) || y == 17;
            img[y * n + x] = if edge { 0xff00_0000 } else { 0xffff_ffff };
        }
    }
    img
}

fn cursor_and_tracking() {
    let Some(d) = display() else { return };
    if no_hw_cursor(d) {
        return;
    }
    let i = d.info().unwrap();
    d.set_cursor(&arrow(), 0, 0).unwrap();
    check_eq!(
        d.info().unwrap().flags & dabi::FLAG_CURSOR_VISIBLE,
        dabi::FLAG_CURSOR_VISIBLE
    );
    d.move_cursor(10, 20).unwrap();
    let j = d.info().unwrap();
    check_eq!((j.cursor_x, j.cursor_y), (10, 20));
    d.move_cursor(-5, 1 << 30).unwrap();
    let j = d.info().unwrap();
    check_eq!((j.cursor_x, j.cursor_y), (0, i.height as i32 - 1));
    check!(!d.track_cursor(true).unwrap());
    check!(d.track_cursor(true).unwrap(), "already on");
    check_eq!(
        d.info().unwrap().flags & dabi::FLAG_CURSOR_TRACKING,
        dabi::FLAG_CURSOR_TRACKING
    );
    check!(d.track_cursor(false).unwrap());
    check!(!d.track_cursor(false).unwrap());
    d.hide_cursor().unwrap();
    check_eq!(cursor_state(d.info().unwrap().flags), 0);
    check_eq!(
        raw(nr::DISPLAY_TRACK_CURSOR, [h(d), 2, 0, 0, 0, 0]),
        err(Error::INVALID.0)
    );
}

/// Body of `child:display <how>`: takes the display, shows a cursor, enables tracking, then
/// exits (`exit`), blocks until killed (`hang`) or faults (`fault`).
pub fn display_child(how: &str) -> i32 {
    let Some(d) = Display::take_startup() else {
        return 3;
    };
    if d.set_cursor(&arrow(), 0, 0).is_err() || d.track_cursor(true).is_err() {
        return 4;
    }
    let mut fb = d.map_framebuffer().unwrap();
    fb.pixels()[..64].fill(0x00ff_0000);
    let _ = d.present(&[Rect::new(0, 0, 64, 1)]);
    match how {
        "hang" => loop {
            let _ = sys::object_wait_many(core::ptr::null_mut(), 0, u64::MAX);
        },
        "fault" => {
            // SAFETY: deliberately faults (null write) to die abnormally.
            unsafe { core::ptr::write_volatile(8 as *mut u32, 1) };
            5
        }
        _ => 0,
    }
}

fn controller_death_resets() {
    let Some(d) = display() else { return };
    if no_hw_cursor(d) {
        return;
    }
    for how in ["exit", "hang", "fault"] {
        let p = child(
            "display",
            &[how],
            vec![d.duplicate(rights::SAME).unwrap().into_handle()],
            None,
        );
        if how == "hang" {
            // Wait until it took over (cursor visible + tracking), then kill it.
            let t0 = Instant::now();
            while cursor_state(d.info().unwrap().flags)
                != dabi::FLAG_CURSOR_VISIBLE | dabi::FLAG_CURSOR_TRACKING
            {
                check!(
                    t0.elapsed() < Duration::from_secs(5),
                    "child never took over"
                );
                vibe_rt::time::sleep(Duration::from_millis(1));
            }
            p.kill().unwrap();
        }
        let code = p.wait().unwrap();
        match how {
            "exit" => check_eq!(code, 0),
            "hang" => check_eq!(code, vibe_rt::abi::EXIT_KILLED),
            _ => check_eq!(code, EXIT_FAULT),
        }
        // The kernel reset the cursor when the controller died; we can take over at once.
        check_eq!(cursor_state(d.info().unwrap().flags), 0);
        let s = d.present(&[Rect::new(0, 0, 64, 1)]).unwrap();
        d.wait_present_done(Some(Instant::after(Duration::from_secs(2))))
            .unwrap();
        check!(d.info().unwrap().presented_seq >= s);
    }
    // A process that merely holds a handle (never draws) does not reset anything on exit.
    d.set_cursor(&arrow(), 0, 0).unwrap();
    let p = child(
        "exit",
        &["0"],
        vec![d.duplicate(rights::SAME).unwrap().into_handle()],
        None,
    );
    check_eq!(p.wait().unwrap(), 0);
    check_eq!(
        d.info().unwrap().flags & dabi::FLAG_CURSOR_VISIBLE,
        dabi::FLAG_CURSOR_VISIBLE
    );
    d.hide_cursor().unwrap();
}

fn mode_change() {
    let Some(d) = display() else { return };
    let orig = d.info().unwrap();
    if orig.flags & dabi::FLAG_FIXED_MODE != 0 {
        check_eq!(d.set_mode(800, 600).err(), Some(Error::UNSUPPORTED));
        check_eq!(d.info().unwrap().mode_serial, orig.mode_serial);
        vibe_rt::println!("  (fixed mode: refusal checked, mode change skipped)");
        return;
    }
    let mut old = d.map_framebuffer().unwrap();
    d.set_mode(800, 600).unwrap();
    check!(d.as_handle().signals().unwrap() & signals::MODE_CHANGED != 0);
    let i = d.info().unwrap();
    check_eq!(d.as_handle().signals().unwrap() & signals::MODE_CHANGED, 0);
    check_eq!((i.width, i.height, i.stride), (800, 600, 3200));
    check_eq!(i.mode_serial, orig.mode_serial + 1);
    // The old mapping stays valid (its pages are kept alive), just no longer shown.
    old.pixels()[0] = 0x1234_5678;
    let last = old.pixels().len() - 1;
    old.pixels()[last] = 1;
    let mut fb = d.map_framebuffer().unwrap();
    check_eq!((fb.width(), fb.height()), (800, 600));
    check!(fb.mode_serial() != old.mode_serial());
    fb.pixels().fill(0x0030_3030);
    d.present(&[Rect::new(0, 0, 800, 600)]).unwrap();
    d.wait_present_done(Some(Instant::after(Duration::from_secs(2))))
        .unwrap();
    for (w, hh) in [(0, 600), (800, 0), (9000, 600), (800, 8193)] {
        check_eq!(d.set_mode(w, hh).err(), Some(Error::INVALID));
    }
    check_eq!(
        raw(nr::DISPLAY_SET_MODE, [h(d), 1 << 32, 600, 0, 0, 0]),
        err(Error::INVALID.0)
    );
    drop(fb);
    d.set_mode(orig.width, orig.height).unwrap();
    let i = d.info().unwrap();
    check_eq!((i.width, i.height), (orig.width, orig.height));
    check_eq!(i.mode_serial, orig.mode_serial + 2);
    drop(old);
}

const BAD_PTRS: &[u64] = &[
    0,
    8,
    0x1f_ffff,
    0x7000_0000_0000,
    0x7fff_ffff_fff0,
    0x8000_0000_0000,
    0xffff_0000_0000_0000,
    u64::MAX - 7,
];

fn hostile_args() {
    let Some(d) = display() else { return };
    let hd = h(d);
    // Every pointer argument.
    let mut calls: Vec<(u64, [u64; 6], usize)> = vec![
        (nr::DISPLAY_INFO, [hd, 0, 72, 0, 0, 0], 1),
        (nr::DISPLAY_PRESENT, [hd, 0, 1, 0, 0, 0], 1),
        (nr::DISPLAY_PRESENT, [hd, 0, 64, 0, 0, 0], 1),
        (nr::DISPLAY_SET_CURSOR, [hd, 0, 0, 0, 0, 0], 1),
    ];
    if let Some(q) = input() {
        let hq = h(q);
        calls.push((nr::INPUT_READ, [hq, 0, 1, 0, 0, 0], 1));
        calls.push((nr::INPUT_READ, [hq, 0, 1024, 0, 0, 0], 1));
        calls.push((nr::INPUT_DEVICES, [hq, 0, 4, 0, 0, 0], 1));
        calls.push((nr::INPUT_INFO, [hq, 0, 24, 0, 0, 0], 1));
    }
    for (n, args, idx) in &calls {
        for &p in BAD_PTRS {
            let mut a = *args;
            a[*idx] = p;
            check_eq!(raw(*n, a), err(Error::FAULT.0));
        }
    }
    // Output into read-only memory faults; input from it is fine.
    let ro = Vmo::create(8192).unwrap();
    let m = ro.map(0, 8192, vmo::READ).unwrap();
    let rop = m.addr() as u64;
    check_eq!(
        raw(nr::DISPLAY_INFO, [hd, rop, 72, 0, 0, 0]),
        err(Error::FAULT.0)
    );
    check!(
        raw(nr::DISPLAY_PRESENT, [hd, rop, 4, 0, 0, 0]) >= 0,
        "zero rects from RO memory"
    );
    if let Some(q) = input() {
        check_eq!(
            raw(nr::INPUT_READ, [h(q), rop, 8, 0, 0, 0]),
            err(Error::FAULT.0)
        );
        check_eq!(
            raw(nr::INPUT_DEVICES, [h(q), rop, 4, 0, 0, 0]),
            err(Error::FAULT.0)
        );
        // Buffer straddling the end of a mapping.
        check_eq!(
            raw(nr::INPUT_READ, [h(q), rop + 8192 - 24, 2, 0, 0, 0]),
            err(Error::FAULT.0)
        );
    }
    // Cursor image straddling the end of a mapping (needs 16 KiB).
    check_eq!(
        raw(nr::DISPLAY_SET_CURSOR, [hd, rop, 0, 0, 0, 0]),
        err(Error::FAULT.0)
    );
    // Sizes and ranges.
    let mut info = [0u8; 80];
    let ip = info.as_mut_ptr() as u64;
    check_eq!(
        raw(nr::DISPLAY_INFO, [hd, ip, 71, 0, 0, 0]),
        err(Error::BUFFER_TOO_SMALL.0)
    );
    check_eq!(raw(nr::DISPLAY_INFO, [hd, ip + 1, 72, 0, 0, 0]), 72);
    let rects = vec![DisplayRect::default(); dabi::RECTS_MAX + 1];
    let rp = rects.as_ptr() as u64;
    for n in [dabi::RECTS_MAX as u64 + 1, 1 << 40, u64::MAX] {
        check_eq!(
            raw(nr::DISPLAY_PRESENT, [hd, rp, n, 0, 0, 0]),
            err(Error::INVALID.0)
        );
    }
    check!(
        raw(
            nr::DISPLAY_PRESENT,
            [hd, rp, dabi::RECTS_MAX as u64, 0, 0, 0]
        ) >= 0
    );
    let img = arrow();
    let imgp = img.as_ptr() as u64;
    for (hx, hy) in [(64u64, 0u64), (0, 64), (u64::MAX, 0), (1 << 32, 0)] {
        check_eq!(
            raw(nr::DISPLAY_SET_CURSOR, [hd, imgp, hx, hy, 0, 0]),
            err(Error::INVALID.0)
        );
    }
    for cache in [3u64, 1 << 32, u64::MAX] {
        check_eq!(
            raw(nr::DISPLAY_FRAMEBUFFER, [hd, cache, 0, 0, 0, 0]),
            err(Error::INVALID.0)
        );
    }
    for x in [u64::MAX, 1 << 40, i32::MIN as u64] {
        check_eq!(raw(nr::DISPLAY_MOVE_CURSOR, [hd, x, x, 0, 0, 0]), 0);
    }
    if let Some(q) = input() {
        let hq = h(q);
        let mut evs = vec![InputEvent::default(); 4];
        let ep = evs.as_mut_ptr() as u64;
        for cap in [0u64, iabi::READ_MAX as u64 + 1, u64::MAX] {
            check_eq!(
                raw(nr::INPUT_READ, [hq, ep, cap, 0, 0, 0]),
                err(Error::INVALID.0)
            );
        }
        check_eq!(
            raw(nr::INPUT_INFO, [hq, ep, 23, 0, 0, 0]),
            err(Error::BUFFER_TOO_SMALL.0)
        );
        // Zero-capacity device query returns the count without writing.
        check!(raw(nr::INPUT_DEVICES, [hq, 0, 0, 0, 0, 0]) >= 2);
    }
    // Still healthy.
    check!(d.info().is_ok());
    d.hide_cursor().unwrap();
}

/// xorshift64*
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
}

/// Body of `child:fuzzgfx <seed>`: random display/input/clock syscalls with plausible and
/// hostile arguments, holding a display handle without `MANAGE`.
pub fn fuzz_child(seed: u64) -> i32 {
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let d = Display::take_startup();
    let q = InputQueue::take_startup();
    let scratch = Vmo::create(1 << 16).unwrap();
    let m = scratch.map(0, 1 << 16, vmo::READ | vmo::WRITE).unwrap();
    let base = m.addr() as u64;
    let handles = [
        d.as_ref().map_or(1, h),
        q.as_ref().map_or(1, h),
        h(&scratch),
        0x10001,
    ];
    let deadline = Instant::after(Duration::from_millis(150));
    while Instant::now() < deadline {
        let n = nr::DISPLAY_INFO + rng.next() % 28;
        let mut a = [0u64; 6];
        for slot in a.iter_mut() {
            *slot = match rng.next() % 7 {
                0 => 0,
                1 => rng.next(),
                2 => handles[(rng.next() % handles.len() as u64) as usize],
                3 => base + rng.next() % (1 << 16),
                4 => rng.next() % 4096,
                5 => BAD_PTRS[(rng.next() % BAD_PTRS.len() as u64) as usize],
                _ => rng.next() % 70,
            };
        }
        if rng.next().is_multiple_of(2) {
            a[0] = handles[0];
        }
        let _ = raw(n, a);
    }
    0
}

fn fuzz_children() {
    let Some(d) = display() else { return };
    let mut ps = Vec::new();
    for seed in 1..=8u64 {
        let mut hs: Vec<Handle> = vec![
            d.duplicate(rights::BASIC | rights::READ | rights::WRITE | rights::MAP)
                .unwrap()
                .into_handle(),
        ];
        if let Some(q) = input() {
            hs.push(q.duplicate(rights::SAME).unwrap().into_handle());
        }
        let s = alloc::format!("{}", seed * 104_729);
        ps.push(child("fuzzgfx", &[&s], hs, None));
    }
    for p in ps {
        let code = p.wait().unwrap();
        check!(
            code == 0 || code == EXIT_FAULT || code == EXIT_PANIC,
            "fuzz child exited with {}",
            code
        );
    }
    // Every fuzzer is gone: no cursor or tracking left behind, the display still works.
    let i = d.info().unwrap();
    check_eq!(cursor_state(i.flags), 0);
    check_eq!((i.width, i.height), (i.width.max(1), i.height.max(1)));
    let s = d.present(&[Rect::new(0, 0, i.width, i.height)]).unwrap();
    d.wait_present_done(Some(Instant::after(Duration::from_secs(2))))
        .unwrap();
    check!(d.info().unwrap().presented_seq >= s);
}

fn input_queue() {
    let Some(q) = input() else { return };
    let i = q.info().unwrap();
    check_eq!(i.capacity, iabi::QUEUE_CAPACITY as u32);
    check!(i.devices >= 2);
    let devs = q.devices().unwrap();
    check_eq!(devs.len(), i.devices as usize);
    let kb = devs.iter().find(|d| d.kind == iabi::KIND_KEYBOARD as u32);
    let tab = devs.iter().find(|d| d.kind == iabi::KIND_TABLET as u32);
    check!(kb.is_some() && tab.is_some(), "keyboard + tablet");
    let tab: &InputDeviceInfo = tab.unwrap();
    check!(tab.abs_x.valid == 1 && tab.abs_x.max > tab.abs_x.min);
    check!(!tab.name().is_empty());
    for (k, d) in devs.iter().enumerate() {
        check_eq!(d.id as usize, k);
    }
    // Nothing is injected during the suite: drain whatever is there, then the queue is empty
    // and a wait times out.
    let mut evs = [InputEvent::default(); 64];
    while q.read(&mut evs).unwrap() > 0 {}
    check_eq!(q.read(&mut evs).unwrap(), 0);
    check_eq!(
        sys::input_read(q.raw(), &mut evs).err(),
        Some(Error::SHOULD_WAIT)
    );
    check_eq!(
        q.as_handle()
            .wait(
                signals::READABLE,
                Some(Instant::after(Duration::from_millis(20)))
            )
            .err(),
        Some(Error::TIMED_OUT)
    );
    check_eq!(
        q.as_handle().info().unwrap().obj_type,
        vibe_rt::abi::obj::INPUT_QUEUE
    );
}

fn wall_clock() {
    check_eq!(
        DateTime::from_unix_ns(0),
        DateTime {
            year: 1970,
            month: 1,
            day: 1,
            weekday: 3,
            ..Default::default()
        }
    );
    let t = DateTime::from_unix_ns(1_700_000_000_123_456_789);
    check_eq!(
        (t.year, t.month, t.day, t.hour, t.minute, t.second),
        (2023, 11, 14, 22, 13, 20)
    );
    check_eq!(
        (t.nanosecond, t.weekday_name(), t.month_name()),
        (123_456_789, "Tue", "Nov")
    );
    check_eq!(DateTime::from_unix_ns(951_782_400 * 1_000_000_000).day, 29);
    let a = match vibe_rt::time::wall_clock_ns() {
        Ok(a) => a,
        Err(e) => {
            check_eq!(e, Error::UNSUPPORTED);
            return;
        }
    };
    let now = DateTime::from_unix_ns(a);
    check!(now.year >= 2024 && now.year < 2100, "year {}", now.year);
    let m0 = Instant::now();
    vibe_rt::time::sleep(Duration::from_millis(20));
    let b = vibe_rt::time::wall_clock_ns().unwrap();
    let mono = m0.elapsed().as_nanos() as u64;
    let wall = b.saturating_sub(a);
    check!(
        wall + 2_000_000 >= mono && wall < mono + 1_100_000_000,
        "wall advanced {} ns, monotonic {} ns",
        wall,
        mono
    );
    check_eq!(raw(nr::CLOCK_WALL, [1, 2, 3, 4, 5, 6]) > 0, true);
}
