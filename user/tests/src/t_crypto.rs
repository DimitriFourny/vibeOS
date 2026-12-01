//! `vibe-crypto` on the target (aarch64 code generation, under HVF and TCG): one known
//! answer per primitive, the `RANDOM` syscall, and throughput numbers.
//!
//! The exhaustive vector suites run on the host (`cargo test -p vibe-crypto`); these check
//! that the same code computes the same answers here.
//!
//! `cargo xtask test --no-rng` boots without virtio-rng and puts `norng` on the command
//! line: then `RANDOM` must fail closed (`UNSUPPORTED`) everywhere.

use alloc::vec;
use alloc::vec::Vec;

use vibe_crypto::aead::ChaCha20Poly1305;
use vibe_crypto::cipher::{ChaCha20, ChaCha20Legacy};
use vibe_crypto::ed25519::{Signature, SigningKey, VerifyingKey};
use vibe_crypto::hash::{Hash, Sha256, Sha384, Sha512};
use vibe_crypto::kdf::HkdfSha256;
use vibe_crypto::mac::{HmacSha256, HmacSha512, Poly1305};
use vibe_crypto::rand::{CryptoRng, Csprng};
use vibe_crypto::x25519::{self, PublicKey, SecretKey};
use vibe_rt::abi::{err, sys as nr, vm};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::vmo::Vmo;
use vibe_rt::{Error, println, random, sysinfo, thread};

use crate::{Test, check, check_eq, raw};

pub static TESTS: &[Test] = &[
    Test {
        name: "crypto::sha2",
        f: sha2,
    },
    Test {
        name: "crypto::hmac_hkdf",
        f: hmac_hkdf,
    },
    Test {
        name: "crypto::chacha20_poly1305",
        f: chacha20_poly1305,
    },
    Test {
        name: "crypto::x25519",
        f: x25519_kat,
    },
    Test {
        name: "crypto::ed25519",
        f: ed25519,
    },
    Test {
        name: "crypto::csprng",
        f: csprng,
    },
    Test {
        name: "crypto::random_syscall",
        f: random_syscall,
    },
    Test {
        name: "crypto::stack_residue",
        f: stack_residue,
    },
    Test {
        name: "crypto::dit",
        f: dit,
    },
    Test {
        name: "crypto::osrng",
        f: osrng,
    },
    Test {
        name: "crypto::random_bad_pointers",
        f: random_bad_pointers,
    },
    Test {
        name: "crypto::random_threads",
        f: random_threads,
    },
    Test {
        name: "bench::crypto",
        f: bench,
    },
];

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn hex_n<const N: usize>(s: &str) -> [u8; N] {
    hex(s).try_into().unwrap()
}

fn sha2() {
    check_eq!(
        Sha256::digest(b"abc").to_vec(),
        hex("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
    );
    check_eq!(
        Sha384::digest(b"abc").to_vec(),
        hex(
            "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7"
        )
    );
    check_eq!(
        Sha512::digest(b"abc").to_vec(),
        hex(
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        )
    );
    // FIPS 180-4: 448-bit message (two blocks with padding), streamed.
    let m = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
    let mut h = Sha256::new();
    h.update(&m[..20]);
    h.update(&m[20..]);
    check_eq!(
        h.finalize().to_vec(),
        hex("248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1")
    );
}

fn hmac_hkdf() {
    // RFC 4231 test case 2.
    let data = b"what do ya want for nothing?";
    check_eq!(
        HmacSha256::mac(b"Jefe", data).as_bytes().to_vec(),
        hex("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843")
    );
    check_eq!(
        HmacSha512::mac(b"Jefe", data).as_bytes().to_vec(),
        hex(
            "164b7a7bfcf819e2e395fbe73b56e0a387bd64222e831fd610270cd7ea2505549758bf75c05a994a6d034f65f8f0e6fdcaeab1a34d4a6b4b636e070a38bce737"
        )
    );
    // RFC 5869 test case 1.
    let k = HkdfSha256::extract(&hex("000102030405060708090a0b0c"), &[0x0b; 22]);
    check_eq!(
        k.prk().to_vec(),
        hex("077709362c2e32df0ddc3f0dc47bba6390b6c73bb50f9c3122ec844ad7c2b3e5")
    );
    let mut okm = [0u8; 42];
    k.expand(&hex("f0f1f2f3f4f5f6f7f8f9"), &mut okm).unwrap();
    check_eq!(
        okm.to_vec(),
        hex("3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865")
    );
}

fn chacha20_poly1305() {
    // RFC 8439 A.2 #2 (first 32 bytes): plain ChaCha20, counter 1.
    let mut key = [0u8; 32];
    key[31] = 1;
    let mut nonce = [0u8; 12];
    nonce[11] = 2;
    let text = b"Any submission to the IETF intended by the Contributor for publication";
    let mut buf = text[..32].to_vec();
    ChaCha20::new(&key, &nonce, 1)
        .apply_keystream(&mut buf)
        .unwrap();
    check_eq!(
        buf,
        hex("a3fbf07df3fa2fde4f376ca23e82737041605d9f4f4f57bd8cff2c1d4b7955ec")
    );
    // The 64-bit-counter layout agrees with RFC 8439 A.1 #1 for an all-zero key.
    let mut z = [0u8; 16];
    ChaCha20Legacy::new(&[0; 32], &[0; 8], 0)
        .apply_keystream(&mut z)
        .unwrap();
    check_eq!(z.to_vec(), hex("76b8e0ada0f13d90405d6ae55386bd28"));
    // RFC 8439 2.5.2: Poly1305.
    let pkey = hex_n::<32>("85d6be7857556d337f4452fe42d506a80103808afb0db2fd4abff6af4149f51b");
    check_eq!(
        Poly1305::mac(&pkey, b"Cryptographic Forum Research Group")
            .as_bytes()
            .to_vec(),
        hex("a8061dc1305136c6c22b8baf0c0127a9")
    );
    // RFC 8439 2.8.2: the AEAD.
    let key: [u8; 32] = core::array::from_fn(|i| 0x80 + i as u8);
    let nonce = hex_n::<12>("070000004041424344454647");
    let aad = hex("50515253c0c1c2c3c4c5c6c7");
    let pt = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
    let aead = ChaCha20Poly1305::new(&key);
    let mut buf = pt.to_vec();
    let tag = aead
        .encrypt_in_place_detached(&nonce, &aad, &mut buf)
        .unwrap();
    check_eq!(
        buf,
        hex(
            "d31a8d34648e60db7b86afbc53ef7ec2a4aded51296e08fea9e2b5a736ee62d63dbea45e8ca9671282fafb69da92728b1a71de0a9e060b2905d6a5b67ecd3b3692ddbd7f2d778b8c9803aee328091b58fab324e4fad675945585808b4831d7bc3ff4def08e4b7a9de576d26586cec64b6116"
        )
    );
    check_eq!(
        tag.as_bytes().to_vec(),
        hex("1ae10b594f09e26a7e902ecbd0600691")
    );
    let mut bad = buf.clone();
    bad[5] ^= 1;
    check!(
        aead.decrypt_in_place_detached(&nonce, &aad, &mut bad, &tag.clone().into_bytes())
            .is_err()
    );
    aead.decrypt_in_place_detached(&nonce, &aad, &mut buf, &tag.into_bytes())
        .unwrap();
    check_eq!(&buf[..], &pt[..]);
}

fn x25519_kat() {
    // RFC 7748 section 5.2, first vector, and one ladder iteration.
    check_eq!(
        x25519::x25519_unchecked(
            &hex_n("a546e36bf0527c9d3b16154b82465edd62144c0ac1fc5a18506a2244ba449ac4"),
            &hex_n("e6db6867583030db3594c1a424b15f7c726624ec26b3353b10a903a6d0ab1c4c"),
        )
        .to_vec(),
        hex("c3da55379de9c6908e94ea4df28d084f32eccf03491c71f754b4075577a28552")
    );
    check_eq!(
        x25519::x25519_unchecked(&x25519::BASEPOINT, &x25519::BASEPOINT).to_vec(),
        hex("422c8e7a6227d7bca1350b3e2bb7279f7897b87bb6854b783c60e80311ae3079")
    );
    // Section 6.1: Diffie-Hellman.
    let a = SecretKey::from_bytes(&hex_n(
        "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a",
    ));
    let b = SecretKey::from_bytes(&hex_n(
        "5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb",
    ));
    let k = hex("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742");
    check_eq!(
        a.diffie_hellman(&b.public_key())
            .unwrap()
            .as_bytes()
            .to_vec(),
        k
    );
    check_eq!(
        b.diffie_hellman(&a.public_key())
            .unwrap()
            .as_bytes()
            .to_vec(),
        k
    );
    // A low-order peer gives the all-zero secret, which is refused.
    check!(a.diffie_hellman(&PublicKey([0; 32])).is_err());
}

fn ed25519() {
    // RFC 8032 section 7.1, tests 1-3.
    for (sk, pk, msg, sig) in [
        (
            "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
            "",
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        ),
        (
            "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
            "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
            "72",
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
        ),
        (
            "c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7",
            "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
            "af82",
            "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a",
        ),
    ] {
        let key = SigningKey::from_seed(&hex_n(sk));
        check_eq!(key.verifying_key().as_bytes().to_vec(), hex(pk));
        let msg = hex(msg);
        let s = key.sign(&msg);
        check_eq!(s.to_bytes().to_vec(), hex(sig));
        let vk = VerifyingKey::from_bytes(&hex_n(pk)).unwrap();
        vk.verify_vartime(&msg, &s).unwrap();
        let mut forged = s.to_bytes();
        forged[40] ^= 1;
        check!(vk.verify_vartime(&msg, &Signature(forged)).is_err());
    }
    // A small-order public key is refused.
    check!(VerifyingKey::from_bytes(&[0; 32]).is_err());
}

fn csprng() {
    // Seed 0 hands out ChaCha20 keystream bytes 32.. of key 0 (RFC 8439 A.1 #1).
    let mut r = Csprng::new(&[0; 32]);
    let mut out = [0u8; 32];
    r.fill(&mut out);
    check_eq!(
        out.to_vec(),
        hex("da41597c5157488d7724e03fb8d84a376a43b8f41518a11cc387b669b2ee6586")
    );
}

/// `norng` on the command line: this machine has no entropy source (`--no-rng`).
fn no_rng() -> bool {
    sysinfo::cmdline().is_ok_and(|c| c.split_whitespace().any(|t| t == "norng"))
}

fn random_syscall() {
    if no_rng() {
        println!("  no entropy source: RANDOM must fail closed");
        let mut b = [0u8; 64];
        check_eq!(random::fill(&mut b).err(), Some(Error::UNSUPPORTED));
        check!(b.iter().all(|&x| x == 0));
        check_eq!(random::fill(&mut []).err(), Some(Error::UNSUPPORTED));
        check!(!random::available());
        check_eq!(random::u64().err(), Some(Error::UNSUPPORTED));
        let mut big = vec![0u8; 100_000];
        check_eq!(random::fill(&mut big).err(), Some(Error::UNSUPPORTED));
        check!(big.iter().all(|&x| x == 0));
        return;
    }
    check!(random::available());
    // Two fills differ.
    let (mut a, mut b) = ([0u8; 32], [0u8; 32]);
    random::fill(&mut a).unwrap();
    random::fill(&mut b).unwrap();
    check!(a != b && a != [0; 32]);
    check!(random::u64().unwrap() != random::u64().unwrap());
    // Odd lengths, each one filled to its last byte (the canary after it untouched).
    for len in [
        1usize, 2, 3, 7, 15, 31, 33, 63, 65, 255, 257, 1023, 1025, 4097,
    ] {
        let mut v = vec![0u8; len + 1];
        v[len] = 0xa5;
        let mut tries = 0;
        // A run of zeros at the end is possible but rare: retry a couple of times.
        loop {
            random::fill(&mut v[..len]).unwrap();
            if v[len - 1] != 0 || tries == 3 {
                break;
            }
            tries += 1;
        }
        check!(v[len - 1] != 0, "len {} ends in zeros", len);
        check_eq!(v[len], 0xa5);
    }
    // Large: 4 MiB in one call; byte values evenly spread (loose bound).
    let mut big = vec![0u8; 4 << 20];
    random::fill(&mut big).unwrap();
    let mut counts = [0u32; 256];
    for x in &big {
        counts[*x as usize] += 1;
    }
    let e = (big.len() / 256) as u32;
    check!(
        counts.iter().all(|&c| c > e - e / 20 && c < e + e / 20),
        "byte histogram off: {:?}",
        &counts[..8]
    );
    // No 16-byte block repeats within it.
    let mut blocks: Vec<&[u8]> = big.chunks(16).collect();
    blocks.sort_unstable();
    check!(blocks.windows(2).all(|w| w[0] != w[1]));
}

/// No secret survives in dead stack after signing or an X25519 agreement, on the target's
/// own code generation (the host test `tests/stack_residue.rs`, here on aarch64-unknown-none).
fn stack_residue() {
    use vibe_crypto::testing::{copy_dead_stack, paint_stack};
    const REGION: usize = 64 * 1024;
    #[inline(never)]
    fn needles() -> Vec<Vec<u8>> {
        let h = Sha512::digest(&[0x42; 32]);
        let mut hh = Sha512::new();
        hh.update(&h[32..]);
        hh.update(b"probe");
        let rh = hh.finalize();
        let r = vibe_crypto::curve25519::Scalar::from_bytes_mod_order_wide(&rh).to_bytes();
        let mut sb: [u8; 32] = h[..32].try_into().unwrap();
        sb[0] &= 248;
        sb[31] &= 127;
        sb[31] |= 64;
        let s = vibe_crypto::curve25519::Scalar::from_bytes_mod_order(&sb).to_bytes();
        let limb = |b: &[u8; 32]| {
            (u64::from_le_bytes(b[..8].try_into().unwrap()) & ((1 << 52) - 1))
                .to_le_bytes()
                .to_vec()
        };
        let pb = *SecretKey::from_bytes(&[0x29; 32]).public_key().as_bytes();
        let shared = x25519::x25519_unchecked(&[0x17; 32], &pb);
        vec![
            vec![0x42; 16],
            h[..16].to_vec(),
            h[32..48].to_vec(),
            rh[..16].to_vec(),
            r[..16].to_vec(),
            s[..16].to_vec(),
            limb(&r),
            limb(&s),
            vec![0x17; 16],
            shared[..16].to_vec(),
        ]
    }
    #[inline(never)]
    fn sign() -> [u8; 64] {
        SigningKey::from_seed(&[0x42; 32]).sign(b"probe").to_bytes()
    }
    #[inline(never)]
    fn agree(pb: &[u8; 32]) -> [u8; 32] {
        SecretKey::from_bytes(&[0x17; 32])
            .agree(&PublicKey(*pb), |s| Sha256::digest(s))
            .unwrap()
    }
    let needles = needles();
    let pb = *SecretKey::from_bytes(&[0x29; 32]).public_key().as_bytes();
    let mut dead = vec![0u8; REGION];
    let found = |dead: &[u8]| {
        needles
            .iter()
            .filter(|n| dead.windows(n.len()).any(|w| w == &n[..]))
            .count()
    };
    paint_stack::<REGION>(0);
    let sig = sign();
    // SAFETY: the test thread's stack (1 MiB or more) has REGION bytes below this frame.
    unsafe { copy_dead_stack(&mut dead) };
    core::hint::black_box(sig);
    check_eq!(found(&dead), 0);
    paint_stack::<REGION>(0);
    let h = agree(&pb);
    // SAFETY: the test thread's stack (1 MiB or more) has REGION bytes below this frame.
    unsafe { copy_dead_stack(&mut dead) };
    core::hint::black_box(h);
    check_eq!(found(&dead), 0);
}

/// `tests child:dit`: 0 if PSTATE.DIT is set in this (user) thread, 1 if clear. Without
/// FEAT_DIT the read is an undefined instruction and the kernel kills the child.
pub fn dit_child() -> i32 {
    let v: u64;
    // SAFETY: reads PSTATE.DIT (MRS s3_3_c4_c2_5, EL0-accessible with FEAT_DIT); no memory.
    unsafe {
        core::arch::asm!("mrs {0}, s3_3_c4_c2_5", out(reg) v, options(nomem, nostack));
    }
    i32::from(v & (1 << 24) == 0)
}

/// User threads run with data-independent timing on every CPU when the CPU has FEAT_DIT
/// (HVF on Apple Silicon; not TCG's cortex-a72), unless booted with `nodit`.
fn dit() {
    let off = sysinfo::cmdline().is_ok_and(|c| c.split_whitespace().any(|t| t == "nodit"));
    for cpu in 0..crate::cpus() {
        let code = crate::child("dit", &[], Vec::new(), Some(cpu))
            .wait()
            .unwrap();
        match code {
            0 => check!(!off, "DIT set although booted with nodit"),
            1 => check!(off, "PSTATE.DIT clear in a user thread on cpu {}", cpu),
            _ => {
                println!(
                    "  no FEAT_DIT on this CPU (exit {}): nothing to check",
                    code
                );
                return;
            }
        }
    }
    println!(
        "  PSTATE.DIT {} in user threads on {} CPUs",
        if off { "clear (nodit)" } else { "set" },
        crate::cpus()
    );
}

/// `tests child:osrng`: makes a key with `OsRng`; exit 0 if that worked.
pub fn osrng_child() -> i32 {
    let k = SigningKey::generate(&mut random::OsRng);
    i32::from(k.verifying_key().as_bytes() == &[0; 32])
}

/// `OsRng` hands out kernel CSPRNG bytes, and stops the program (never weak bytes) when the
/// machine has none.
fn osrng() {
    let mut a = [0u8; 32];
    let mut b = [0u8; 32];
    if !no_rng() {
        random::OsRng.fill_bytes(&mut a);
        random::OsRng.fill_bytes(&mut b);
        check!(a != b && a != [0; 32]);
    }
    let code = crate::child("osrng", &[], Vec::new(), None).wait().unwrap();
    let want = if no_rng() {
        vibe_rt::abi::EXIT_PANIC
    } else {
        0
    };
    check_eq!(code, want);
}

fn random_bad_pointers() {
    let expect = if no_rng() {
        err::UNSUPPORTED
    } else {
        err::FAULT
    };
    for (ptr, len) in [
        (0u64, 16u64),
        (8, 1),
        (0x7000_0000_0000, 64),
        (0x7fff_ffff_fff0, 64),      // straddles the end of user space
        (0xffff_0000_0000_0000, 16), // kernel
        (0x1000, u64::MAX),          // length overflow
        (u64::MAX - 7, 16),
    ] {
        let r = raw(nr::RANDOM, [ptr, len, 0, 0, 0, 0]);
        // Range checks come first, so a bad range is FAULT even without entropy, except the
        // ones that only fault when written (unmapped user memory).
        check!(
            r == -err::FAULT || r == -expect,
            "random({:#x}, {}) = {}",
            ptr,
            len,
            r
        );
    }
    // A read-only mapping: FAULT, nothing written (with entropy).
    let v = Vmo::create(4096).unwrap();
    let m = v.map(0, 4096, vm::READ).unwrap();
    let r = raw(nr::RANDOM, [m.addr() as u64, 64, 0, 0, 0, 0]);
    check_eq!(r, -expect);
    // SAFETY: inside our read-only mapping.
    check_eq!(unsafe { m.as_ptr().read_volatile() }, 0);
    // A buffer whose second page is read-only: FAULT after (possibly) filling the first.
    let v = Vmo::create(8192).unwrap();
    let m = v.map(0, 8192, vm::READ | vm::WRITE).unwrap();
    vibe_rt::sys::vm_protect(m.addr() + 4096, 4096, vm::READ).unwrap();
    let r = raw(nr::RANDOM, [m.addr() as u64, 8192, 0, 0, 0, 0]);
    check_eq!(r, -expect);
    // SAFETY: inside our mapping (second page readable).
    check_eq!(unsafe { m.as_ptr().add(4096).read_volatile() }, 0);
    // Zero length at a bad address is fine (nothing to write) when there is entropy.
    let r = raw(nr::RANDOM, [0, 0, 0, 0, 0, 0]);
    check_eq!(r, if no_rng() { -err::UNSUPPORTED } else { 0 });
}

/// Four threads fill concurrently (on SMP, from different CPUs): all output distinct.
fn random_threads() {
    if no_rng() {
        return;
    }
    let hs: Vec<_> = (0..4)
        .map(|_| {
            thread::spawn(|| {
                let mut out = Vec::new();
                for _ in 0..200 {
                    let mut b = [0u8; 32];
                    random::fill(&mut b).unwrap();
                    out.push(b);
                }
                out
            })
        })
        .collect();
    let mut all: Vec<[u8; 32]> = hs
        .into_iter()
        .flat_map(|h| h.unwrap().join().unwrap())
        .collect();
    let n = all.len();
    all.sort_unstable();
    all.dedup();
    check_eq!(all.len(), n);
}

/// Runs `f` for about `ms` milliseconds; returns calls per second.
fn rate(ms: u64, mut f: impl FnMut()) -> u64 {
    let t = Instant::now();
    let d = Duration::from_millis(ms);
    let mut n = 0u64;
    while t.elapsed() < d {
        f();
        n += 1;
    }
    (n as u128 * 1_000_000 / t.elapsed().as_micros().max(1)) as u64
}

fn bench() {
    let mut buf = vec![0x5au8; 16 * 1024];
    let kb = buf.len() as u64;
    let mbs = |per_sec: u64| per_sec * kb / 1_000_000;
    println!(
        "bench crypto sha256: {} MB/s",
        mbs(rate(60, || {
            core::hint::black_box(Sha256::digest(core::hint::black_box(&buf)));
        }))
    );
    println!(
        "bench crypto sha512: {} MB/s",
        mbs(rate(60, || {
            core::hint::black_box(Sha512::digest(core::hint::black_box(&buf)));
        }))
    );
    let aead = ChaCha20Poly1305::new(&[1; 32]);
    println!(
        "bench crypto chacha20-poly1305: {} MB/s",
        mbs(rate(60, || {
            core::hint::black_box(
                aead.encrypt_in_place_detached(&[0; 12], b"", &mut buf)
                    .unwrap(),
            );
        }))
    );
    let k = [7u8; 32];
    println!(
        "bench crypto x25519: {} ops/s",
        rate(80, || {
            core::hint::black_box(x25519::x25519_unchecked(
                core::hint::black_box(&k),
                &x25519::BASEPOINT,
            ));
        })
    );
    let sk = SigningKey::from_seed(&[9; 32]);
    let msg = [0u8; 64];
    let sig = sk.sign(&msg);
    println!(
        "bench crypto ed25519 sign: {} ops/s",
        rate(80, || {
            core::hint::black_box(sk.sign(core::hint::black_box(&msg)));
        })
    );
    println!(
        "bench crypto ed25519 verify: {} ops/s",
        rate(80, || {
            sk.verifying_key().verify_vartime(&msg, &sig).unwrap();
        })
    );
    if random::available() {
        println!(
            "bench crypto random syscall 16 KiB: {} MB/s",
            mbs(rate(60, || random::fill(&mut buf).unwrap()))
        );
    }
}
