//! Host throughput numbers (not a pass/fail test):
//!
//! ```sh
//! cargo test -p vibe-crypto --release --test bench -- --ignored --nocapture
//! ```

use std::hint::black_box;
use std::time::{Duration, Instant};

use vibe_crypto::aead::{Aes128Gcm, Aes256Gcm, ChaCha20Poly1305};
use vibe_crypto::cipher::ChaCha20;
use vibe_crypto::ed25519::SigningKey;
use vibe_crypto::hash::{Hash, Sha256, Sha512};
use vibe_crypto::mac::{HmacSha256, Poly1305};
use vibe_crypto::rand::Csprng;
use vibe_crypto::x25519;

/// Runs `f` until `min` has elapsed; returns calls per second.
fn rate(min: Duration, mut f: impl FnMut()) -> f64 {
    let t = Instant::now();
    let mut n = 0u64;
    while t.elapsed() < min {
        f();
        n += 1;
    }
    n as f64 / t.elapsed().as_secs_f64()
}

#[test]
#[ignore]
fn throughput() {
    let d = Duration::from_millis(400);
    let buf = vec![0x5au8; 16 * 1024];
    let mbs = |per_sec: f64| per_sec * buf.len() as f64 / 1e6;
    println!(
        "bench sha256: {:.0} MB/s",
        mbs(rate(d, || {
            black_box(Sha256::digest(black_box(&buf)));
        }))
    );
    println!(
        "bench sha512: {:.0} MB/s",
        mbs(rate(d, || {
            black_box(Sha512::digest(black_box(&buf)));
        }))
    );
    println!(
        "bench hmac-sha256: {:.0} MB/s",
        mbs(rate(d, || {
            black_box(HmacSha256::mac(b"key", black_box(&buf)));
        }))
    );
    let mut b = buf.clone();
    println!(
        "bench chacha20: {:.0} MB/s",
        mbs(rate(d, || {
            ChaCha20::new(&[1; 32], &[2; 12], 0)
                .apply_keystream(black_box(&mut b))
                .unwrap();
        }))
    );
    println!(
        "bench poly1305: {:.0} MB/s",
        mbs(rate(d, || {
            black_box(Poly1305::mac(&[1; 32], black_box(&buf)));
        }))
    );
    let aead = ChaCha20Poly1305::new(&[1; 32]);
    println!(
        "bench chacha20-poly1305: {:.0} MB/s",
        mbs(rate(d, || {
            black_box(
                aead.encrypt_in_place_detached(&[0; 12], b"", black_box(&mut b))
                    .unwrap(),
            );
        }))
    );
    let g128 = Aes128Gcm::new(&[1; 16]);
    println!(
        "bench aes-128-gcm: {:.0} MB/s",
        mbs(rate(d, || {
            black_box(
                g128.encrypt_in_place_detached(&[0; 12], b"", black_box(&mut b))
                    .unwrap(),
            );
        }))
    );
    let g256 = Aes256Gcm::new(&[1; 32]);
    println!(
        "bench aes-256-gcm: {:.0} MB/s",
        mbs(rate(d, || {
            black_box(
                g256.encrypt_in_place_detached(&[0; 12], b"", black_box(&mut b))
                    .unwrap(),
            );
        }))
    );
    println!(
        "bench aes-128 key schedule + H: {:.0} keys/s",
        rate(d, || {
            black_box(Aes128Gcm::new(black_box(&[7; 16])));
        })
    );
    let mut r = Csprng::new(&[3; 32]);
    println!(
        "bench csprng: {:.0} MB/s",
        mbs(rate(d, || r.fill(black_box(&mut b))))
    );
    let small = [0u8; 1024];
    println!(
        "bench chacha20-poly1305 1 KiB: {:.0} MB/s",
        rate(d, || {
            let mut s = small;
            black_box(
                aead.encrypt_in_place_detached(&[0; 12], b"", black_box(&mut s))
                    .unwrap(),
            );
        }) * 1024.0
            / 1e6
    );
    let k = [7u8; 32];
    println!(
        "bench x25519: {:.0} ops/s",
        rate(d, || {
            black_box(x25519::x25519_unchecked(black_box(&k), &x25519::BASEPOINT));
        })
    );
    let sk = SigningKey::from_seed(&[9; 32]);
    let msg = [0u8; 64];
    let sig = sk.sign(&msg);
    println!(
        "bench ed25519 keygen: {:.0} ops/s",
        rate(d, || {
            black_box(SigningKey::from_seed(black_box(&k)));
        })
    );
    println!(
        "bench ed25519 sign: {:.0} ops/s",
        rate(d, || {
            black_box(sk.sign(black_box(&msg)));
        })
    );
    println!(
        "bench ed25519 verify: {:.0} ops/s",
        rate(d, || {
            sk.verifying_key()
                .verify_vartime(black_box(&msg), &sig)
                .unwrap();
        })
    );
}
