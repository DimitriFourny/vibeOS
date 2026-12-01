//! Test support, compiled only with the `testing` feature (test builds): reading the dead
//! stack, to check that secrets do not survive there (`tests/stack_residue.rs`, the target
//! suite, the `stack_depth` unit test).

use core::sync::atomic::{AtomicUsize, Ordering};

/// Erasure probes (`tests/erasure_layers.rs`): code that erases a key-derived temporary
/// reports here, in testing builds only, whether it is all zero right after its erasure, and
/// [`crate::zeroize::scrub_stack`] counts its calls. Deterministic, unlike reading the dead
/// stack: a removed `zeroize()` or `scrub_stack()` call shows up as a count.
pub static ERASURES_CHECKED: AtomicUsize = AtomicUsize::new(0);
/// Temporaries found not erased (must stay 0).
pub static ERASURES_MISSED: AtomicUsize = AtomicUsize::new(0);
pub static STACK_SCRUBS: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn note_erased(all_zero: bool) {
    ERASURES_CHECKED.fetch_add(1, Ordering::Relaxed);
    if !all_zero {
        ERASURES_MISSED.fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) fn note_scrub() {
    STACK_SCRUBS.fetch_add(1, Ordering::Relaxed);
}

/// The most [`copy_dead_stack`] will read.
pub const DEAD_STACK_MAX: usize = 64 * 1024;

/// Copies the `out.len()` bytes of stack directly below this function's own frame into `out`.
/// Those bytes belong to frames that have returned. The read happens in assembly, so Rust
/// never reads memory it considers uninitialized.
///
/// # Safety
/// The calling thread must have at least `out.len()` bytes of mapped stack below the caller's
/// frame (test threads have megabytes: the host's 2 MiB test threads, vibeOS's 1 MiB main
/// thread). Reading past the bottom of the stack faults or reads another mapping.
///
/// # Panics
/// If `out.len() > DEAD_STACK_MAX`.
#[cfg(target_arch = "aarch64")]
#[inline(never)]
pub unsafe fn copy_dead_stack(out: &mut [u8]) {
    let n = out.len();
    assert!(n <= DEAD_STACK_MAX, "copy_dead_stack: {n} bytes requested");
    if n == 0 {
        return;
    }
    // SAFETY: the loop reads the `n` bytes just below `sp` — mapped stack of this thread by
    // the caller's contract, below every live frame, not memory any Rust object owns — and
    // writes them to `out`,
    // which is valid for `n` bytes. It uses no stack itself (`nostack`), so it cannot clobber
    // what it reads.
    unsafe {
        core::arch::asm!(
            "mov {src}, sp",
            "sub {src}, {src}, {n}",
            "2:",
            "ldrb {t:w}, [{src}], #1",
            "strb {t:w}, [{dst}], #1",
            "subs {cnt}, {cnt}, #1",
            "b.ne 2b",
            src = out(reg) _,
            n = in(reg) n,
            t = out(reg) _,
            dst = inout(reg) out.as_mut_ptr() => _,
            cnt = inout(reg) n => _,
            options(nostack),
        );
    }
}

/// Fills `N` bytes of stack below the caller with `byte` (volatile stores in an ordinary
/// array), to clear or mark the region before a measurement.
#[inline(never)]
pub fn paint_stack<const N: usize>(byte: u8) {
    let mut buf = [0u8; N];
    for b in buf.iter_mut() {
        // SAFETY: a valid, exclusive reference to a local byte.
        unsafe { core::ptr::write_volatile(b, byte) };
    }
    core::hint::black_box(&buf);
}

/// The bitsliced round-key words of `round` of the AES key `key` (16 or 32 bytes), as an
/// expanded key stores them: needles for the dead-stack searches.
pub fn aes_round_key_words(key: &[u8], round: usize) -> [u64; 8] {
    let k = crate::cipher::aes::AesKey::new(key);
    k.round_words(round)
}

/// `H = AES_K(0)` of GCM as GHASH keeps it: `(h1, h0)` = the first and last 8 bytes,
/// big-endian, as native words.
pub fn gcm_h_words(key: &[u8]) -> [u64; 2] {
    let k = crate::cipher::aes::AesKey::new(key);
    let mut h = [0u8; 16];
    k.encrypt_block(&mut h);
    [
        u64::from_be_bytes(h[..8].try_into().unwrap_or([0; 8])),
        u64::from_be_bytes(h[8..].try_into().unwrap_or([0; 8])),
    ]
}
