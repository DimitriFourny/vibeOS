//! AES Key Wrap and Unwrap (RFC 3394) for AES-128 and AES-256 keys.
//!
//! The wrap output is `A || R[1..n]` (8 + 8n bytes) where `A` starts as the fixed IV
//! `A6A6A6A6A6A6A6A6` and each of the 6n steps `t` (RFC 3394 2.2.1: `t = n*j + i`, 1-based)
//! mixes it with the forward or inverse cipher. Unwrap recomputes `A` and compares it with
//! the IV in constant time; on mismatch no plaintext is released (`AuthenticationFailed`)
//! and the caller's output register file is erased, as are the step temporaries. Branches
//! depend only on lengths and loop counters; the counter `t` is public.

use crate::cipher::{Aes128, Aes256};
use crate::ct;
use crate::error::{Error, Result};
use crate::zeroize::Zeroize;

const IV: [u8; 8] = [0xa6; 8];

/// The wrap loop (RFC 3394 2.2.1) over `out = A || R[0..n]`, operating in place: each step
/// encrypts `A | R[i]`, makes the new `A` the ciphertext's left half XORed with the step
/// counter `t`, and leaves the right half in `R[i]`.
fn wrap(key_data: &[u8], out: &mut [u8], encrypt: impl Fn(&mut [u8; 16])) -> Result<()> {
    if key_data.is_empty() || !key_data.len().is_multiple_of(8) || out.len() != key_data.len() + 8 {
        return Err(Error::InvalidLength);
    }
    let n = key_data.len() / 8;
    out[8..].copy_from_slice(key_data);
    let mut a = IV;
    let mut block = [0u8; 16];
    for j in 0..6u64 {
        for i in 0..n {
            block[..8].copy_from_slice(&a);
            block[8..].copy_from_slice(&out[8 + 8 * i..16 + 8 * i]);
            encrypt(&mut block);
            a.copy_from_slice(&block[..8]);
            let t = (n as u64) * j + i as u64 + 1;
            for (x, y) in a.iter_mut().zip(t.to_be_bytes()) {
                *x ^= y;
            }
            out[8 + 8 * i..16 + 8 * i].copy_from_slice(&block[8..]);
        }
    }
    out[..8].copy_from_slice(&a);
    a.zeroize();
    block.zeroize();
    Ok(())
}

/// The unwrap loop (RFC 3394 2.2.2): every step XORs the counter `t` into the running `A`,
/// decrypts `A | R[i]` and takes both halves back; the final `A` must equal the IV. On
/// success `out` holds the plaintext key data; on failure it is erased and no plaintext is
/// returned.
fn unwrap(wrapped: &[u8], out: &mut [u8], decrypt: impl Fn(&mut [u8; 16])) -> Result<()> {
    if wrapped.len() < 16 || !wrapped.len().is_multiple_of(8) || out.len() != wrapped.len() - 8 {
        return Err(Error::InvalidLength);
    }
    let n = out.len() / 8;
    let mut a: [u8; 8] = wrapped[..8].try_into().unwrap();
    out.copy_from_slice(&wrapped[8..]);
    let mut block = [0u8; 16];
    for j in (0..6u64).rev() {
        for i in (0..n).rev() {
            block[..8].copy_from_slice(&a);
            let t = (n as u64) * j + i as u64 + 1;
            for (x, y) in block[..8].iter_mut().zip(t.to_be_bytes()) {
                *x ^= y;
            }
            block[8..].copy_from_slice(&out[8 * i..8 * i + 8]);
            decrypt(&mut block);
            a.copy_from_slice(&block[..8]);
            out[8 * i..8 * i + 8].copy_from_slice(&block[8..]);
        }
    }
    if ct::eq_bytes(&a, &IV).into_bool() {
        a.zeroize();
        block.zeroize();
        Ok(())
    } else {
        a.zeroize();
        block.zeroize();
        out.zeroize();
        Err(Error::AuthenticationFailed)
    }
}

/// Wraps `key_data` (a multiple of 8 bytes, at least one 64-bit block) with a 128-bit KEK;
/// `out` takes 8 bytes more than `key_data`.
pub fn wrap128(kek: &[u8; 16], key_data: &[u8], out: &mut [u8]) -> Result<()> {
    let aes = Aes128::new(kek);
    wrap(key_data, out, |b| aes.encrypt_block(b))
}

/// Unwraps `wrapped` (8 + 8n bytes) with a 128-bit KEK; `out` takes the 8n bytes of key data
/// and is erased if the integrity check fails.
pub fn unwrap128(kek: &[u8; 16], wrapped: &[u8], out: &mut [u8]) -> Result<()> {
    let aes = Aes128::new(kek);
    unwrap(wrapped, out, |b| aes.decrypt_block(b))
}

/// [`wrap128`] with a 256-bit KEK.
pub fn wrap256(kek: &[u8; 32], key_data: &[u8], out: &mut [u8]) -> Result<()> {
    let aes = Aes256::new(kek);
    wrap(key_data, out, |b| aes.encrypt_block(b))
}

/// [`unwrap128`] with a 256-bit KEK.
pub fn unwrap256(kek: &[u8; 32], wrapped: &[u8], out: &mut [u8]) -> Result<()> {
    let aes = Aes256::new(kek);
    unwrap(wrapped, out, |b| aes.decrypt_block(b))
}
