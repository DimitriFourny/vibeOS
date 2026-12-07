//! Basics: clock, console, handles, info, waiting, timers, futex, threads, sync, sysinfo.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use vibe_rt::abi::{
    self, HandleInfo, IRQ_CPUS_MAX, IRQ_NAME_MAX, IRQ_STATS_MAX, IrqStats, WaitItem, err as E,
    info, limits, obj, rights, signals, sys as nr,
};
use vibe_rt::channel::Channel;
use vibe_rt::handle::{wait_item, wait_many};
use vibe_rt::process::{self, Command};
use vibe_rt::session::capture;
use vibe_rt::sync::{Condvar, Mutex};
use vibe_rt::sysinfo::{self, Timer};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::vmo::Vmo;
use vibe_rt::{AsHandle, Error, sys, thread};

use crate::{Test, check, check_eq, err, raw};

pub static TESTS: &[Test] = &[
    Test {
        name: "basic::nop_clock",
        f: nop_clock,
    },
    Test {
        name: "basic::debug_write",
        f: debug_write,
    },
    Test {
        name: "basic::args_startup",
        f: args_startup,
    },
    Test {
        name: "basic::handle_close_dup_stale",
        f: handles,
    },
    Test {
        name: "basic::object_info",
        f: object_info,
    },
    Test {
        name: "basic::wait_many",
        f: wait_many_test,
    },
    Test {
        name: "basic::wait_cancel_on_close",
        f: wait_cancel_on_close,
    },
    Test {
        name: "basic::sleep_accuracy",
        f: sleep_accuracy,
    },
    Test {
        name: "basic::timer",
        f: timer,
    },
    Test {
        name: "basic::futex",
        f: futex,
    },
    Test {
        name: "basic::threads_join",
        f: threads_join,
    },
    Test {
        name: "basic::thread_limit",
        f: thread_limit,
    },
    Test {
        name: "basic::mutex_condvar",
        f: mutex_condvar,
    },
    Test {
        name: "basic::sysinfo",
        f: sysinfo_test,
    },
    Test {
        name: "basic::irq_stats",
        f: irq_stats_test,
    },
    Test {
        name: "basic::cpu_accounting",
        f: cpu_accounting,
    },
    Test {
        name: "basic::poweroff_denied",
        f: poweroff_denied,
    },
    Test {
        name: "basic::unknown_syscalls",
        f: unknown_syscalls,
    },
];

fn nop_clock() {
    check_eq!(sys::nop(), 0);
    let a = Instant::now();
    let b = Instant::now();
    check!(b >= a);
    check!(a.as_nanos() > 0);
}

fn debug_write() {
    check!(sys::debug_write(b"").is_ok());
    let big = alloc::vec![b'x'; limits::DEBUG_WRITE_MAX + 1];
    check_eq!(sys::debug_write(&big), Err(Error::INVALID));
    check_eq!(raw(nr::DEBUG_WRITE, [0, 10, 0, 0, 0, 0]), err(E::FAULT));
    check_eq!(
        raw(nr::DEBUG_WRITE, [0xffff_0000_0000_0000, 10, 0, 0, 0, 0]),
        err(E::FAULT)
    );
    check_eq!(
        raw(nr::DEBUG_WRITE, [0x7000_0000_0000, 10, 0, 0, 0, 0]),
        err(E::FAULT)
    );
    check_eq!(
        raw(nr::DEBUG_WRITE, [u64::MAX - 4, 10, 0, 0, 0, 0]),
        err(E::FAULT)
    );
}

fn args_startup() {
    let args: Vec<&str> = process::args().collect();
    check_eq!(args[0], "tests");
    check!(process::pid() != 0);
}

fn handles() {
    let v = Vmo::create(4096).unwrap();
    let h = v.as_handle();
    let i: HandleInfo = h.info().unwrap();
    check_eq!(i.obj_type, obj::VMO);
    check!(i.rights & rights::MAP != 0);
    // Duplicate: same object, subset rights.
    let d = h.duplicate(rights::SAME).unwrap();
    check_eq!(d.info().unwrap().koid, i.koid);
    let d2 = h.duplicate(rights::READ | rights::MAP).unwrap();
    check_eq!(d2.info().unwrap().rights, rights::READ | rights::MAP);
    // Cannot gain rights, cannot duplicate without DUPLICATE.
    check_eq!(d2.duplicate(rights::SAME), Err(Error::ACCESS));
    check_eq!(
        h.duplicate(rights::MANAGE | rights::READ),
        Err(Error::INVALID)
    );
    // Bad handle values.
    for bad in [0u64, 1, 0xffff, 0x7fff_ffff, 0xffff_ffff, 1 << 40, u64::MAX] {
        check_eq!(
            raw(nr::HANDLE_CLOSE, [bad, 0, 0, 0, 0, 0]),
            err(E::BAD_HANDLE)
        );
    }
    // Stale: closed handle values stay invalid even after the slot is reused.
    let stale = d.into_raw();
    check!(sys::handle_close(stale).is_ok());
    check_eq!(sys::handle_close(stale), Err(Error::BAD_HANDLE));
    let reuse = h.duplicate(rights::SAME).unwrap();
    check!(reuse.raw() != stale);
    check_eq!(sys::handle_close(stale), Err(Error::BAD_HANDLE));
    check_eq!(reuse.info().unwrap().koid, i.koid);
}

fn object_info() {
    let v = Vmo::create(4096).unwrap();
    let r = v.as_handle().raw();
    let mut buf = [0u8; 128];
    // Wrong topic for the type, unknown topic, too small, bad pointer.
    check_eq!(
        sys::object_info(r, info::PROCESS, buf.as_mut_ptr(), buf.len()),
        Err(Error::WRONG_TYPE)
    );
    check_eq!(
        sys::object_info(r, 999, buf.as_mut_ptr(), buf.len()),
        Err(Error::INVALID)
    );
    check_eq!(
        sys::object_info(r, info::HANDLE, buf.as_mut_ptr(), 4),
        Err(Error::BUFFER_TOO_SMALL)
    );
    check_eq!(
        sys::object_info(r, info::HANDLE, core::ptr::null_mut(), 64),
        Err(Error::FAULT)
    );
    check_eq!(
        sys::object_info(r, info::HANDLE, 0xffff_8000_0000_0000usize as *mut u8, 64),
        Err(Error::FAULT)
    );
    let vi = v.info().unwrap();
    check_eq!(vi.size, 4096);
    check_eq!(vi.committed, 0);
    check_eq!(vi.kind, 1);
}

fn wait_many_test() {
    let (a, b) = Channel::create().unwrap();
    let (c, d) = Channel::create().unwrap();
    let mut items = [
        wait_item(&b, signals::READABLE),
        wait_item(&d, signals::READABLE),
    ];
    // Poll: nothing ready, but observed is filled (WRITABLE).
    check_eq!(
        wait_many(&mut items, Some(Instant::from_nanos(0))),
        Err(Error::TIMED_OUT)
    );
    check!(items[0].observed & signals::WRITABLE != 0);
    c.write(b"hi", &mut Vec::new()).unwrap();
    check_eq!(wait_many(&mut items, None), Ok(1));
    check!(items[1].observed & signals::READABLE != 0);
    check!(items[0].observed & signals::READABLE == 0);
    a.write(b"yo", &mut Vec::new()).unwrap();
    check_eq!(wait_many(&mut items, None), Ok(2));
    // Timeout.
    let mut buf = Vec::new();
    let mut hs = Vec::new();
    b.read(&mut buf, &mut hs).unwrap();
    d.read(&mut buf, &mut hs).unwrap();
    let t = Instant::now();
    check_eq!(
        wait_many(&mut items, Some(Instant::after(Duration::from_millis(5)))),
        Err(Error::TIMED_OUT)
    );
    check!(t.elapsed() >= Duration::from_millis(5));
    // Peer closed wakes PEER_CLOSED waiters.
    let mut it = [wait_item(&b, signals::PEER_CLOSED)];
    drop(a);
    check_eq!(wait_many(&mut it, None), Ok(1));
    // Hostile: too many items, bad pointer, non-waitable, missing WAIT right, bad handle.
    check_eq!(
        raw(nr::OBJECT_WAIT_MANY, [0, 65, 0, 0, 0, 0]),
        err(E::INVALID)
    );
    check_eq!(raw(nr::OBJECT_WAIT_MANY, [0, 1, 0, 0, 0, 0]), err(E::FAULT));
    check_eq!(
        raw(nr::OBJECT_WAIT_MANY, [0xffff_0000_0000_0000, 1, 0, 0, 0, 0]),
        err(E::FAULT)
    );
    let v = Vmo::create(4096).unwrap();
    let mut vi = [wait_item(&v, signals::READABLE)];
    check_eq!(
        wait_many(&mut vi, Some(Instant::from_nanos(0))),
        Err(Error::WRONG_TYPE)
    );
    let nowait = c.as_handle().duplicate(rights::READ).unwrap();
    let mut ni = [WaitItem {
        handle: nowait.raw(),
        signals: signals::READABLE,
        ..Default::default()
    }];
    check_eq!(
        wait_many(&mut ni, Some(Instant::from_nanos(0))),
        Err(Error::ACCESS)
    );
    let mut bi = [WaitItem {
        handle: 0x1234,
        signals: 1,
        ..Default::default()
    }];
    check_eq!(
        wait_many(&mut bi, Some(Instant::from_nanos(0))),
        Err(Error::BAD_HANDLE)
    );
}

fn wait_cancel_on_close() {
    // A thread blocked on a handle that another thread closes returns CANCELED.
    let (a, b) = Channel::create().unwrap();
    let raw_b = b.into_handle().into_raw();
    let t = thread::spawn(move || {
        let mut it = [WaitItem {
            handle: raw_b,
            signals: signals::READABLE,
            ..Default::default()
        }];
        wait_many(&mut it, Some(Instant::after(Duration::from_secs(10))))
    })
    .unwrap();
    vibe_rt::time::sleep(Duration::from_millis(5));
    sys::handle_close(raw_b).unwrap();
    let r = t.join().unwrap();
    check_eq!(r, Err(Error::CANCELED));
    drop(a);
}

fn sleep_accuracy() {
    for ms in [1u64, 5, 10] {
        let t = Instant::now();
        vibe_rt::time::sleep(Duration::from_millis(ms));
        let e = t.elapsed();
        check!(e >= Duration::from_millis(ms), "slept {:?} < {} ms", e, ms);
        check!(
            e < Duration::from_millis(ms + 200),
            "slept {:?} for {} ms",
            e,
            ms
        );
    }
}

fn timer() {
    let t = Timer::create().unwrap();
    let start = Instant::now();
    t.set(Some(Instant::after(Duration::from_millis(5))))
        .unwrap();
    let s = t
        .as_handle()
        .wait(
            signals::SIGNALED,
            Some(Instant::after(Duration::from_secs(5))),
        )
        .unwrap();
    check!(s & signals::SIGNALED != 0);
    check!(start.elapsed() >= Duration::from_millis(5));
    // Re-arming clears; disarming means it never fires.
    t.set(None).unwrap();
    check_eq!(t.as_handle().signals().unwrap() & signals::SIGNALED, 0);
    check_eq!(
        t.as_handle().wait(
            signals::SIGNALED,
            Some(Instant::after(Duration::from_millis(10)))
        ),
        Err(Error::TIMED_OUT)
    );
    // Re-arm repeatedly (old deadlines must not fire late), then drop while armed.
    for _ in 0..50 {
        t.set(Some(Instant::after(Duration::from_millis(1))))
            .unwrap();
    }
    t.as_handle().wait(signals::SIGNALED, None).unwrap();
    t.set(Some(Instant::after(Duration::from_secs(100))))
        .unwrap();
    drop(t);
    // Needs WRITE.
    let t2 = Timer::create().unwrap();
    let ro = t2
        .as_handle()
        .duplicate(rights::READ | rights::WAIT)
        .unwrap();
    check_eq!(sys::timer_set(ro.raw(), 0), Err(Error::ACCESS));
    check_eq!(sys::timer_set(0x99, 0), Err(Error::BAD_HANDLE));
}

fn futex() {
    let w = AtomicU32::new(5);
    let p = w.as_ptr() as *const u32;
    check_eq!(sys::futex_wait(p, 4, u64::MAX), Err(Error::SHOULD_WAIT));
    check_eq!(sys::futex_wait(p, 5, 0), Err(Error::TIMED_OUT));
    check_eq!(
        sys::futex_wait(p, 5, Instant::after(Duration::from_millis(2)).as_nanos()),
        Err(Error::TIMED_OUT)
    );
    check_eq!(sys::futex_wake(p, 10), Ok(0));
    // Hostile addresses.
    check_eq!(
        sys::futex_wait((p as usize + 1) as *const u32, 0, 0),
        Err(Error::INVALID)
    );
    check_eq!(sys::futex_wait(core::ptr::null(), 0, 0), Err(Error::FAULT));
    check_eq!(
        sys::futex_wait(0x7000_0000_0000usize as *const u32, 0, 0),
        Err(Error::FAULT)
    );
    check_eq!(
        sys::futex_wait(0xffff_0000_0000_0000usize as *const u32, 0, 0),
        Err(Error::FAULT)
    );
    check_eq!(
        sys::futex_wake(0xffff_0000_0000_0000usize as *const u32, 1),
        Err(Error::FAULT)
    );
    // Real wakeups.
    let word = Arc::new(AtomicU32::new(0));
    let woke = Arc::new(AtomicUsize::new(0));
    let mut hs = Vec::new();
    for _ in 0..4 {
        let (w, k) = (word.clone(), woke.clone());
        hs.push(
            thread::spawn(move || {
                while w.load(Ordering::Acquire) == 0 {
                    let _ = sys::futex_wait(w.as_ptr(), 0, u64::MAX);
                }
                k.fetch_add(1, Ordering::Relaxed);
            })
            .unwrap(),
        );
    }
    vibe_rt::time::sleep(Duration::from_millis(5));
    word.store(1, Ordering::Release);
    sys::futex_wake(word.as_ptr(), u32::MAX).unwrap();
    for h in hs {
        h.join().unwrap();
    }
    check_eq!(woke.load(Ordering::Relaxed), 4);
}

fn threads_join() {
    let hs: Vec<_> = (0..8u64)
        .map(|i| thread::spawn(move || i * i).unwrap())
        .collect();
    let sum: u64 = hs.into_iter().map(|h| h.join().unwrap()).sum();
    check_eq!(sum, (0..8u64).map(|i| i * i).sum::<u64>());
    // Pinned threads report their CPU.
    let n = crate::cpus();
    for c in 0..n {
        let h = thread::Builder::new().cpu(c).spawn(|| 1).unwrap();
        let ti = h.info().unwrap();
        check_eq!(ti.cpu, c);
        check_eq!(ti.pid, process::pid());
        h.join().unwrap();
    }
    // Info after exit.
    let h = thread::spawn(|| 0).unwrap();
    h.as_handle().wait(signals::TERMINATED, None).unwrap();
    check_eq!(h.info().unwrap().state, abi::state::EXITED);
}

fn thread_limit() {
    // Up to THREADS_PER_PROCESS threads, then LIMIT; all must be cleanly reclaimed.
    let stop = Arc::new(AtomicU32::new(0));
    let mut hs = Vec::new();
    let r = loop {
        let s = stop.clone();
        match thread::Builder::new().stack_size(16 * 1024).spawn(move || {
            while s.load(Ordering::Acquire) == 0 {
                let _ = sys::futex_wait(s.as_ptr(), 0, u64::MAX);
            }
        }) {
            Ok(h) => hs.push(h),
            Err(e) => break e,
        }
        if hs.len() > limits::THREADS_PER_PROCESS {
            break Error::BAD_STATE;
        }
    };
    check_eq!(r, Error::LIMIT);
    check!(hs.len() < limits::THREADS_PER_PROCESS);
    stop.store(1, Ordering::Release);
    sys::futex_wake(stop.as_ptr(), u32::MAX).unwrap();
    for h in hs {
        h.join().unwrap();
    }
    let me = vibe_rt::sysinfo::threads()
        .unwrap()
        .into_iter()
        .filter(|t| t.pid == process::pid() && t.state != abi::state::EXITED)
        .count();
    check_eq!(me, 1);
}

fn mutex_condvar() {
    let m = Arc::new(Mutex::new(0u64));
    let n = 8;
    let per = 5000;
    let hs: Vec<_> = (0..n)
        .map(|_| {
            let m = m.clone();
            thread::spawn(move || {
                for _ in 0..per {
                    *m.lock() += 1;
                }
            })
            .unwrap()
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    check_eq!(*m.lock(), n * per);
    // Condvar hand-off chain.
    let st = Arc::new((Mutex::new(0u32), Condvar::new()));
    let s2 = st.clone();
    let t = thread::spawn(move || {
        for i in 0..100 {
            let mut g = s2.0.lock();
            while *g != i * 2 + 1 {
                g = s2.1.wait(g);
            }
            *g += 1;
            s2.1.notify_all();
        }
    })
    .unwrap();
    for i in 0..100 {
        let mut g = st.0.lock();
        while *g != i * 2 {
            g = st.1.wait(g);
        }
        *g += 1;
        st.1.notify_all();
    }
    t.join().unwrap();
    let (g, timed_out) =
        st.1.wait_deadline(st.0.lock(), Some(Instant::after(Duration::from_millis(2))));
    check!(timed_out);
    check_eq!(*g, 200);
}

/// A process spinning on CPU 0 shows as busy time there (idle time stops growing) and as
/// CPU time of the process (what a system monitor computes its graphs and CPU % from).
fn cpu_accounting() {
    let spin = crate::child("spin", &[], Vec::new(), Some(0));
    vibe_rt::time::sleep(Duration::from_millis(20));
    let pid = spin.pid();
    let cpu_of = || {
        sysinfo::processes()
            .unwrap()
            .iter()
            .find(|p| p.pid == pid)
            .map_or(0, |p| p.cpu_ns)
    };
    let (a, ca) = (sysinfo::system().unwrap(), cpu_of());
    vibe_rt::time::sleep(Duration::from_millis(200));
    let (b, cb) = (sysinfo::system().unwrap(), cpu_of());
    spin.kill().unwrap();
    let _ = spin.wait();
    let dt = b.uptime_ns - a.uptime_ns;
    let idle = b.idle_ns[0] - a.idle_ns[0];
    check!(
        idle < dt / 2,
        "cpu0 idle {} of {} ns while spinning",
        idle,
        dt
    );
    check!(cb - ca > dt / 2, "spinner got {} of {} ns", cb - ca, dt);
}

fn sysinfo_test() {
    let s = sysinfo::system().unwrap();
    check!(s.total_ram >= s.free_ram && s.free_ram > 0);
    check!(s.cpu_count >= 1 && s.cpu_count <= 8);
    check!(s.process_count >= 2);
    check!(s.uptime_ns > 0);
    let ps = sysinfo::processes().unwrap();
    let me = ps
        .iter()
        .find(|p| p.pid == process::pid())
        .expect("self in process list");
    check_eq!(sysinfo::name_str(&me.name), "tests");
    check!(me.mem_bytes > 0 && me.threads >= 1);
    check!(ps.iter().any(|p| sysinfo::name_str(&p.name) == "init"));
    // Start times: set at creation, before now, init (pid order) first.
    let now = sysinfo::system().unwrap().uptime_ns;
    check!(
        me.start_ns > 0 && me.start_ns <= now,
        "start {} now {}",
        me.start_ns,
        now
    );
    let init = ps
        .iter()
        .find(|p| sysinfo::name_str(&p.name) == "init")
        .unwrap();
    check!(init.start_ns <= me.start_ns);
    // Per-CPU idle time is accounted for every online CPU and never runs backwards.
    let later = sysinfo::system().unwrap();
    for c in 0..(s.cpu_count as usize).min(8) {
        check!(later.idle_ns[c] >= s.idle_ns[c]);
    }
    let ts = sysinfo::threads().unwrap();
    check!(ts.iter().any(|t| t.pid == process::pid()));
    // The utest boot always has "utest" on the command line; short buffers report the length.
    let cmd = sysinfo::cmdline().unwrap();
    check!(
        cmd.split_whitespace().any(|t| t.starts_with("utest")),
        "cmdline {:?}",
        cmd
    );
    check_eq!(
        sys::sys_info(info::CMDLINE, core::ptr::null_mut(), 0),
        Ok(cmd.len() as u64)
    );
    check_eq!(
        sys::sys_info(info::CMDLINE, core::ptr::null_mut(), 8),
        Err(Error::FAULT)
    );
    check_eq!(
        sys::sys_info(info::SYSTEM, core::ptr::null_mut(), 1000),
        Err(Error::FAULT)
    );
    check_eq!(
        sys::sys_info(info::SYSTEM, core::ptr::null_mut(), 1),
        Err(Error::BUFFER_TOO_SMALL)
    );
    check_eq!(
        sys::sys_info(info::PROCESSES, 0xffff_0000_0000_0000usize as *mut u8, 4096),
        Err(Error::FAULT)
    );
    check_eq!(
        sys::sys_info(77, core::ptr::null_mut(), 0),
        Err(Error::INVALID)
    );
    // Zero-length list query returns the count without writing.
    check!(sys::sys_info(info::PROCESSES, core::ptr::null_mut(), 0).unwrap() >= 2);
}

fn read_irq_stats() -> IrqStats {
    let mut s = IrqStats::zeroed();
    let got = sys::sys_info(
        info::IRQ_STATS,
        (&mut s as *mut IrqStats).cast::<u8>(),
        core::mem::size_of::<IrqStats>(),
    )
    .unwrap();
    check_eq!(got as usize, core::mem::size_of::<IrqStats>());
    s
}

fn find_timer_count(s: &IrqStats) -> Option<u64> {
    let n = (s.irq_count as usize).min(IRQ_STATS_MAX);
    s.irqs[..n].iter().find_map(|e| {
        let len = (e.name_len as usize).min(IRQ_NAME_MAX);
        (&e.name[..len] == b"timer").then_some(e.count)
    })
}

fn irq_stats_test() {
    check_eq!(
        sys::sys_info(info::IRQ_STATS, core::ptr::null_mut(), 1),
        Err(Error::BUFFER_TOO_SMALL)
    );
    check_eq!(
        sys::sys_info(
            info::IRQ_STATS,
            core::ptr::null_mut(),
            core::mem::size_of::<IrqStats>(),
        ),
        Err(Error::FAULT)
    );

    let a = read_irq_stats();
    check!(a.cpu_count >= 1 && (a.cpu_count as usize) <= IRQ_CPUS_MAX);
    check!((a.irq_count as usize) <= IRQ_STATS_MAX);
    let ta = find_timer_count(&a).expect("timer entry missing in IRQ_STATS");
    check!(ta > 0);

    thread::sleep(Duration::from_millis(50));

    let b = read_irq_stats();
    check!(b.uptime_ns > a.uptime_ns);
    let tb = find_timer_count(&b).expect("timer entry missing after sleep");
    check!(tb > ta, "timer IRQ did not grow: before={ta}, after={tb}");
    let cpus = (b.cpu_count as usize).min(IRQ_CPUS_MAX);
    let cpu_tmr_a: u64 = a.cpus[..cpus].iter().map(|c| c.timer_irqs).sum();
    let cpu_tmr_b: u64 = b.cpus[..cpus].iter().map(|c| c.timer_irqs).sum();
    check!(cpu_tmr_b > cpu_tmr_a);

    let c = capture(
        Command::new("/bin/irqtop").arg("-1"),
        b"",
        64 * 1024,
        Some(Instant::after(Duration::from_secs(10))),
    )
    .unwrap();
    check!(!c.timed_out && c.code == 0, "irqtop -1 exited {}", c.code);
    let out = core::str::from_utf8(&c.output).unwrap();
    check!(out.contains("CPU") && out.contains("timer"), "{out:?}");
    for line in out.lines() {
        check!(line.len() <= 40, "line exceeds 40 cols ({}): {line:?}", line.len());
    }
}

fn poweroff_denied() {
    let v = Vmo::create(4096).unwrap();
    check_eq!(
        sys::sys_poweroff(v.as_handle().raw(), 0),
        Err(Error::WRONG_TYPE)
    );
    check_eq!(sys::sys_poweroff(0, 0), Err(Error::BAD_HANDLE));
    check_eq!(sys::sys_poweroff(0x7777, 1), Err(Error::BAD_HANDLE));
}

fn unknown_syscalls() {
    for n in [
        7u64,
        9,
        16,
        21,
        25,
        99,
        108,
        113,
        121,
        127,
        128,
        1000,
        u64::MAX,
    ] {
        check_eq!(raw(n, [1, 2, 3, 4, 5, 6]), err(E::NOSYS));
    }
}
