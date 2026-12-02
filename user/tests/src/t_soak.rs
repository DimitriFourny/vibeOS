//! Long soak/stress runs from the kernel review. They only run when the kernel command line has
//! `soak=SECONDS` (each test runs that long), e.g.
//! `cargo xtask run --headless --smp 8 --timeout 900 --append "test=none utest=soak soak=120"`.
//! Every test ends by checking that processes, threads and memory return to their baseline.

use alloc::vec;
use alloc::vec::Vec;

use vibe_rt::abi::{EXIT_FAULT, EXIT_KILLED, EXIT_PANIC, rights, signals, sys as nr};
use vibe_rt::channel::Channel;
use vibe_rt::display::Rect;
use vibe_rt::error::Error;
use vibe_rt::process::{self, Process};
use vibe_rt::sync::Mutex;
use vibe_rt::time::{Duration, Instant};
use vibe_rt::vmo::{self, Vmo};
use vibe_rt::{AsHandle, Handle, println, sys, sysinfo, thread};

use crate::{Test, check, check_eq, raw};

pub static TESTS: &[Test] = &[
    Test {
        name: "soak::fuzz_storm",
        f: fuzz_storm,
    },
    Test {
        name: "soak::spawn_kill_storm",
        f: spawn_kill_storm,
    },
    Test {
        name: "soak::display_storm",
        f: display_storm,
    },
    Test {
        name: "soak::timer_storm",
        f: timer_storm,
    },
    Test {
        name: "soak::memory_pressure",
        f: memory_pressure,
    },
    Test {
        name: "soak::channel_cycle_storm",
        f: channel_cycle_storm,
    },
];

/// `soak=SECONDS` from the kernel command line (0: soak tests are skipped).
pub fn soak_secs() -> u64 {
    let Ok(c) = sysinfo::cmdline() else { return 0 };
    c.split_whitespace()
        .find_map(|t| t.strip_prefix("soak="))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// xorshift64*
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

pub struct Baseline {
    procs: u32,
    threads: u32,
    free: u64,
    heap: u64,
}

pub fn baseline() -> Baseline {
    let s = sysinfo::system().unwrap();
    Baseline {
        procs: s.process_count,
        threads: s.thread_count,
        free: crate::free_ram(),
        heap: s.kernel_heap,
    }
}

/// Waits (up to 2 s) for processes and threads to return to `b`, then checks memory.
pub fn settle(b: &Baseline, what: &str) {
    let t0 = Instant::now();
    let mut s = sysinfo::system().unwrap();
    while (s.process_count != b.procs || s.thread_count != b.threads)
        && t0.elapsed() < Duration::from_secs(2)
    {
        vibe_rt::time::sleep(Duration::from_millis(5));
        s = sysinfo::system().unwrap();
    }
    check_eq!(s.process_count, b.procs);
    check_eq!(s.thread_count, b.threads);
    // Free RAM comes back except for kernel heap growth (slab pages are kept) and page-table
    // pages of our own address space.
    let heap_grown = s.kernel_heap.saturating_sub(b.heap);
    let free = crate::free_ram();
    let lost = b.free.saturating_sub(free);
    println!(
        "  soak {}: free RAM {} -> {} KiB (lost {} KiB), kernel heap +{} KiB",
        what,
        b.free / 1024,
        free / 1024,
        lost / 1024,
        heap_grown / 1024
    );
    crate::mem_line(what);
    // Free memory stays in large blocks: kernel pages are packed into arenas (measured 89-94 %
    // in blocks of 4 MiB or more after the suite and every storm; 0-1 % before arenas).
    let (pct, _) = crate::large_free();
    check!(
        pct >= 70,
        "{}: only {} % of free memory in blocks of 4 MiB or more",
        what,
        pct
    );
    check!(
        lost <= heap_grown + 2 * 1024 * 1024,
        "{}: {} KiB of RAM not returned (heap +{} KiB)",
        what,
        lost / 1024,
        heap_grown / 1024
    );
    check!(
        heap_grown < 16 * 1024 * 1024,
        "{}: kernel heap grew {} KiB",
        what,
        heap_grown / 1024
    );
}

fn spawn_child(mode: &str, args: &[&str], hs: Vec<Handle>, cpu: Option<u32>) -> Option<Process> {
    let mut m = alloc::string::String::from("child:");
    m.push_str(mode);
    let mut cmd = process::Command::new("/bin/tests")
        .arg(&m)
        .args(args.iter().copied());
    for h in hs {
        cmd = cmd.handle(h);
    }
    if let Some(c) = cpu {
        cmd = cmd.cpu(c);
    }
    cmd.name(mode).spawn().ok()
}

fn ok_exit(code: i64) -> bool {
    code == 0 || code == EXIT_FAULT || code == EXIT_PANIC || code == EXIT_KILLED
}

// ---- fuzz storm ------------------------------------------------------------------------

const BAD: &[u64] = &[
    0,
    0xfff,
    0x1f_ffff,
    0x7000_0000_0000,
    0x7fff_ffff_fff0,
    0x8000_0000_0000,
    0xffff_0000_0000_0000,
    u64::MAX - 7,
];

fn fuzz_thread(seed: u64, ms: u64, handles: &[u64], base: u64) {
    let mut rng = Rng(seed | 1);
    let deadline = Instant::after(Duration::from_millis(ms));
    while Instant::now() < deadline {
        let n = if rng.below(4) == 0 {
            100 + rng.below(28)
        } else {
            rng.below(64)
        };
        let n = match n {
            nr::PROCESS_EXIT | nr::THREAD_EXIT | nr::DEBUG_WRITE | nr::SYS_POWEROFF => nr::NOP,
            x => x,
        };
        let mut a = [0u64; 6];
        for slot in a.iter_mut() {
            *slot = match rng.below(9) {
                0 => 0,
                1 => rng.next(),
                2 | 3 => handles[rng.below(handles.len() as u64) as usize],
                4 => base + rng.below(1 << 16),
                5 => rng.below(4096),
                6 => BAD[rng.below(BAD.len() as u64) as usize],
                7 => u64::MAX,
                _ => rng.below(64),
            };
        }
        match n {
            nr::OBJECT_WAIT_MANY => a[2] = sys::clock_get() + rng.below(200_000),
            nr::FUTEX_WAIT => a[2] = sys::clock_get() + rng.below(100_000),
            nr::PROCESS_SPAWN => a[0] = BAD[rng.below(4) as usize],
            // Mostly keep the fuzzer alive: random entry points and unmapping our own code
            // or stack end the run early.
            nr::THREAD_CREATE if rng.below(1 << 16) != 0 => continue,
            nr::VM_UNMAP | nr::VM_PROTECT if rng.below(16) != 0 => {
                a[0] = base + (rng.below(16) << 12);
                a[1] = rng.below(5) << 12;
            }
            nr::INPUT_READ | nr::FILE_READ if rng.below(2) == 0 => a[2] = rng.below(64),
            _ => {}
        }
        let _ = raw(n, a);
    }
}

/// `child:soakfuzz <seed> <ms>`: four threads of random syscalls (display/input included).
pub fn fuzz_child(args: &[&str]) -> i32 {
    let seed: u64 = args.first().and_then(|a| a.parse().ok()).unwrap_or(1);
    let ms: u64 = args.get(1).and_then(|a| a.parse().ok()).unwrap_or(300);
    let (a, b) = Channel::create().unwrap();
    let (c, d) = Channel::create().unwrap();
    let v = Vmo::create(1 << 16).unwrap();
    let t = sysinfo::Timer::create().unwrap();
    let f = vibe_rt::fs::File::open("/bin/init").unwrap();
    let mut hs: Vec<u64> = vec![
        a.raw() as u64,
        b.raw() as u64,
        c.raw() as u64,
        d.raw() as u64,
        v.raw() as u64,
        t.raw() as u64,
        f.raw() as u64,
        1,
        0x10001,
    ];
    for i in 0..4 {
        if let Some(h) = process::take_startup_handle(i) {
            hs.push(h.into_raw() as u64);
        }
    }
    let scratch = Vmo::create(1 << 16).unwrap();
    let m = scratch.map(0, 1 << 16, vmo::READ | vmo::WRITE).unwrap();
    let base = m.addr() as u64;
    let hs = alloc::sync::Arc::new(hs);
    let mut ts = Vec::new();
    for k in 1..4u64 {
        let hs = hs.clone();
        if let Ok(j) = thread::spawn(move || fuzz_thread(seed.wrapping_mul(k + 7), ms, &hs, base)) {
            ts.push(j);
        }
    }
    fuzz_thread(seed, ms, &hs, base);
    for j in ts {
        let _ = j.join();
    }
    core::hint::black_box((a, b, c, d, v, t, f, m));
    0
}

fn fuzz_storm() {
    let secs = soak_secs();
    if secs == 0 {
        return;
    }
    let d = crate::t_display::display();
    let q = crate::t_display::input();
    let mk_handles = || {
        let mut hs = Vec::new();
        if let Some(d) = d {
            hs.push(
                d.duplicate(rights::BASIC | rights::READ | rights::WRITE | rights::MAP)
                    .unwrap()
                    .into_handle(),
            );
        }
        if let Some(q) = q {
            hs.push(q.duplicate(rights::SAME).unwrap().into_handle());
        }
        hs
    };
    // Warm up once so slab growth from the first round does not count as a leak.
    let mut rng = Rng(0x5eed_0001);
    let warm = spawn_child("soakfuzz", &["77", "100"], mk_handles(), None).unwrap();
    let _ = warm.wait();
    let b = baseline();
    let n = (crate::cpus() * 2).max(4) as usize;
    let end = Instant::after(Duration::from_secs(secs));
    let mut kids: Vec<Process> = Vec::new();
    let (mut spawned, mut killed, mut faulted) = (0u64, 0u64, 0u64);
    while Instant::now() < end {
        while kids.len() < n {
            let seed = alloc::format!("{}", rng.next() >> 1);
            let ms = alloc::format!("{}", 50 + rng.below(400));
            if let Some(p) = spawn_child("soakfuzz", &[&seed, &ms], mk_handles(), None) {
                kids.push(p);
                spawned += 1;
            } else {
                break;
            }
        }
        vibe_rt::time::sleep(Duration::from_micros(rng.below(20_000)));
        if !kids.is_empty() && rng.below(3) == 0 {
            let i = rng.below(kids.len() as u64) as usize;
            let _ = kids[i].kill();
            killed += 1;
        }
        let mut i = 0;
        while i < kids.len() {
            match kids[i].try_wait() {
                Ok(Some(code)) => {
                    check!(ok_exit(code), "fuzz child exited with {}", code);
                    if code != 0 {
                        faulted += 1;
                    }
                    kids.swap_remove(i);
                }
                _ => i += 1,
            }
        }
    }
    for p in kids {
        let _ = p.kill();
        let code = p.wait().unwrap();
        check!(ok_exit(code), "fuzz child exited with {}", code);
    }
    println!(
        "  soak fuzz: {} children ({} killed, {} faulted/killed) in {} s",
        spawned, killed, faulted, secs
    );
    // The display may have been left with a hidden cursor / tracking: reset it.
    if let Some(d) = d {
        let _ = d.track_cursor(false);
        let _ = d.hide_cursor();
    }
    settle(&b, "fuzz");
}

// ---- spawn/kill storm ------------------------------------------------------------------

/// `child:soakhold`: gets a channel, VMOs and a timer; threads block in every kind of wait
/// and send handles back, until killed.
pub fn hold_child() -> i32 {
    let ch = Channel::from_handle(process::take_startup_handle(0).expect("channel"));
    let futex = alloc::sync::Arc::new(core::sync::atomic::AtomicU32::new(0));
    let mut ts = Vec::new();
    for k in 0..3u32 {
        let ch2 = Channel::from_handle(ch.as_handle().duplicate(rights::SAME).unwrap());
        let futex = futex.clone();
        ts.push(thread::spawn(move || {
            let mut n = 0u32;
            loop {
                n += 1;
                match (k + n) % 4 {
                    0 => {
                        let v = Vmo::create(64 * 1024).unwrap();
                        let m = v.map(0, 64 * 1024, vmo::READ | vmo::WRITE).unwrap();
                        // SAFETY: inside our own RW mapping.
                        unsafe {
                            m.as_mut_ptr()
                                .add(4096 * (n as usize % 16))
                                .write_volatile(1)
                        };
                        let (a, b) = Channel::create().unwrap();
                        let _ = ch2.write(b"v", &mut vec![v.into_handle(), a.into_handle()]);
                        drop(b);
                    }
                    1 => {
                        let _ = sys::futex_wait(futex.as_ptr(), 0, sys::clock_get() + 2_000_000);
                    }
                    2 => {
                        let _ = ch2.as_handle().wait(
                            signals::READABLE,
                            Some(Instant::after(Duration::from_millis(3))),
                        );
                    }
                    _ => {
                        let t = sysinfo::Timer::create().unwrap();
                        let _ = t.set(Some(Instant::after(Duration::from_micros(500))));
                        let _ = t.as_handle().wait(signals::SIGNALED, None);
                    }
                }
            }
        }));
    }
    loop {
        let _ = sys::object_wait_many(core::ptr::null_mut(), 0, u64::MAX);
    }
}

fn spawn_kill_storm() {
    let secs = soak_secs();
    if secs == 0 {
        return;
    }
    let mut rng = Rng(0x5eed_0002);
    let round = |rng: &mut Rng| {
        let (a, b) = Channel::create().unwrap();
        let cpu = (rng.below(crate::cpus() as u64)) as u32;
        let Some(p) = spawn_child("soakhold", &[], vec![b.into_handle()], Some(cpu)) else {
            return;
        };
        vibe_rt::time::sleep(Duration::from_micros(rng.below(6000)));
        // Sometimes read a message (taking handles), sometimes leave them in flight.
        if rng.below(2) == 0 {
            let mut buf = Vec::new();
            let mut hs = Vec::new();
            let _ = a.read(&mut buf, &mut hs);
        }
        let _ = p.kill();
        if rng.below(2) == 0 {
            drop(a);
        }
        let code = p.wait().unwrap();
        check!(
            code == EXIT_KILLED || ok_exit(code),
            "hold child exited with {}",
            code
        );
    };
    round(&mut rng);
    let b = baseline();
    let end = Instant::after(Duration::from_secs(secs));
    let mut n = 0u64;
    // Several killers in parallel.
    let workers = crate::cpus().clamp(2, 4);
    let stop = alloc::sync::Arc::new(core::sync::atomic::AtomicBool::new(false));
    let mut js = Vec::new();
    for w in 1..workers {
        let stop = stop.clone();
        js.push(
            thread::spawn(move || {
                let mut rng = Rng(0x5eed_1000 + w as u64);
                let mut k = 0u64;
                while !stop.load(core::sync::atomic::Ordering::Relaxed) {
                    round(&mut rng);
                    k += 1;
                }
                k
            })
            .unwrap(),
        );
    }
    while Instant::now() < end {
        round(&mut rng);
        n += 1;
    }
    stop.store(true, core::sync::atomic::Ordering::Relaxed);
    for j in js {
        n += j.join().unwrap();
    }
    println!("  soak spawn/kill: {} rounds in {} s", n, secs);
    settle(&b, "spawn/kill");
}

// ---- display storm ---------------------------------------------------------------------

/// `child:soakctl`: becomes the display controller (present, cursor, tracking) in a loop.
pub fn controller_child() -> i32 {
    let Some(d) = vibe_rt::display::Display::take_startup() else {
        return 0;
    };
    let img = vec![0xff00_ff00u32; 64 * 64];
    let mut i = 0i32;
    loop {
        i = i.wrapping_add(1);
        let _ = d.track_cursor(i % 3 == 0);
        let _ = d.set_cursor(&img, (i % 64) as u32, 0);
        let _ = d.move_cursor(i % 700, i % 500);
        let _ = d.present(&[Rect::new(i as u32 % 200, 0, 64, 64)]);
        if i % 5 == 0 {
            let _ = d.hide_cursor();
        }
        if i % 7 == 0 {
            let _ = d.wait_present_done(Some(Instant::after(Duration::from_millis(5))));
        }
    }
}

fn display_storm() {
    let secs = soak_secs();
    if secs == 0 {
        return;
    }
    let Some(d) = crate::t_display::display() else {
        return;
    };
    let info0 = d.info().unwrap();
    let b = baseline();
    let end = Instant::after(Duration::from_secs(secs));
    let stop = alloc::sync::Arc::new(core::sync::atomic::AtomicBool::new(false));
    // Per role: operations; then mode sets that failed with NO_MEMORY while plenty of RAM was
    // free (fragmentation: the soak once failed so), and mode sets failing otherwise.
    let counts = alloc::sync::Arc::new(Mutex::new([0u64; 7]));
    let mut js = Vec::new();
    for role in 0..5usize {
        let stop = stop.clone();
        let counts = counts.clone();
        let dd = d.duplicate(rights::SAME).unwrap();
        js.push(
            thread::Builder::new()
                .cpu(role as u32 % crate::cpus())
                .spawn(move || {
                    let mut rng = Rng(0x5eed_2000 + role as u64);
                    let img = vec![0x8000_0080u32; 64 * 64];
                    let mut n = 0u64;
                    let (mut nomem, mut failed) = (0u64, 0u64);
                    while !stop.load(core::sync::atomic::Ordering::Relaxed) {
                        match role {
                            0 => {
                                let k = 1 + rng.below(20) as usize;
                                let rs: Vec<Rect> = (0..k)
                                    .map(|_| {
                                        Rect::new(
                                            rng.below(3000) as u32,
                                            rng.below(3000) as u32,
                                            rng.below(2000) as u32,
                                            rng.below(2000) as u32,
                                        )
                                    })
                                    .collect();
                                let _ = dd.present(&rs);
                            }
                            1 => {
                                let _ = dd.move_cursor(
                                    rng.next() as i32 % 5000,
                                    rng.next() as i32 % 5000,
                                );
                            }
                            2 => {
                                if rng.below(2) == 0 {
                                    let _ = dd.set_cursor(&img, rng.below(64) as u32, 3);
                                } else {
                                    let _ = dd.hide_cursor();
                                }
                            }
                            3 => {
                                let _ = dd.track_cursor(rng.below(2) == 0);
                                let _ = dd.info();
                            }
                            _ => {
                                // Mode changes, sometimes with the framebuffer mapped.
                                let sizes = [(640, 480), (800, 600), (1024, 768), (1280, 800)];
                                let (w, h) = sizes[rng.below(4) as usize];
                                let fb = if rng.below(2) == 0 {
                                    dd.map_framebuffer().ok()
                                } else {
                                    None
                                };
                                match dd.set_mode(w, h) {
                                    Ok(()) => {}
                                    Err(Error::NO_MEMORY) if plenty_free() => nomem += 1,
                                    Err(Error::NO_MEMORY) => {}
                                    Err(e) => {
                                        if failed == 0 {
                                            println!("  soak display: set_mode failed: {:?}", e);
                                        }
                                        failed += 1;
                                    }
                                }
                                if let Some(mut fb) = fb {
                                    let px = fb.pixels();
                                    if !px.is_empty() {
                                        px[0] = 0xffff_ffff;
                                    }
                                }
                                vibe_rt::time::sleep(Duration::from_millis(rng.below(30)));
                            }
                        }
                        n += 1;
                    }
                    let mut c = counts.lock();
                    c[role] = n;
                    c[5] += nomem;
                    c[6] += failed;
                })
                .unwrap(),
        );
    }
    // Controllers that die at random points.
    let mut rng = Rng(0x5eed_2100);
    let mut deaths = 0u64;
    while Instant::now() < end {
        let h = d
            .duplicate(rights::BASIC | rights::READ | rights::WRITE | rights::MAP)
            .unwrap()
            .into_handle();
        if let Some(p) = spawn_child("soakctl", &[], vec![h], None) {
            vibe_rt::time::sleep(Duration::from_micros(rng.below(30_000)));
            let _ = p.kill();
            let _ = p.wait();
            deaths += 1;
        }
    }
    stop.store(true, core::sync::atomic::Ordering::Relaxed);
    for j in js {
        j.join().unwrap();
    }
    let c = *counts.lock();
    println!(
        "  soak display: presents {}, moves {}, cursor sets {}, track/info {}, mode sets {} ({} out of memory with plenty free, {} failed otherwise), controller deaths {}",
        c[0], c[1], c[2], c[3], c[4], c[5], c[6], deaths
    );
    check!(
        c[5] == 0,
        "{} mode sets failed with NO_MEMORY while plenty of RAM was free",
        c[5]
    );
    check!(c[6] == 0, "{} mode sets failed", c[6]);
    let _ = d.track_cursor(false);
    let _ = d.hide_cursor();
    let fixed = info0.flags & vibe_rt::abi::display::FLAG_FIXED_MODE != 0;
    if !fixed && let Err(e) = d.set_mode(info0.width, info0.height) {
        let s = sysinfo::system().unwrap();
        check!(
            false,
            "restoring {}x{} failed: {:?} (free RAM {} KiB, kernel heap {} KiB)",
            info0.width,
            info0.height,
            e,
            s.free_ram / 1024,
            s.kernel_heap / 1024
        );
    }
    // Presents still complete.
    let _ = d.present(&[Rect::new(0, 0, 16, 16)]);
    check!(
        d.wait_present_done(Some(Instant::after(Duration::from_secs(2))))
            .is_ok(),
        "present never completed after the storm"
    );
    settle(&b, "display");
}

/// Far more free RAM than any mode needs: a mode set failing with NO_MEMORY now is a bug.
fn plenty_free() -> bool {
    sysinfo::system().is_ok_and(|s| s.free_ram >= 64 << 20)
}

// ---- timer storm -----------------------------------------------------------------------

fn timer_storm() {
    let secs = soak_secs();
    if secs == 0 {
        return;
    }
    let b = baseline();
    let end = Instant::after(Duration::from_secs(secs));
    let n = (crate::cpus() * 4).min(48);
    let mut js = Vec::new();
    for k in 0..n {
        js.push(
            thread::Builder::new()
                .cpu(k % crate::cpus())
                .spawn(move || {
                    let mut rng = Rng(0x5eed_3000 + k as u64);
                    let word = core::sync::atomic::AtomicU32::new(0);
                    let mut timers: Vec<sysinfo::Timer> = Vec::new();
                    let mut fired = 0u64;
                    let mut late = 0u64;
                    while Instant::now() < end {
                        match rng.below(6) {
                            0 if timers.len() < 16 => {
                                timers.push(sysinfo::Timer::create().unwrap())
                            }
                            1 if !timers.is_empty() => {
                                let i = rng.below(timers.len() as u64) as usize;
                                timers.swap_remove(i);
                            }
                            2 if !timers.is_empty() => {
                                let i = rng.below(timers.len() as u64) as usize;
                                let dl = match rng.below(4) {
                                    0 => None,
                                    1 => Some(Instant::from_nanos(1)),
                                    2 => {
                                        Some(Instant::after(Duration::from_micros(rng.below(500))))
                                    }
                                    _ => Some(Instant::after(Duration::from_secs(3600))),
                                };
                                let _ = timers[i].set(dl);
                            }
                            3 if !timers.is_empty() => {
                                let i = rng.below(timers.len() as u64) as usize;
                                let us = rng.below(800);
                                let t0 = Instant::now();
                                if timers[i]
                                    .as_handle()
                                    .wait(
                                        signals::SIGNALED,
                                        Some(Instant::after(Duration::from_micros(us))),
                                    )
                                    .is_ok()
                                {
                                    fired += 1;
                                } else if t0.elapsed() > Duration::from_millis(us / 1000 + 200) {
                                    late += 1;
                                }
                            }
                            4 => {
                                let _ = sys::futex_wait(
                                    word.as_ptr(),
                                    0,
                                    sys::clock_get() + rng.below(300_000),
                                );
                            }
                            _ => vibe_rt::time::sleep(Duration::from_micros(rng.below(300))),
                        }
                    }
                    (fired, late)
                })
                .unwrap(),
        );
    }
    let (mut fired, mut late) = (0, 0);
    for j in js {
        let (f, l) = j.join().unwrap();
        fired += f;
        late += l;
    }
    println!(
        "  soak timers: {} threads, {} timer waits satisfied, {} wakeups >200 ms late",
        n, fired, late
    );
    check_eq!(late, 0);
    settle(&b, "timers");
}

// ---- memory pressure -------------------------------------------------------------------

/// `child:soakeat <kind>`: consumes memory until the kernel says no, then waits to be killed.
pub fn eat_child(args: &[&str]) -> i32 {
    let kind = args.first().copied().unwrap_or("pages");
    let ready = Channel::from_handle(process::take_startup_handle(0).expect("channel"));
    let mut keep: Vec<Handle> = Vec::new();
    let mut maps = Vec::new();
    let mut n = 0u64;
    match kind {
        "pages" => {
            // Commit 4 MiB VMOs page by page; the fault that finds no memory kills us, so
            // report progress first.
            loop {
                let Ok(v) = Vmo::create(4 << 20) else { break };
                let Ok(m) = v.map(0, 4 << 20, vmo::READ | vmo::WRITE) else {
                    break;
                };
                let _ = ready.write(&n.to_le_bytes(), &mut Vec::new());
                for p in 0..1024 {
                    // SAFETY: inside our RW mapping.
                    unsafe { m.as_mut_ptr().add(p * 4096).write_volatile(1) };
                }
                n += 1;
                maps.push(m);
                keep.push(v.into_handle());
            }
        }
        _ => {
            // Kernel objects: channels and timers until a limit.
            loop {
                match Channel::create() {
                    Ok((a, b)) => {
                        keep.push(a.into_handle());
                        keep.push(b.into_handle());
                    }
                    Err(_) => break,
                }
                n += 1;
            }
        }
    }
    let _ = ready.write(&n.to_le_bytes(), &mut Vec::new());
    loop {
        let _ = sys::object_wait_many(core::ptr::null_mut(), 0, u64::MAX);
    }
}

fn memory_pressure() {
    let secs = soak_secs();
    if secs == 0 {
        return;
    }
    let b = baseline();
    let end = Instant::after(Duration::from_secs(secs));
    let mut rounds = 0;
    while Instant::now() < end {
        let mut kids = Vec::new();
        for i in 0..3 {
            let (a, c) = Channel::create().unwrap();
            let kind = if i == 2 { "objects" } else { "pages" };
            if let Some(p) = spawn_child("soakeat", &[kind], vec![c.into_handle()], None) {
                kids.push((p, a));
            }
        }
        // Let them run into the wall.
        vibe_rt::time::sleep(Duration::from_millis(300));
        let s = sysinfo::system().unwrap();
        check!(s.free_ram > 0);
        for (p, _a) in kids {
            let _ = p.kill();
            let code = p.wait().unwrap();
            check!(ok_exit(code), "eater exited with {}", code);
        }
        rounds += 1;
        // The kernel still works under the reserve: a small allocation succeeds.
        let v = Vmo::create(1 << 20).unwrap();
        let m = v.map(0, 1 << 20, vmo::READ | vmo::WRITE).unwrap();
        // SAFETY: inside our RW mapping.
        unsafe { m.as_mut_ptr().write_volatile(5) };
    }
    println!("  soak memory: {} exhaustion rounds", rounds);
    settle(&b, "memory");
}

// ---- channel cycles ----------------------------------------------------------------------

/// One process per CPU builds channel cycles of every shape at full speed (keeping some
/// alive through duplicates for a while) and is killed at a random moment, over and over:
/// the channel budget, the endpoint count and the kernel heap must come back.
fn channel_cycle_storm() {
    let secs = soak_secs();
    if secs == 0 {
        return;
    }
    let chans = crate::t_polish::settle_channels(crate::t_polish::chan_stats());
    let warm = spawn_child("polish.cyclestorm", &["3"], Vec::new(), None).unwrap();
    vibe_rt::time::sleep(Duration::from_millis(50));
    let _ = warm.kill();
    let _ = warm.wait();
    crate::t_polish::settle_channels(chans);
    let b = baseline();
    let mut rng = Rng(0x5eed_c7c1);
    let n = crate::cpus().max(2);
    let deadline = Instant::after(Duration::from_secs(secs));
    let mut rounds = 0u64;
    while Instant::now() < deadline {
        let kids: Vec<Process> = (0..n)
            .filter_map(|i| {
                let seed = alloc::format!("{}", rng.next() | 1);
                spawn_child("polish.cyclestorm", &[&seed], Vec::new(), Some(i))
            })
            .collect();
        vibe_rt::time::sleep(Duration::from_millis(20 + rng.below(200)));
        for k in &kids {
            let _ = k.kill();
        }
        for k in kids {
            let code = k.wait().unwrap();
            check!(code == EXIT_KILLED, "cyclestorm exited with {}", code);
        }
        rounds += 1;
    }
    let after = crate::t_polish::settle_channels(chans);
    println!(
        "  soak channel_cycle_storm: {} rounds, channel bytes {} -> {}, endpoints {} -> {}",
        rounds, chans.0, after.0, chans.1, after.1
    );
    check_eq!(after, chans);
    settle(&b, "channel_cycle_storm");
}
