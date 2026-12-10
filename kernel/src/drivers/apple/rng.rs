//! Memory-latency jitter entropy source for Apple T7000 (`n61`), which has no `virtio-rng` and
//! no CPU-visible TRNG (the SEP's is not reachable).
//!
//! The generic timer runs at 24 MHz (~58 CPU cycles per tick), far too coarse to see pipeline
//! jitter, so each sample times a chain of dependent loads through a buffer larger than the
//! L2/L3 caches: DRAM latency (refresh, bank conflicts, TLB walks, interrupts) spreads each
//! sample over tens of ticks.
//!
//! The source fails closed, as `kernel::random` requires:
//! - at registration, a startup test (SP 800-90B 4.4 health tests plus a most-common-value
//!   min-entropy estimate, 6.3.1, upper 99 % bound) over [`STARTUP_SAMPLES`] samples must show
//!   at least [`MIN_ENTROPY_MILLIBITS`] per sample, else the source is not registered;
//! - every output block runs the repetition count and adaptive proportion tests continuously;
//!   a failure returns 0 bytes, so no seed (or reseed) is made from it;
//! - each 32-byte block conditions (SHA-256) [`SAMPLES_PER_BLOCK`] samples, i.e. at least
//!   512 bits of credited entropy for 256 bits of output (2x oversampling).
//!
//! A `/chosen/rng-seed` from the boot loader, when present, is mixed into every block but never
//! credited. This is a best-effort source, not a certified one: prefer a hardware RNG wherever
//! the platform offers one.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use vibe_crypto::hash::{Hash, Sha256};

use crate::drivers::entropy::{self, EntropySource};
use crate::sync::{Mutex, Once};
use crate::{dtb, info, time, warn};

/// 8 MiB of `u32` indices: twice the A8's 4 MiB L3, so chained loads go to DRAM.
const POOL_WORDS: usize = 2 * 1024 * 1024;
// Root compatibles confirmed by Linux t7000-n61.dts / t7001-j81.dts.
// Keep the legacy arm-platform fallback and pool size; each boot must still pass
// the health and entropy tests before any entropy is credited on either SoC.
const PLATFORMS: &[(&str, usize)] = &[
    ("apple,t7000", POOL_WORDS),
    ("apple,t7001", POOL_WORDS),
    ("apple,arm-platform", POOL_WORDS),
];
/// Dependent loads timed per sample (~1 µs of DRAM latency, ~20+ ticks).
const LOADS_PER_SAMPLE: usize = 8;

/// Min-entropy the source is credited with, per sample, in millibits (0.5 bit).
const MIN_ENTROPY_MILLIBITS: u64 = 500;
/// 512 credited bits per 256-bit output at 0.5 bit/sample.
const SAMPLES_PER_BLOCK: usize = 1024;
const STARTUP_SAMPLES: usize = 4096;

/// SP 800-90B 4.4.1 repetition count cutoff for H = 0.5, alpha = 2^-20: 1 + ceil(20 / H).
const RCT_CUTOFF: u32 = 41;
/// SP 800-90B 4.4.2 adaptive proportion test, window 512, H = 0.5, alpha = 2^-20:
/// 1 + CRITBINOM(512, 2^-0.5, 1 - 2^-20) = 410.
const APT_WINDOW: usize = 512;
const APT_CUTOFF: usize = 410;

struct Pool {
    /// A single cycle through every index, so a chase never settles in a short loop.
    next: Vec<u32>,
    /// Where the last chase stopped; the next one continues from there.
    cursor: usize,
}

struct JitterRng {
    pool: Mutex<Pool>,
    seed: Option<&'static [u8]>,
}

static RNG: Once<JitterRng> = Once::new();
static BLOCKS: AtomicU64 = AtomicU64::new(0);

/// Sattolo's algorithm: a uniformly random single cycle. Its randomness is not secret (it only
/// defeats the prefetcher), so a simple generator is enough.
fn build_cycle(n: usize) -> Option<Vec<u32>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).ok()?;
    v.extend(0..n as u32);
    let mut x = time::ticks() | 1;
    for i in (1..n).rev() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let j = (x % i as u64) as usize;
        v.swap(i, j);
    }
    Some(v)
}

impl Pool {
    /// One raw sample: the tick count of a chain of dependent DRAM loads.
    fn sample(&mut self) -> u64 {
        let mut p = self.cursor;
        let t0 = time::ticks();
        for _ in 0..LOADS_PER_SAMPLE {
            // `read_volatile` keeps the dependent loads from being merged or hoisted.
            // SAFETY: `p` is always an index read from `next`, whose values are `< len`.
            p = unsafe { core::ptr::read_volatile(self.next.as_ptr().add(p)) } as usize;
        }
        let t1 = time::ticks();
        self.cursor = p;
        t1.wrapping_sub(t0)
    }
}

/// Continuous health tests (SP 800-90B 4.4) over one run of samples.
struct Health {
    last: u64,
    repeats: u32,
    apt_ref: u64,
    apt_count: usize,
    apt_seen: usize,
    failed: bool,
}

impl Health {
    fn new() -> Self {
        Health {
            last: u64::MAX,
            repeats: 0,
            apt_ref: 0,
            apt_count: 0,
            apt_seen: 0,
            failed: false,
        }
    }

    fn feed(&mut self, s: u64) {
        if s == self.last {
            self.repeats += 1;
            if self.repeats >= RCT_CUTOFF {
                self.failed = true;
            }
        } else {
            self.last = s;
            self.repeats = 1;
        }
        if self.apt_seen == 0 {
            self.apt_ref = s;
            self.apt_count = 1;
        } else if s == self.apt_ref {
            self.apt_count += 1;
            if self.apt_count >= APT_CUTOFF {
                self.failed = true;
            }
        }
        self.apt_seen += 1;
        if self.apt_seen == APT_WINDOW {
            self.apt_seen = 0;
        }
    }
}

fn isqrt(n: u64) -> u64 {
    if n < 2 {
        return n;
    }
    let mut x = n;
    let mut y = x.div_ceil(2);
    while y < x {
        x = y;
        y = (x + n / x) / 2;
    }
    x
}

/// Most-common-value estimate (SP 800-90B 6.3.1) with the 99 % upper bound on its probability:
/// true if `-log2(p_u) >= MIN_ENTROPY_MILLIBITS / 1000`. Integer only (no FP in the kernel):
/// for 0.5 bit, `p_u <= 2^-0.5 = 0.70710...`. Returns `(passed, p_u in 1/10000)`.
fn mcv_ok(samples: &[u64]) -> (bool, u64) {
    let n = samples.len() as u64;
    let mut hist = [0u64; 256];
    for &s in samples {
        hist[s.min(255) as usize] += 1;
    }
    let c = hist.iter().copied().max().unwrap_or(n);
    // Upper bound of the count: c + 2.576 * sqrt(c (n - c) / (n - 1)).
    let sd_x1000 = isqrt(c * (n - c) * 1_000_000 / (n - 1).max(1));
    let cu_x1000 = c * 1000 + 2576 * sd_x1000 / 1000;
    let pu_x10000 = cu_x1000 * 10 / n;
    const P_MAX_X10000: u64 = 7071; // 2^-(MIN_ENTROPY_MILLIBITS / 1000)
    const _: () = assert!(MIN_ENTROPY_MILLIBITS == 500);
    (pu_x10000 <= P_MAX_X10000, pu_x10000)
}

impl JitterRng {
    /// One conditioned 32-byte block, or `None` when a health test failed.
    fn block(&self, out: &mut [u8; 32]) -> bool {
        let mut pool = self.pool.lock();
        let mut health = Health::new();
        let mut h = Sha256::new();
        h.update(&BLOCKS.fetch_add(1, Ordering::Relaxed).to_le_bytes());
        if let Some(seed) = self.seed {
            h.update(seed);
        }
        for _ in 0..SAMPLES_PER_BLOCK {
            let s = pool.sample();
            health.feed(s);
            h.update(&s.to_le_bytes());
        }
        if health.failed {
            return false;
        }
        *out = h.finalize();
        true
    }
}

impl EntropySource for JitterRng {
    fn fill(&self, out: &mut [u8]) -> usize {
        let mut written = 0;
        let mut block = [0u8; 32];
        while written < out.len() {
            if !self.block(&mut block) {
                warn!("apple-rng: health test failed; no entropy returned");
                block.fill(0);
                return 0;
            }
            let take = (out.len() - written).min(block.len());
            out[written..written + take].copy_from_slice(&block[..take]);
            written += take;
        }
        block.fill(0);
        written
    }
}

pub fn init() {
    if entropy::available() {
        return;
    }
    let fdt = dtb::get();
    let Some(pool_words) = PLATFORMS
        .iter()
        .find_map(|(compat, words)| fdt.find_compatible(compat).next().map(|_| *words))
    else {
        return;
    };
    let Some(next) = build_cycle(pool_words) else {
        warn!("apple-rng: no memory for the sampling pool; no entropy source");
        return;
    };
    let mut pool = Pool { next, cursor: 0 };

    let mut samples = Vec::new();
    if samples.try_reserve_exact(STARTUP_SAMPLES).is_err() {
        warn!("apple-rng: no memory for the startup test; no entropy source");
        return;
    }
    let mut health = Health::new();
    for _ in 0..STARTUP_SAMPLES {
        let s = pool.sample();
        health.feed(s);
        samples.push(s);
    }
    let (mcv_pass, pu) = mcv_ok(&samples);
    let (lo, hi) = samples
        .iter()
        .fold((u64::MAX, 0), |(lo, hi), &s| (lo.min(s), hi.max(s)));
    if health.failed || !mcv_pass {
        warn!(
            "apple-rng: startup test failed (health {}, most common value p<={}.{:04}, ticks {}..{}); no entropy source: SSH and TLS stay off",
            if health.failed { "FAIL" } else { "ok" },
            pu / 10000,
            pu % 10000,
            lo,
            hi
        );
        return;
    }
    let seed = fdt
        .chosen()
        .and_then(|c| c.prop("rng-seed").or_else(|| c.prop("random-seed")));
    let rng = RNG.call_once(|| JitterRng {
        pool: Mutex::new(pool),
        seed,
    });
    entropy::register(rng);
    info!(
        "apple-rng: memory-latency jitter source registered (most common value p<={}.{:04}, ticks {}..{}{})",
        pu / 10000,
        pu % 10000,
        lo,
        hi,
        if seed.is_some() {
            ", + boot rng-seed"
        } else {
            ""
        }
    );
}
