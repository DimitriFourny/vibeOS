//! The kernel CSPRNG: random bytes for the kernel ([`fill`]) and for userspace (the `RANDOM`
//! syscall, [`fill_user`]).
//!
//! Design (Linux's `crng` split, built from `vibe_crypto::rand::Csprng`, a ChaCha20
//! fast-key-erasure generator):
//!
//! * One **base generator** behind a spin lock. It is seeded from the entropy source
//!   (`drivers::entropy`, virtio-rng) on first use and reseeded — SHA-256 of its key and 32
//!   fresh bytes — when it is used more than [`RESEED_INTERVAL_NS`] after the last (re)seed.
//!   An idle system never touches the entropy device.
//! * Each request takes the lock only long enough to draw a fresh 32-byte key from the base
//!   (whose key is replaced as it goes), then expands that key in a private generator on its
//!   own stack, outside the lock. So CPUs contend for a few hundred nanoseconds per request,
//!   not per byte, and a large request does not stall the others.
//! * **Fails closed**: without an entropy source nothing is ever seeded and every request
//!   returns `UNSUPPORTED`, never weak output. A periodic reseed that cannot read the device
//!   keeps the current (already secure) state and tries again an interval later.
//!
//! The entropy source sleeps, so seeding happens under a sleeping mutex taken before the
//! spin lock, never inside it; only thread context may ask for bytes (all callers are
//! syscalls and kernel threads).

use vibe_crypto::rand::Csprng;
use vibe_crypto::zeroize::Zeroize;

use crate::drivers::entropy;
use crate::object::{Error, KResult};
use crate::proc::usercopy::{check_range, copy_to_user};
use crate::sync::{Mutex, SpinLock};
use crate::{info, time, warn};

/// Reseed the base generator at most this often (Linux's `crng` uses the same minute).
pub const RESEED_INTERVAL_NS: u64 = 60_000_000_000;

struct Base {
    rng: Option<Csprng>,
    /// Monotonic time from which the next request reseeds (one interval after the last
    /// attempt).
    reseed_at: u64,
}

static BASE: SpinLock<Base> = SpinLock::new(Base {
    rng: None,
    reseed_at: 0,
});

/// Serializes seeding (it reads the entropy device, which sleeps).
static SEEDER: Mutex<()> = Mutex::new(());

/// `(seeded, reseed due)`.
fn state(now: u64) -> (bool, bool) {
    let b = BASE.lock();
    let seeded = b.rng.is_some();
    (seeded, !seeded || now >= b.reseed_at)
}

/// Seeds the base generator if needed, reseeds it if due. `UNSUPPORTED` if it is still
/// unseeded afterwards (no entropy source).
fn maybe_reseed() -> KResult<()> {
    let (seeded, due) = state(time::now_ns());
    if !due {
        return Ok(());
    }
    // A seeded generator is fine to use while another thread reseeds it; an unseeded one is
    // not, so then wait for the seeder.
    let _g = if seeded {
        match SEEDER.try_lock() {
            Some(g) => g,
            None => return Ok(()),
        }
    } else {
        SEEDER.lock()
    };
    let (seeded, due) = state(time::now_ns());
    if !due {
        return Ok(());
    }
    let mut e = [0u8; 32];
    let got = entropy::fill(&mut e);
    let mut first = false;
    {
        let mut b = BASE.lock();
        b.reseed_at = time::now_ns() + RESEED_INTERVAL_NS;
        if got == e.len() {
            match b.rng.as_mut() {
                Some(r) => r.reseed(&e),
                None => {
                    // Built with a zero key, then rekeyed where it lives: a generator made
                    // from `e` and moved in would leave a copy of the seed on this stack.
                    b.rng.insert(Csprng::new(&[0; 32])).rekey(&e);
                    first = true;
                }
            }
        }
    }
    e.zeroize();
    if first {
        info!("random: CSPRNG seeded from the entropy source");
    } else if got != e.len() && seeded {
        warn!(
            "random: reseed failed (entropy source returned {} bytes)",
            got
        );
    }
    if seeded || first {
        Ok(())
    } else {
        Err(Error::UNSUPPORTED)
    }
}

/// Keys `rng` (in place, so no copy of the key travels in a returned value) with a fresh
/// one-use key from the base generator.
fn request_rng(rng: &mut Csprng) -> KResult<()> {
    maybe_reseed()?;
    let mut key = [0u8; 32];
    {
        let mut b = BASE.lock();
        let base = b.rng.as_mut().ok_or(Error::UNSUPPORTED)?;
        base.fill(&mut key);
    }
    rng.rekey(&key);
    key.zeroize();
    Ok(())
}

/// Fills `out` with random bytes, or fails with `UNSUPPORTED` (no entropy source). May sleep
/// (the first call, and reseeds, read the entropy device).
pub fn fill(out: &mut [u8]) -> KResult<()> {
    let mut rng = Csprng::new(&[0; 32]);
    request_rng(&mut rng)?;
    rng.fill(out);
    Ok(())
}

/// Whether [`fill`] can succeed (seeds the generator if it can).
#[allow(dead_code)] // used by self-tests; kept for future in-kernel users
pub fn available() -> bool {
    maybe_reseed().is_ok()
}

/// The `RANDOM` syscall: fills `len` bytes at user address `addr`. Checks availability even
/// for `len == 0`, so userspace can probe. `FAULT` may leave a prefix written.
pub fn fill_user(addr: usize, len: usize) -> KResult<()> {
    check_range(addr, len)?;
    let mut rng = Csprng::new(&[0; 32]);
    request_rng(&mut rng)?;
    let mut buf = [0u8; 1024];
    let mut done = 0;
    let r = loop {
        if done == len {
            break Ok(());
        }
        let n = (len - done).min(buf.len());
        rng.fill(&mut buf[..n]);
        if let Err(e) = copy_to_user(addr + done, &buf[..n]) {
            break Err(e);
        }
        done += n;
    };
    buf.zeroize();
    r
}

// ---- self-tests --------------------------------------------------------------------------------

crate::ktest!(
    fn csprng_known_answer() {
        // The generator on the kernel target's code generation (softfloat, integer only):
        // seed 0 hands out ChaCha20 keystream bytes 32.. of key 0, nonce 0 (RFC 8439 A.1 #1).
        let mut r = Csprng::new(&[0; 32]);
        let mut out = [0u8; 32];
        r.fill(&mut out);
        assert_eq!(
            out,
            [
                0xda, 0x41, 0x59, 0x7c, 0x51, 0x57, 0x48, 0x8d, 0x77, 0x24, 0xe0, 0x3f, 0xb8, 0xd8,
                0x4a, 0x37, 0x6a, 0x43, 0xb8, 0xf4, 0x15, 0x18, 0xa1, 0x1c, 0xc3, 0x87, 0xb6, 0x69,
                0xb2, 0xee, 0x65, 0x86,
            ]
        );
    }
);

crate::ktest!(
    fn kernel_random_fill() {
        let mut a = [0u8; 100];
        let mut b = [0u8; 100];
        if !entropy::available() {
            // Fail closed: no entropy source, no output.
            assert_eq!(fill(&mut a).err(), Some(Error::UNSUPPORTED));
            assert!(a.iter().all(|&x| x == 0));
            assert!(!available());
            crate::kprint!("  no entropy source: fails closed\n");
            return;
        }
        assert!(available());
        fill(&mut a).unwrap();
        fill(&mut b).unwrap();
        assert!(a != b && a.iter().any(|&x| x != 0));
        // A large request (direct path) and an odd one.
        let mut big = alloc::vec![0u8; 70_000];
        fill(&mut big).unwrap();
        assert!(big[..64] != big[64..128] && big[69_936..] != [0u8; 64]);
        let mut odd = [0u8; 3];
        fill(&mut odd).unwrap();
        // A due reseed (forced) happens on the next request and the output goes on.
        BASE.lock().reseed_at = 0;
        let before = time::now_ns();
        fill(&mut a).unwrap();
        assert!(BASE.lock().reseed_at >= before + RESEED_INTERVAL_NS);
        assert!(a != b);
    }
);
