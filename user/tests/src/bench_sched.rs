//! Scheduler benchmarks (always pass; print `bench <name>: <value>` lines): CPU-bound
//! processes, a burst of short processes, an unpinned request/reply pair and wake-up latency
//! of a sleeper while every CPU is saturated.

use alloc::string::ToString;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use vibe_rt::abi::{CPU_ANY, ReadResult, signals};
use vibe_rt::channel::Channel;
use vibe_rt::time::{Duration, Instant};
use vibe_rt::{AsHandle, println, sys, thread};

use crate::{Test, check_eq, child};

pub static TESTS: &[Test] = &[Test {
    name: "bench::sched",
    f: bench,
}];

/// `iters` rounds of dependent integer work (child mode `work`).
pub fn work(iters: u64) -> u64 {
    let mut x = 0x1234_5678_9abc_def0u64;
    for i in 0..iters * 100_000 {
        x = x.rotate_left(7) ^ i.wrapping_mul(0x9e37_79b9);
    }
    core::hint::black_box(x)
}

pub fn work_child(args: &[&str]) -> i32 {
    work(args.first().and_then(|a| a.parse().ok()).unwrap_or(1));
    0
}

/// Child mode `spinners N`: N threads spinning until the process is killed (load generator
/// for latency measurements from the host, e.g. `serial tests child:spinners 8`).
pub fn spinners_child(args: &[&str]) -> i32 {
    let n: usize = args.first().and_then(|a| a.parse().ok()).unwrap_or(1);
    let hs: Vec<_> = (0..n.saturating_sub(1))
        .map(|_| {
            thread::spawn(|| {
                loop {
                    core::hint::spin_loop();
                }
            })
            .unwrap()
        })
        .collect();
    core::mem::forget(hs);
    loop {
        core::hint::spin_loop();
    }
}

/// Child mode `schedstat SECS`: system-wide scheduler activity over SECS seconds (idle cost
/// of a desktop at rest: `serial tests child:schedstat 20` from a screenshot script).
pub fn schedstat_child(args: &[&str]) -> i32 {
    let secs: u64 = args.first().and_then(|a| a.parse().ok()).unwrap_or(10);
    let a = vibe_rt::sysinfo::system().unwrap();
    vibe_rt::time::sleep(Duration::from_secs(secs));
    let b = vibe_rt::sysinfo::system().unwrap();
    let dt = (b.uptime_ns - a.uptime_ns).max(1);
    let cpus = b.cpu_count as usize;
    let idle: u64 = (0..cpus).map(|i| b.idle_ns[i] - a.idle_ns[i]).sum();
    let per_s = |x: u64| x * 1_000_000_000 / dt;
    let (irqs, ipis) = sched_counters(&a, &b);
    println!(
        "schedstat: {} s on {} CPUs: idle {}.{}%, {} switches/s, {} irqs/s, {} IPIs/s",
        secs,
        cpus,
        idle * 100 / (dt * cpus as u64),
        idle * 1000 / (dt * cpus as u64) % 10,
        per_s(b.context_switches - a.context_switches),
        per_s(irqs),
        per_s(ipis)
    );
    0
}

fn sched_counters(a: &vibe_rt::abi::SysInfo, b: &vibe_rt::abi::SysInfo) -> (u64, u64) {
    (b.irqs - a.irqs, b.ipis - a.ipis)
}

fn run_children(n: usize, iters: u64) -> Duration {
    let a = iters.to_string();
    let t = Instant::now();
    let kids: Vec<_> = (0..n)
        .map(|_| child("work", &[a.as_str()], Vec::new(), None))
        .collect();
    for k in kids {
        check_eq!(k.wait().unwrap(), 0);
    }
    t.elapsed()
}

fn rtt_unpinned(n: u64) -> u64 {
    let (a, b) = Channel::create().unwrap();
    let kid = child("pong", &[], vec![b.into_handle()], Some(CPU_ANY));
    let d = thread::Builder::new()
        .cpu(CPU_ANY)
        .spawn(move || {
            let h = a.as_handle().raw();
            let mut buf = [0u8; 64];
            let mut rr = ReadResult::default();
            let mut round = |i: u64| {
                sys::channel_write(h, &i.to_le_bytes(), &[]).unwrap();
                loop {
                    match sys::channel_read(h, &mut buf, &mut [], &mut rr) {
                        Ok(_) => break,
                        Err(vibe_rt::Error::SHOULD_WAIT) => {
                            a.as_handle().wait(signals::READABLE, None).unwrap();
                        }
                        Err(e) => panic!("pingpong read: {:?}", e),
                    }
                }
            };
            for i in 0..100 {
                round(i);
            }
            let t = Instant::now();
            for i in 0..n {
                round(i);
            }
            (t.elapsed().as_nanos() / n as u128) as u64
        })
        .unwrap();
    let r = d.join().unwrap();
    check_eq!(kid.wait().unwrap(), 0);
    r
}

/// Lateness of 1 ms sleeps while `spin` threads keep every CPU busy: (median, p99, max) us.
fn wake_latency(spin: usize) -> (u64, u64, u64) {
    let stop = Arc::new(AtomicU32::new(0));
    let hogs: Vec<_> = (0..spin)
        .map(|_| {
            let s = stop.clone();
            thread::spawn(move || {
                while s.load(Ordering::Relaxed) == 0 {
                    core::hint::spin_loop();
                }
            })
            .unwrap()
        })
        .collect();
    vibe_rt::time::sleep(Duration::from_millis(30));
    let sleeper = thread::spawn(|| {
        let mut late = Vec::with_capacity(200);
        for _ in 0..200 {
            let d = Instant::now() + Duration::from_millis(1);
            vibe_rt::time::sleep_until(d);
            late.push(Instant::now().as_nanos() - d.as_nanos());
        }
        late
    })
    .unwrap();
    let mut late = sleeper.join().unwrap();
    stop.store(1, Ordering::Relaxed);
    for h in hogs {
        h.join().unwrap();
    }
    late.sort_unstable();
    let n = late.len();
    (late[n / 2] / 1000, late[n * 99 / 100] / 1000, late[n - 1] / 1000)
}

fn bench() {
    let cpus = crate::cpus() as usize;
    // Calibrate one unit of work (~1 ms on HVF), then size the CPU-bound job to ~50 ms.
    let t = Instant::now();
    work(4);
    let unit = (t.elapsed().as_nanos() as u64 / 4).max(1);
    let iters = (50_000_000 / unit).max(1);
    let one = run_children(1, iters);
    let eight = run_children(8, iters);
    let ideal = one.as_micros() as u64 * 8 / cpus.min(8) as u64;
    println!(
        "bench sched_8procs_cpu_bound: {} ms (1 alone {} ms, ideal {} ms on {} CPUs)",
        eight.as_millis(),
        one.as_millis(),
        ideal / 1000,
        cpus
    );
    let short = (2_000_000 / unit).max(1);
    let burst = run_children(32, short);
    println!(
        "bench sched_32_short_procs: {} ms (each ~2 ms of work)",
        burst.as_millis()
    );
    println!("bench channel_rtt_unpinned: {} ns", rtt_unpinned(5000));
    let (med, p99, max) = wake_latency(2 * cpus);
    println!(
        "bench sleep_1ms_late_with_{}_spinners: median {} us, p99 {} us, max {} us",
        2 * cpus,
        med,
        p99,
        max
    );
}
