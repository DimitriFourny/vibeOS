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

// ---- AEAD keys ---------------------------------------------------------------------------

const K128: [u8; 16] = [
    0x3c, 0xa1, 0x77, 0x05, 0x9e, 0x42, 0xd8, 0x6b, 0x11, 0xf0, 0x2e, 0x93, 0x5a, 0xc7, 0x88, 0x14,
];
const K256: [u8; 32] = [
    0xd1, 0x5e, 0x02, 0x9b, 0x46, 0xe8, 0x7a, 0x33, 0xc0, 0x19, 0xfd, 0x64, 0x2b, 0xb7, 0x80, 0x5f,
    0x92, 0x0e, 0x6d, 0xa4, 0x37, 0xcb, 0x58, 0x01, 0xef, 0x76, 0x2a, 0x9d, 0x43, 0xb8, 0x15, 0xc6,
];

fn words(w: &[u64]) -> Vec<u8> {
    w.iter().flat_map(|x| x.to_ne_bytes()).collect()
}

/// The raw key, two words of a middle round key, two of the last, and H as stored.
#[inline(never)]
fn aes_needles(key: &[u8]) -> Vec<(&'static str, Vec<u8>)> {
    use vibe_crypto::testing::{aes_round_key_words, gcm_h_words};
    let rounds = if key.len() == 16 { 10 } else { 14 };
    let mid = aes_round_key_words(key, 5);
    let last = aes_round_key_words(key, rounds);
    let h = gcm_h_words(key);
    vec![
        ("raw key", key[..16].to_vec()),
        ("middle round key words 0-1", words(&mid[..2])),
        ("middle round key words 4-5", words(&mid[4..6])),
        ("last round key words 2-3", words(&last[2..4])),
        ("last round key words 6-7", words(&last[6..8])),
        ("H high word", h[0].to_ne_bytes().to_vec()),
        ("H low word", h[1].to_ne_bytes().to_vec()),
    ]
}

/// The construction the review measured: `new` then moved into the sequence keys.
#[inline(never)]
fn aes128_by_value() -> u8 {
    use vibe_crypto::aead::{Aes128Gcm, OpeningKey, SealingKey};
    let mut s = SealingKey::new(Aes128Gcm::new(&K128), &[7u8; 12]);
    let mut buf = [0x55u8; 200];
    let t = s.seal_in_place(b"aad", &mut buf).unwrap();
    let mut o = OpeningKey::new(Aes128Gcm::new(&K128), &[7u8; 12]);
    let tb: [u8; 16] = t.as_bytes().try_into().unwrap();
    o.open_in_place(b"aad", &mut buf, &tb).unwrap();
    buf[0]
}

/// The documented limitation of `new` (keys returned by value, then moved): copies of the
/// round keys and of `H` may remain in the frames the value moved through (the review's
/// finding; `--nocapture` prints how many). The raw key itself never does.
#[test]
fn aes_gcm_new_by_value_residue_is_the_documented_one() {
    let needles = aes_needles(&K128);
    let mut dead = vec![0u8; REGION];
    paint_stack::<REGION>(0);
    std::hint::black_box(aes128_by_value());
    // SAFETY: the test thread's stack (1 MiB or more) has REGION bytes below this frame.
    unsafe { copy_dead_stack(&mut dead) };
    for (what, n) in &needles {
        let c = dead.windows(n.len()).filter(|w| *w == &n[..]).count();
        eprintln!("new() then moved: {what}: {c} copies");
        if *what == "raw key" {
            assert_eq!(c, 0, "the raw key is never copied");
        }
    }
}

/// Keys a boxed sequence key in place (the way vibe-tls does), seals and opens a few records,
/// drops everything.
#[inline(never)]
fn in_place<A: vibe_crypto::aead::Aead>(unkeyed: fn() -> A, key: &A::Key) -> u8 {
    use vibe_crypto::aead::{OpeningKey, SealingKey};
    let mut s = Box::new(SealingKey::new(unkeyed(), &[7u8; 12]));
    s.set_key(key).unwrap();
    let mut o = Box::new(OpeningKey::new(unkeyed(), &[7u8; 12]));
    o.set_key(key).unwrap();
    let mut acc = 0u8;
    for n in [0usize, 1, 64, 200, 1500] {
        let mut buf = vec![0x55u8; n];
        let t = s.seal_in_place(b"aad", &mut buf).unwrap();
        let tb: [u8; 16] = t.as_bytes().try_into().unwrap();
        o.open_in_place(b"aad", &mut buf, &tb).unwrap();
        acc ^= buf.first().copied().unwrap_or(0);
    }
    acc
}

fn residue_of(needles: &[(&str, Vec<u8>)], f: impl Fn() -> u8) -> Vec<String> {
    let mut dead = vec![0u8; REGION];
    paint_stack::<REGION>(0);
    std::hint::black_box(f());
    // SAFETY: the test thread's stack (1 MiB or more) has REGION bytes below this frame.
    unsafe { copy_dead_stack(&mut dead) };
    found(&dead, needles)
}

#[test]
fn aes128_gcm_keyed_in_place_leaves_no_key_material() {
    use vibe_crypto::aead::Aes128Gcm;
    let needles = aes_needles(&K128);
    let left = residue_of(&needles, || in_place(Aes128Gcm::unkeyed, &K128));
    assert!(left.is_empty(), "AES-128-GCM left: {left:?}");
}

#[test]
fn aes256_gcm_keyed_in_place_leaves_no_key_material() {
    use vibe_crypto::aead::Aes256Gcm;
    let needles = aes_needles(&K256);
    let mut n2 = needles.clone();
    n2.push(("raw key, second half", K256[16..].to_vec()));
    let left = residue_of(&n2, || in_place(Aes256Gcm::unkeyed, &K256));
    assert!(left.is_empty(), "AES-256-GCM left: {left:?}");
}

#[test]
fn chacha20_poly1305_keyed_in_place_leaves_no_key() {
    use vibe_crypto::aead::ChaCha20Poly1305;
    let needles = vec![
        ("key, first half", K256[..16].to_vec()),
        ("key, second half", K256[16..].to_vec()),
    ];
    let left = residue_of(&needles, || in_place(ChaCha20Poly1305::unkeyed, &K256));
    assert!(left.is_empty(), "ChaCha20-Poly1305 left: {left:?}");
}

/// `chacha20-poly1305@openssh.com` keyed in a box (the way vibe-ssh does), then packets; the
/// last operation is `last` (0 seal, 1 decrypt_length, 2 open), so its frames are the ones
/// left below.
#[inline(never)]
fn openssh_in_place(last: u8) -> u8 {
    use vibe_crypto::aead::ChaCha20Poly1305OpenSsh;
    let mut c = Box::new(ChaCha20Poly1305OpenSsh::unkeyed());
    c.set_key(&K64);
    let mut acc = 0u8;
    for seq in 0..3u32 {
        let mut p = vec![0u8; 4 + 1500];
        p[..4].copy_from_slice(&1500u32.to_be_bytes());
        let t = c.seal_in_place(seq, &mut p).unwrap();
        if last == 0 {
            return p[5];
        }
        acc ^= c.decrypt_length(seq, p[..4].try_into().unwrap()).unwrap() as u8;
        if last == 1 {
            return acc;
        }
        c.open_in_place(seq, &mut p, &t.into_bytes()).unwrap();
        acc ^= p[5];
    }
    acc
}

const K64: [u8; 64] = {
    let mut k = [0u8; 64];
    let mut i = 0;
    while i < 64 {
        k[i] = (i as u8).wrapping_mul(29).wrapping_add(0x41);
        i += 1;
    }
    k
};

#[test]
fn chacha20_poly1305_openssh_keyed_in_place_leaves_no_key() {
    let needles: Vec<(&str, Vec<u8>)> = (0..4)
        .map(|q| ("key quarter", K64[16 * q..16 * (q + 1)].to_vec()))
        .collect();
    for last in 0..3 {
        let left = residue_of(&needles, || openssh_in_place(last));
        assert!(left.is_empty(), "openssh (last op {last}) left: {left:?}");
    }
}

/// Keying alone (no record afterwards to overwrite its frames): the expansion's own dead
/// stack must hold no round key.
#[inline(never)]
fn key_only_128() -> u8 {
    use vibe_crypto::aead::{Aes128Gcm, SealingKey};
    let mut s = Box::new(SealingKey::new(Aes128Gcm::unkeyed(), &[7u8; 12]));
    s.set_key(&K128).unwrap();
    s.is_keyed() as u8
}

#[test]
fn aes_gcm_set_key_alone_leaves_no_key_material() {
    let needles = aes_needles(&K128);
    let left = residue_of(&needles, key_only_128);
    assert!(left.is_empty(), "set_key left: {left:?}");
}
