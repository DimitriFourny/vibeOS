//! Hardware timing-jitter entropy source for Apple Silicon (`apple,t7000` / `n61`).
//!
//! On QEMU, `virtio-rng` seeds `kernel::random`. On bare-metal iPhone 6 (`n61`) there is no
//! `virtio-rng`; without an `EntropySource`, `random::fill` fails closed and `/bin/sshd`,
//! TLS 1.3 (`curl`/`web`/`agent`), and `vibe-net` ISNs cannot run.
//!
//! This driver only registers when running on an Apple platform AND no other entropy source
//! has registered yet. It harvests CPU/cache timing jitter from `CNTVCT_EL0` mixed with
//! SHA-256 across non-deterministic microarchitectural latencies and boot parameters.

use core::sync::atomic::{AtomicU64, Ordering};

use vibe_crypto::hash::{Hash, Sha256};

use crate::drivers::entropy::{self, EntropySource};
use crate::{bootargs, dtb, info, time};

struct AppleJitterRng;

static COUNTER: AtomicU64 = AtomicU64::new(1);
static RNG: AppleJitterRng = AppleJitterRng;

fn sample_jitter_block(seq: u64) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(&seq.to_le_bytes());
    h.update(&time::ticks().to_le_bytes());
    h.update(&time::now_ns().to_le_bytes());
    h.update(bootargs::get().as_bytes());

    // Small memory-stride jitter loop: cache/pipeline/IRQ timing variations perturb the
    // low bits of CNTVCT_EL0 across rounds.
    let mut scratch = [0u64; 64];
    let mut acc = time::ticks() ^ seq.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    for round in 0..64u64 {
        let t0 = time::ticks();
        let idx = ((acc ^ round) as usize) & 63;
        scratch[idx] = scratch[idx].wrapping_add(t0 ^ acc);
        acc = acc.rotate_left(13) ^ scratch[(idx + 17) & 63];
        // SAFETY: `isb` is an architectural pipeline synchronization barrier with no side effects.
        unsafe { core::arch::asm!("isb", options(nomem, nostack)) };
        let t1 = time::ticks();
        let delta = t1.wrapping_sub(t0);
        h.update(&t1.to_le_bytes());
        h.update(&delta.to_le_bytes());
        h.update(&acc.to_le_bytes());
    }
    h.finalize()
}

impl EntropySource for AppleJitterRng {
    fn fill(&self, out: &mut [u8]) -> usize {
        let mut written = 0;
        while written < out.len() {
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let block = sample_jitter_block(seq);
            let take = (out.len() - written).min(block.len());
            out[written..written + take].copy_from_slice(&block[..take]);
            written += take;
        }
        written
    }
}

pub fn init() {
    if entropy::available() {
        return;
    }
    let fdt = dtb::get();
    let is_apple = fdt.find_compatible("apple,t7000").next().is_some()
        || fdt.find_compatible("apple,arm-platform").next().is_some();
    if !is_apple {
        return;
    }
    entropy::register(&RNG);
    info!("apple-rng: registered hardware timing-jitter entropy source (enables SSH/TLS)");
}
