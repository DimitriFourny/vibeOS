//! Erasing secrets: what is guaranteed, and what is not.
//!
//! **Guaranteed** (checked by tests that read memory after the fact):
//! * Every secret-holding type — `x25519::{SecretKey, SharedSecret}`, `ed25519::SigningKey`,
//!   `Scalar`, the MAC/AEAD/cipher/hash states, `Hkdf`, `Csprng`, sealing/opening keys,
//!   [`Zeroizing`] — erases its own memory when dropped: every element is cleared with a
//!   volatile write the compiler may not elide, followed by a `SeqCst` compiler fence (the
//!   construction of the `zeroize` crate). Erasure happens where the value is dropped.
//! * The entry points that run long computations on long-term secrets —
//!   `ed25519::SigningKey::{from_seed, sign}` (and `generate`), `x25519::x25519_unchecked`,
//!   `x25519::SecretKey::{public_key, agree, diffie_hellman}` — do the work in an
//!   `#[inline(never)]` function and then call [`scrub_stack`], which overwrites
//!   [`STACK_SCRUB_BYTES`] of the dead stack below the entry point (libsodium's
//!   `sodium_stackzero` pattern) and, on aarch64, clears the caller-saved registers. The
//!   fixed-window scalar multiplication also erases its table and accumulator explicitly.
//!   `tests/stack_residue.rs` (host) and `t_crypto` (target) scan the dead stack for every
//!   form of the secrets (bytes, clamped and reduced scalars, 51/52-bit limbs, the nonce) in
//!   the dev and release profiles.
//! * `SecretKey::agree` never returns the shared secret: it is lent to a KDF closure and
//!   erased, and the closure's frames are inside the scrubbed region.
//! * AEAD keys keyed **in place** — `Aes128Gcm`/`Aes256Gcm`/`ChaCha20Poly1305::unkeyed()` put
//!   where the key will live (e.g. a boxed `SealingKey`/`OpeningKey`), then keyed there with
//!   `set_key` — exist in that one place: AES round keys and GCM's `H` are written straight
//!   into it, the expansion's temporaries are erased and its dead stack scrubbed, GHASH keeps
//!   `H` only in the key (each message has its own erased accumulator). `tests/stack_residue.rs`
//!   and `t_crypto` find neither the key, nor round-key words of a middle and of the last
//!   round, nor `H` in dead stack after keying alone and after sealing and opening records
//!   (dev and release).
//!
//! **Not guaranteed:**
//! * Copies a *caller* makes, including the bytes a move of a returned secret value leaves in
//!   the frames it passes through (`SigningKey::from_seed`, `diffie_hellman` return values,
//!   and the AEADs' `new(key)`: an AES-GCM key built by `new` and moved into a `SealingKey`
//!   leaves one to three copies of its round keys and `H` in dead stack — the security review's
//!   measurement, kept as a test; unoptimized builds move more). Keep long-lived keys in one
//!   place (key AEADs in place, above); prefer `agree`.
//! * Stack residue of the other operations (HMAC, HKDF, Poly1305, ChaCha20, the per-record AES
//!   and GHASH work, the CSPRNG): they erase their own states and buffers (counter blocks,
//!   keystream, the bitsliced state, `Y`), but compiler spills in their frames are not
//!   scrubbed (none of the AES key material shows up there in the residue tests).
//! * Callee-saved registers and stack beyond `STACK_SCRUB_BYTES` (a computation deeper than
//!   that fails the `stack_depth` unit test); memory the OS copied (swap, core dumps — vibeOS
//!   has neither today); the kernel, which uses only the CSPRNG and erases its keys and
//!   buffers explicitly.

use core::ops::{Deref, DerefMut};
use core::sync::atomic::{Ordering, compiler_fence};

pub trait Zeroize {
    fn zeroize(&mut self);
}

macro_rules! zeroize_int {
    ($($t:ty),*) => {$(
        impl Zeroize for $t {
            #[inline]
            fn zeroize(&mut self) {
                // SAFETY: `self` is a valid, aligned, exclusive reference.
                unsafe { core::ptr::write_volatile(self, 0) };
                compiler_fence(Ordering::SeqCst);
            }
        }
    )*};
}

zeroize_int!(u8, u32, u64, u128, usize, i8);

macro_rules! zeroize_slice {
    ($($t:ty),*) => {$(
        impl Zeroize for [$t] {
            #[inline]
            fn zeroize(&mut self) {
                for x in self.iter_mut() {
                    // SAFETY: each element is a valid, aligned, exclusive reference.
                    unsafe { core::ptr::write_volatile(x, 0) };
                }
                compiler_fence(Ordering::SeqCst);
            }
        }
    )*};
}

zeroize_slice!(u8, u32, u64, u128, i8);

impl<T, const N: usize> Zeroize for [T; N]
where
    [T]: Zeroize,
{
    #[inline]
    fn zeroize(&mut self) {
        self.as_mut_slice().zeroize();
    }
}

/// Stack bytes below its caller that [`scrub_stack`] overwrites. The deepest secret-handling
/// computation here (Ed25519 signing) uses about 4.4 KB in the dev profile and 4 KB in release
/// (aarch64, measured by the `stack_depth` unit test, which fails if one ever needs more than
/// two thirds of this; `t_crypto` measures the target too). A thread that signs therefore needs
/// about 13 KB of stack, within `vibe_rt`'s 16 KiB minimum.
pub const STACK_SCRUB_BYTES: usize = 8 * 1024;

/// Overwrites [`STACK_SCRUB_BYTES`] of the stack below the caller's frame with zeros: the
/// dead frames of the computation the caller just finished (libsodium's `sodium_stackzero`
/// pattern). Out of line, so its own frame is exactly that region; volatile, so the stores are
/// not elided. Call it from a thin wrapper right after an `#[inline(never)]` function that did
/// the secret work.
///
/// On aarch64 it also clears the caller-saved registers (x0-x17 and, with NEON, v0-v7 and
/// v16-v31): after the secret computation returns, intermediate values stay in them, and the
/// caller's next spill would write them back to the stack. Callee-saved registers were
/// restored by the computation to their earlier values. (x18 is the platform register on
/// some systems and is left alone.)
#[inline(never)]
pub fn scrub_stack() {
    let mut buf = [0u64; STACK_SCRUB_BYTES / 8];
    buf.zeroize();
    clear_scratch_registers();
    #[cfg(any(test, feature = "testing"))]
    crate::testing::note_scrub();
}

/// In testing builds, reports whether a temporary (an array of integers) is all zero right
/// after its erasure ([`crate::testing`]); nothing otherwise.
macro_rules! erasure_probe {
    ($x:expr) => {
        #[cfg(any(test, feature = "testing"))]
        crate::testing::note_erased($x.iter().all(|v| *v == 0));
    };
}
pub(crate) use erasure_probe;

#[cfg(target_arch = "aarch64")]
#[inline(always)]
fn clear_scratch_registers() {
    // SAFETY: only writes registers the AAPCS64 lets any call clobber, all declared as
    // clobbered outputs; touches no memory and no stack.
    unsafe {
        core::arch::asm!(
            "mov x0, xzr", "mov x1, xzr", "mov x2, xzr", "mov x3, xzr", "mov x4, xzr",
            "mov x5, xzr", "mov x6, xzr", "mov x7, xzr", "mov x8, xzr", "mov x9, xzr",
            "mov x10, xzr", "mov x11, xzr", "mov x12, xzr", "mov x13, xzr", "mov x14, xzr",
            "mov x15, xzr", "mov x16, xzr", "mov x17, xzr",
            out("x0") _, out("x1") _, out("x2") _, out("x3") _, out("x4") _, out("x5") _,
            out("x6") _, out("x7") _, out("x8") _, out("x9") _, out("x10") _, out("x11") _,
            out("x12") _, out("x13") _, out("x14") _, out("x15") _, out("x16") _,
            out("x17") _,
            options(nomem, nostack, preserves_flags),
        );
    }
    #[cfg(target_feature = "neon")]
    // SAFETY: as above, for the caller-saved SIMD registers.
    unsafe {
        core::arch::asm!(
            "movi v0.2d, #0", "movi v1.2d, #0", "movi v2.2d, #0", "movi v3.2d, #0",
            "movi v4.2d, #0", "movi v5.2d, #0", "movi v6.2d, #0", "movi v7.2d, #0",
            "movi v16.2d, #0", "movi v17.2d, #0", "movi v18.2d, #0", "movi v19.2d, #0",
            "movi v20.2d, #0", "movi v21.2d, #0", "movi v22.2d, #0", "movi v23.2d, #0",
            "movi v24.2d, #0", "movi v25.2d, #0", "movi v26.2d, #0", "movi v27.2d, #0",
            "movi v28.2d, #0", "movi v29.2d, #0", "movi v30.2d, #0", "movi v31.2d, #0",
            out("v0") _, out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _,
            out("v6") _, out("v7") _, out("v16") _, out("v17") _, out("v18") _,
            out("v19") _, out("v20") _, out("v21") _, out("v22") _, out("v23") _,
            out("v24") _, out("v25") _, out("v26") _, out("v27") _, out("v28") _,
            out("v29") _, out("v30") _, out("v31") _,
            options(nomem, nostack, preserves_flags),
        );
    }
}

#[cfg(not(target_arch = "aarch64"))]
#[inline(always)]
fn clear_scratch_registers() {}

/// A value erased when dropped (for temporary secret buffers).
pub struct Zeroizing<T: Zeroize>(T);

impl<T: Zeroize> Zeroizing<T> {
    pub fn new(v: T) -> Self {
        Zeroizing(v)
    }
}

impl<T: Zeroize> Deref for Zeroizing<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: Zeroize> DerefMut for Zeroizing<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T: Zeroize> Drop for Zeroizing<T> {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

#[cfg(all(test, target_arch = "aarch64"))]
mod tests {
    extern crate std;
    use super::STACK_SCRUB_BYTES;
    use crate::testing::{copy_dead_stack, paint_stack};

    const REGION: usize = 64 * 1024;

    /// Bytes of stack `f` used below the caller: paint, run, see how deep the paint is gone.
    fn depth(f: impl Fn()) -> usize {
        paint_stack::<REGION>(0xa5);
        f();
        let mut seen = std::vec![0u8; REGION];
        // SAFETY: the test thread's stack (1 MiB or more) has REGION bytes below this frame.
        unsafe { copy_dead_stack(&mut seen) };
        let first = seen.iter().position(|&b| b != 0xa5).unwrap_or(REGION);
        REGION - first
    }

    /// The scrub covers the deepest secret computation with a margin (each must stay within
    /// two thirds of it).
    #[test]
    fn stack_depth() {
        let seed = [7u8; 32];
        let k = crate::ed25519::SigningKey::derive(&seed);
        let measures = [
            (
                "ed25519 key from seed",
                depth(|| {
                    core::hint::black_box(crate::ed25519::SigningKey::derive(&seed));
                }),
            ),
            (
                "ed25519 sign",
                depth(|| {
                    core::hint::black_box(k.sign_inner(b"message"));
                }),
            ),
            (
                "x25519 ladder",
                depth(|| {
                    core::hint::black_box(crate::x25519::ladder(&seed, &crate::x25519::BASEPOINT));
                }),
            ),
        ];
        for (what, d) in measures {
            std::eprintln!("{what}: {d} bytes of stack (scrub covers {STACK_SCRUB_BYTES})");
            assert!(d > 256, "{what}: measurement failed ({d})");
            assert!(
                d * 3 <= STACK_SCRUB_BYTES * 2,
                "{what} uses {d} bytes: raise STACK_SCRUB_BYTES"
            );
        }
        // And the scrub itself overwrites what it claims.
        let d = depth(super::scrub_stack);
        assert!(d >= STACK_SCRUB_BYTES, "scrub reached {d}");
    }
}
