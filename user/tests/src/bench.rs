//! Micro-benchmarks (always pass; print `bench <name>: <value>` lines).

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use vibe_rt::abi::{ReadResult, signals};
use vibe_rt::channel::Channel;
use vibe_rt::process::Process;
use vibe_rt::time::{Duration, Instant};
use vibe_rt::{AsHandle, println, sys, thread};

use crate::{Test, check, check_eq, child};

pub static TESTS: &[Test] = &[
    Test {
        name: "bench::syscall",
        f: syscall,
    },
    Test {
        name: "bench::pingpong",
        f: pingpong,
    },
    Test {
        name: "bench::spawn_exit",
        f: spawn_exit,
    },
    Test {
        name: "bench::context_switch",
        f: context_switch,
    },
    Test {
        name: "bench::memory_overhead",
        f: memory,
    },
];

fn per(total: Duration, n: u64) -> u64 {
    (total.as_nanos() / n as u128) as u64
}

fn syscall() {
    let n = 200_000;
    let t = Instant::now();
    for _ in 0..n {
        core::hint::black_box(sys::nop());
    }
    println!("bench null_syscall: {} ns", per(t.elapsed(), n));
    let t = Instant::now();
    for _ in 0..n {
        core::hint::black_box(sys::clock_get());
    }
    println!("bench clock_get: {} ns", per(t.elapsed(), n));
}

/// Round trips with a `pong` child pinned to `peer_cpu`, driven from a thread on `my_cpu`.
fn rtt(my_cpu: u32, peer_cpu: u32, n: u64) -> u64 {
    let (a, b) = Channel::create().unwrap();
    let kid = child("pong", &[], vec![b.into_handle()], Some(peer_cpu));
    let d = thread::Builder::new()
        .cpu(my_cpu)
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
            per(t.elapsed(), n)
        })
        .unwrap();
    let r = d.join().unwrap();
    check_eq!(kid.wait().unwrap(), 0);
    r
}

fn pingpong() {
    let n = 5000;
    println!("bench channel_rtt_same_cpu: {} ns", rtt(0, 0, n));
    if crate::cpus() > 1 {
        println!("bench channel_rtt_cross_cpu: {} ns", rtt(0, 1, n));
    }
}

fn spawn_exit() {
    let n = 40;
    let t = Instant::now();
    for _ in 0..n {
        let p = child("exit", &["0"], Vec::new(), None);
        check_eq!(p.wait().unwrap(), 0);
    }
    println!("bench spawn_wait_exit: {} us", per(t.elapsed(), n) / 1000);
}

fn context_switch() {
    // Two threads on one CPU hand a token back and forth through a futex: every hand-off is
    // a block + wake + switch.
    let word = Arc::new(AtomicU32::new(0));
    let n = 20_000u32;
    let w2 = word.clone();
    let other = thread::Builder::new()
        .cpu(0)
        .spawn(move || {
            for i in 0..n {
                while w2.load(Ordering::Acquire) != i * 2 + 1 {
                    let _ = sys::futex_wait(w2.as_ptr(), i * 2, u64::MAX);
                }
                w2.store(i * 2 + 2, Ordering::Release);
                let _ = sys::futex_wake(w2.as_ptr(), 1);
            }
        })
        .unwrap();
    let me = thread::Builder::new()
        .cpu(0)
        .spawn(move || {
            let t = Instant::now();
            for i in 0..n {
                word.store(i * 2 + 1, Ordering::Release);
                let _ = sys::futex_wake(word.as_ptr(), 1);
                while word.load(Ordering::Acquire) != i * 2 + 2 {
                    let _ = sys::futex_wait(word.as_ptr(), i * 2 + 1, u64::MAX);
                }
            }
            t.elapsed()
        })
        .unwrap();
    let el = me.join().unwrap();
    other.join().unwrap();
    println!(
        "bench futex_handoff_same_cpu: {} ns per switch",
        per(el, 2 * n as u64)
    );
    // Pure yield between two runnable threads on one CPU.
    let stop = Arc::new(AtomicU32::new(0));
    let s2 = stop.clone();
    let y = thread::Builder::new()
        .cpu(0)
        .spawn(move || {
            while s2.load(Ordering::Relaxed) == 0 {
                sys::thread_yield();
            }
        })
        .unwrap();
    let m = 20_000u64;
    let me = thread::Builder::new()
        .cpu(0)
        .spawn(move || {
            let t = Instant::now();
            for _ in 0..m {
                sys::thread_yield();
            }
            t.elapsed()
        })
        .unwrap();
    let el = me.join().unwrap();
    stop.store(1, Ordering::Relaxed);
    y.join().unwrap();
    println!("bench yield_switch: {} ns per switch", per(el, 2 * m));
}

fn memory() {
    vibe_rt::time::sleep(Duration::from_millis(5));
    let before = crate::free_ram();
    let n = 16u64;
    let mut ps: Vec<(Process, Channel)> = Vec::new();
    for _ in 0..n {
        let (r, theirs) = Channel::create().unwrap();
        let p = child("idle", &[], vec![theirs.into_handle()], None);
        let mut buf = Vec::new();
        let mut hs = Vec::new();
        r.recv(&mut buf, &mut hs, None).unwrap();
        ps.push((p, r));
    }
    let during = crate::free_ram();
    let rss: u64 = ps
        .iter()
        .map(|(p, _)| p.info().unwrap().mem_bytes)
        .sum::<u64>()
        / n;
    println!(
        "bench memory_per_process: {} KiB total ({} KiB resident user pages)",
        (before - during) / n / 1024,
        rss / 1024
    );
    for (p, r) in ps {
        drop(r);
        check_eq!(p.wait().unwrap(), 0);
    }
    vibe_rt::time::sleep(Duration::from_millis(5));
    let before = crate::free_ram();
    let stop = Arc::new(AtomicU32::new(0));
    let m = 32u64;
    let hs: Vec<_> = (0..m)
        .map(|_| {
            let s = stop.clone();
            thread::spawn(move || {
                while s.load(Ordering::Acquire) == 0 {
                    let _ = sys::futex_wait(s.as_ptr(), 0, u64::MAX);
                }
            })
            .unwrap()
        })
        .collect();
    vibe_rt::time::sleep(Duration::from_millis(5));
    let during = crate::free_ram();
    println!(
        "bench memory_per_thread: {} KiB (kernel stack + user stack pages touched)",
        (before - during) / m / 1024
    );
    stop.store(1, Ordering::Release);
    sys::futex_wake(stop.as_ptr(), u32::MAX).unwrap();
    for h in hs {
        h.join().unwrap();
    }
    check!(true);
}
