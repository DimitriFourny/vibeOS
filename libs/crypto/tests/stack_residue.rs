//! No secret survives in dead stack after the secret-handling entry points return (the
//! security review found limbs of the long-term scalar and of the signing nonce there; a
//! leaked nonce plus a public signature gives the key).
//!
//! Method (the review's probe, made sound): zero 64 KiB of stack, run the operation in a
//! frame of its own, then copy the dead stack below with `testing::copy_dead_stack` (an asm
//! read: no uninitialized memory goes through Rust) and look for every form of the secrets —
//! raw bytes, the SHA-512 expansion, the clamped scalar, the scalar mod L, the 52-bit limbs of
//! the scalar and of the nonce, the X25519 secret, its clamped form and the shared secret and
//! its first 51-bit limb. aarch64 hosts only (the same check runs on the target in t_crypto).
#![cfg(target_arch = "aarch64")]

use vibe_crypto::curve25519::scalar::Scalar;
use vibe_crypto::ed25519::SigningKey;
use vibe_crypto::hash::{Hash, Sha512};
use vibe_crypto::testing::{copy_dead_stack, paint_stack};
use vibe_crypto::x25519::{self, PublicKey, SecretKey};

const REGION: usize = 64 * 1024;

fn found(hay: &[u8], needles: &[(&str, Vec<u8>)]) -> Vec<String> {
    needles
        .iter()
        .filter_map(|(what, n)| {
            let at: Vec<usize> = hay
                .windows(n.len())
                .enumerate()
                .filter(|(_, w)| *w == &n[..])
                .map(|(i, _)| hay.len() - i)
                .collect();
            (!at.is_empty()).then(|| format!("{what} at {at:?} bytes below"))
        })
        .collect()
}

fn limb52(b: &[u8; 32]) -> Vec<u8> {
    (u64::from_le_bytes(b[..8].try_into().unwrap()) & ((1 << 52) - 1))
        .to_le_bytes()
        .to_vec()
}

#[inline(never)]
fn do_sign(seed: &[u8; 32], msg: &[u8]) -> [u8; 64] {
    let k = SigningKey::from_seed(seed);
    k.sign(msg).to_bytes()
}

#[inline(never)]
fn do_dh(a: &[u8; 32], peer: &[u8; 32]) -> bool {
    let k = SecretKey::from_bytes(a);
    k.diffie_hellman(&PublicKey(*peer)).is_ok()
}

/// Uses the secret the way a protocol does (hashes it) without ever holding it.
#[inline(never)]
fn do_agree(a: &[u8; 32], peer: &[u8; 32]) -> [u8; 32] {
    let k = SecretKey::from_bytes(a);
    k.agree(&PublicKey(*peer), |s| vibe_crypto::hash::Sha256::digest(s))
        .unwrap()
}

const SEED: [u8; 32] = [0x42; 32];
const MSG: &[u8] = b"residue probe";

/// Every form of the Ed25519 secrets, computed out of line so that none of them sits in the
/// test's own registers or frame (which later calls would spill into the region we read).
#[inline(never)]
fn ed25519_needles() -> Vec<(&'static str, Vec<u8>)> {
    let seed = SEED;
    let msg = MSG;
    let h = Sha512::digest(&seed);
    let mut sb: [u8; 32] = h[..32].try_into().unwrap();
    sb[0] &= 248;
    sb[31] &= 127;
    sb[31] |= 64;
    let s = Scalar::from_bytes_mod_order(&sb).to_bytes();
    let prefix: [u8; 32] = h[32..].try_into().unwrap();
    let mut hh = Sha512::new();
    hh.update(&prefix);
    hh.update(msg);
    let rh = hh.finalize();
    let r = Scalar::from_bytes_mod_order_wide(&rh).to_bytes();
    vec![
        ("seed", seed[..16].to_vec()),
        ("SHA-512(seed)", h[..16].to_vec()),
        ("clamped scalar", sb[..16].to_vec()),
        ("s mod L", s[..16].to_vec()),
        ("prefix", prefix[..16].to_vec()),
        ("nonce hash", rh[..16].to_vec()),
        ("nonce r", r[..16].to_vec()),
        ("s limb 0", limb52(&s)),
        ("r limb 0", limb52(&r)),
    ]
}

#[test]
fn ed25519_leaves_no_secret_on_the_stack() {
    let needles = ed25519_needles();
    let mut dead = vec![0u8; REGION];
    paint_stack::<REGION>(0);
    let sig = do_sign(&SEED, MSG);
    // SAFETY: the test thread's stack (1 MiB or more) has REGION bytes below this frame.
    unsafe { copy_dead_stack(&mut dead) };
    std::hint::black_box(sig);
    let left = found(&dead, &needles);
    assert!(left.is_empty(), "left on the stack after signing: {left:?}");
}

const A: [u8; 32] = [0x17; 32];
const B: [u8; 32] = [0x29; 32];

#[inline(never)]
fn x25519_needles() -> Vec<(&'static str, Vec<u8>)> {
    let a = A;
    let b = B;
    let pb = *SecretKey::from_bytes(&b).public_key().as_bytes();
    let shared = x25519::x25519_unchecked(&a, &pb);
    let mut ka = a;
    ka[0] &= 248;
    ka[31] &= 127;
    ka[31] |= 64;
    let l0 = (u64::from_le_bytes(shared[..8].try_into().unwrap()) & ((1 << 51) - 1))
        .to_le_bytes()
        .to_vec();
    vec![
        ("secret key", a[..16].to_vec()),
        ("clamped key", ka[..16].to_vec()),
        ("shared secret", shared[..16].to_vec()),
        ("shared secret limb 0", l0),
    ]
}

#[test]
fn x25519_agree_leaves_no_secret_on_the_stack() {
    let needles = x25519_needles();
    let pb = *SecretKey::from_bytes(&B).public_key().as_bytes();
    let mut dead = vec![0u8; REGION];
    paint_stack::<REGION>(0);
    let h = do_agree(&A, &pb);
    // SAFETY: the test thread's stack (1 MiB or more) has REGION bytes below this frame.
    unsafe { copy_dead_stack(&mut dead) };
    std::hint::black_box(h);
    let left = found(&dead, &needles);
    assert!(
        left.is_empty(),
        "left on the stack after X25519 agree: {left:?}"
    );
}

/// `diffie_hellman` returns the secret by value: no key material may remain, and in an
/// optimized build no copy of the secret either; an unoptimized build may leave copies of
/// the returned value in the frames it was moved through (documented).
#[test]
fn x25519_diffie_hellman_leaves_no_key_material_on_the_stack() {
    let needles = x25519_needles();
    let pb = *SecretKey::from_bytes(&B).public_key().as_bytes();
    let mut dead = vec![0u8; REGION];
    paint_stack::<REGION>(0);
    let ok = do_dh(&A, &pb);
    // SAFETY: the test thread's stack (1 MiB or more) has REGION bytes below this frame.
    unsafe { copy_dead_stack(&mut dead) };
    assert!(ok);
    let left = found(&dead, &needles);
    let allowed = |w: &String| cfg!(debug_assertions) && w.starts_with("shared secret at");
    assert!(
        left.iter().all(allowed),
        "left on the stack after X25519 diffie_hellman: {left:?}"
    );
}
