//! Hostile callers: bad pointers in every pointer argument, garbage arguments to every
//! syscall, and a fuzzing child process that may do anything to itself.

use alloc::vec::Vec;

use vibe_rt::abi::{EXIT_FAULT, sys as nr};
use vibe_rt::channel::Channel;
use vibe_rt::time::{Duration, Instant};
use vibe_rt::vmo::Vmo;
use vibe_rt::{AsHandle, sysinfo};

use crate::{Test, check, check_eq, child, raw};

pub static TESTS: &[Test] = &[
    Test {
        name: "hostile::pointer_sweep",
        f: pointer_sweep,
    },
    Test {
        name: "hostile::fuzz_children",
        f: fuzz_children,
    },
];

/// Pointers that must never be dereferenced successfully by the kernel on our behalf.
const BAD_PTRS: &[u64] = &[
    0,
    8,
    0xfff,
    0x1f_ffff,             // just below USER_MIN
    0x7000_0000_0000,      // unmapped user space
    0x7fff_ffff_fff0,      // straddles USER_END for most lengths
    0x8000_0000_0000,      // USER_END
    0xffff_0000_0000_0000, // kernel direct map
    0xffff_ffff_8000_0000, // kernel image
    u64::MAX - 7,
];

/// Every (syscall, pointer-argument index, length-argument value) that takes a pointer.
fn pointer_calls(h_chan: u64, h_file: u64, h_vmo: u64) -> Vec<(u64, [u64; 6], usize)> {
    let x = 0u64;
    alloc::vec![
        (nr::DEBUG_WRITE, [x, 16, 0, 0, 0, 0], 0),
        (nr::OBJECT_INFO, [h_vmo, 1, x, 64, 0, 0], 2),
        (nr::OBJECT_WAIT_MANY, [x, 1, 0, 0, 0, 0], 0),
        (nr::PROCESS_SPAWN, [x, 0, 0, 0, 0, 0], 0),
        (nr::CHANNEL_CREATE, [x, 0, 0, 0, 0, 0], 0),
        (nr::CHANNEL_WRITE, [h_chan, x, 16, 0, 0, 0], 1),
        (nr::CHANNEL_WRITE, [h_chan, 0, 0, x, 1, 0], 3),
        (nr::SERVICE_REGISTER, [x, 4, 0, 0, 0, 0], 0),
        (nr::SERVICE_CONNECT, [x, 4, 0, 0, 0, 0], 0),
        (nr::FUTEX_WAIT, [x, 0, 0, 0, 0, 0], 0),
        (nr::FS_OPEN, [x, 4, 1, 0, 0, 0], 0),
        (nr::FILE_READ, [h_file, x, 16, 0, 0, 0], 1),
        (nr::FILE_READDIR, [h_file, x, 1, 0, 0, 0], 1),
        (nr::SYS_INFO, [16, x, 256, 0, 0, 0], 1),
        (nr::SYS_INFO, [17, x, 4096, 0, 0, 0], 1),
        (nr::SYS_INFO, [18, x, 4096, 0, 0, 0], 1),
    ]
}

fn pointer_sweep() {
    let (a, _b) = Channel::create().unwrap();
    let f = vibe_rt::fs::File::open("/bin").unwrap();
    let v = Vmo::create(4096).unwrap();
    let calls = pointer_calls(
        a.as_handle().raw() as u64,
        f.as_handle().raw() as u64,
        v.as_handle().raw() as u64,
    );
    let mut n = 0;
    for (sysno, args, idx) in calls {
        for &p in BAD_PTRS {
            let mut a = args;
            a[idx] = p;
            let r = raw(sysno, a);
            check!(
                r < 0,
                "syscall {} with pointer {:#x} returned {}",
                sysno,
                p,
                r
            );
            n += 1;
        }
    }
    check!(n > 100);
    // Misaligned (but valid) pointers work where alignment is not required.
    // Room for `SysInfo` (it grows as fields are appended) behind the odd address.
    let mut buf = [0u8; 512];
    let p = buf.as_mut_ptr() as u64 + 1;
    check!(
        raw(
            nr::OBJECT_INFO,
            [v.as_handle().raw() as u64, 1, p, 64, 0, 0]
        ) > 0
    );
    check!(raw(nr::SYS_INFO, [16, p, 500, 0, 0, 0]) > 0);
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

    fn arg(&mut self, handles: &[u64], scratch: u64) -> u64 {
        match self.next() % 8 {
            0 => 0,
            1 => self.next(),
            2 => handles[(self.next() % handles.len() as u64) as usize],
            3 => scratch + (self.next() % 8192),
            4 => self.next() % 4096,
            5 => BAD_PTRS[(self.next() % BAD_PTRS.len() as u64) as usize],
            6 => u64::MAX,
            _ => self.next() % 64,
        }
    }
}

/// Body of `child:fuzz <seed>`: random syscalls with random (but often plausible) arguments.
/// Exits normally, or gets killed (e.g. it unmapped its own code): both are fine.
pub fn fuzz_child(seed: u64) {
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let (a, b) = Channel::create().unwrap();
    let v = Vmo::create(1 << 16).unwrap();
    let t = vibe_rt::sysinfo::Timer::create().unwrap();
    let f = vibe_rt::fs::File::open("/bin/init").unwrap();
    let handles = [
        a.as_handle().raw() as u64,
        b.as_handle().raw() as u64,
        v.as_handle().raw() as u64,
        t.as_handle().raw() as u64,
        f.as_handle().raw() as u64,
        1,
        0x10001,
    ];
    let scratch = Vmo::create(1 << 16).unwrap();
    let m = scratch
        .map(0, 1 << 16, vibe_rt::vmo::READ | vibe_rt::vmo::WRITE)
        .unwrap();
    let base = m.addr() as u64;
    let deadline = Instant::after(Duration::from_millis(150));
    let mut calls = 0u64;
    while Instant::now() < deadline {
        let n = match rng.next() % 62 {
            // Never exit through these (the point is to keep going), and keep the serial
            // console free of random bytes.
            nr::PROCESS_EXIT | nr::THREAD_EXIT | nr::DEBUG_WRITE => nr::NOP,
            // Spawning random programs could recurse into more fuzzers; keep it to bad args.
            10 => nr::PROCESS_SPAWN,
            x => x,
        };
        let mut a = [0u64; 6];
        for slot in a.iter_mut() {
            *slot = rng.arg(&handles, base);
        }
        // Keep blocking calls short.
        match n {
            nr::OBJECT_WAIT_MANY => a[2] = vibe_rt::sys::clock_get() + 100_000,
            nr::FUTEX_WAIT => a[2] = 0,
            nr::PROCESS_SPAWN => a[0] = BAD_PTRS[(rng.next() % 4) as usize],
            nr::SYS_POWEROFF => continue,
            _ => {}
        }
        let _ = raw(n, a);
        calls += 1;
    }
    core::hint::black_box(calls);
}

fn fuzz_children() {
    let before = sysinfo::system().unwrap();
    let n = 24u64;
    let mut ps = Vec::new();
    for seed in 1..=n {
        let s = alloc::format!("{}", seed * 7919);
        ps.push(child("fuzz", &[&s], Vec::new(), None));
    }
    let mut faulted = 0;
    for p in ps {
        let code = p.wait().unwrap();
        check!(
            code == 0 || code == EXIT_FAULT || code == vibe_rt::abi::EXIT_PANIC,
            "fuzz child exited with {}",
            code
        );
        if code != 0 {
            faulted += 1;
        }
    }
    core::hint::black_box(faulted);
    // The kernel is fine and nothing is left behind.
    vibe_rt::time::sleep(Duration::from_millis(10));
    let after = sysinfo::system().unwrap();
    check_eq!(after.process_count, before.process_count);
    check_eq!(after.thread_count, before.thread_count);
    let p = child("exit", &["9"], Vec::new(), None);
    check_eq!(p.wait().unwrap(), 9);
}
