//! AES-128 and AES-256 (FIPS 197), encryption only, constant time: bitsliced, no tables.
//!
//! Construction: BearSSL's `aes_ct64` (Thomas Pornin; `src/symcipher/aes_ct64.c`,
//! `aes_ct64_enc.c`, `aes_ct64_ctr.c`), translated function by function. Four blocks are
//! processed at once in eight 64-bit words: each word holds one bit position of every byte of
//! the four blocks ("bitslicing"), so SubBytes is a Boolean circuit evaluated on whole words,
//! ShiftRows a fixed bit permutation and MixColumns XORs and rotations.
//!
//! * S-box: the 113-gate circuit of Boyar and Peralta, "A new combinational logic
//!   minimization technique with applications to cryptology" (SEA 2010, ePrint 2009/191), as
//!   BearSSL's `br_aes_ct64_bitslice_Sbox` writes it (`x0`/`s0` are the high bits).
//! * Key schedule: FIPS 197 section 5.2, with `SubWord` computed by the same bitsliced S-box
//!   (BearSSL's `sub_word`), so no secret ever indexes a table, the key expansion included.
//!   The round constants are indexed by the round number (public). Round keys are stored
//!   already expanded to the bitsliced layout (BearSSL's `skey_expand`): 8 words per round.
//! * Counter mode (`AesKey::ctr32_xor`, what GCM uses): the 96-bit IV, a 32-bit big-endian
//!   block counter incremented modulo 2^32 (GCM's `inc32`), four counter blocks per batch, the
//!   keystream XORed into the data (BearSSL's `br_aes_ct64_ctr_run`).
//!
//! Decryption (`decrypt_block`, FIPS 197 `InvCipher`) exists for the AES Key Wrap of
//! [`aes_kw`] (WPA2's group key); GCM, the mode this crate builds on, needs only the forward
//! cipher. The inverse path mirrors the encryption one (BearSSL's `aes_ct64_dec.c`: the
//! inverse S-box is the forward circuit between two fixed XOR tweaks, no second circuit and
//! no table).
//!
//! The expanded key (`AesKey`, about 1 KB) is built in place (`set_key` writes the round keys
//! into the key object, its temporaries are erased), so a key keyed where it lives has no
//! moved copy; `Aes128::new`/`Aes256::new` return by value, which may leave copies in the
//! frames the value moves through (see `zeroize`).
//!
//! ## Constant time
//! Every operation on key or data bits is AND/XOR/NOT/shift/rotate on full 64-bit words; the
//! only branches and memory indices depend on the round count, the loop counters and the data
//! length (public). The generated aarch64 code (release, `aarch64-unknown-none`) of
//! `encrypt_words` (S-box, ShiftRows, MixColumns, AddRoundKey, the transposition), the key
//! schedule (`expand_key`, `sub_word`) and `ctr32_xor` was inspected: the conditional branches
//! are loop counters (`cmp` of the round/word index, the chunk length) and the length checks of
//! slices; loads and stores use addresses computed from those counters only; no
//! `ldrb`-from-computed-index (table lookup) exists in any of them.
//!
//! Throughput (host, release): see `tests/bench.rs`.
//!
//! ## ARMv8 Crypto Extensions (opt-in)
//! A key made with [`Features::arm_aes`] stores the plain FIPS 197 round keys (16 bytes per
//! round, in the same array) instead of the bitsliced ones and encrypts with `AESE`/`AESMC`
//! (counter mode and single blocks). The key schedule still runs through the bitsliced
//! `sub_word`, so the key expansion stays table free. The hardware instructions have
//! data-independent timing and the path has no branch or index that depends on key or data:
//! the round count and the lengths are public. Without caller-asserted [`Features`] (and on
//! every target without NEON) only the software path exists. This module does no hardware
//! discovery. The hardware code is compiled only when NEON is a target feature, because
//! the kernel's soft-float target cannot enable it.

use crate::zeroize::Zeroize;

/// Round keys of AES-256, the larger case: 15 rounds keys of 8 words.
const SK_WORDS: usize = 8 * 15;

/// Caller-supplied CPU capabilities for AES and GHASH. The default uses software on every
/// architecture. Keep this value in platform configuration and pass it when keying.
#[derive(Clone, Copy, Default)]
pub struct Features {
    aes: bool,
    pmull: bool,
}

impl Features {
    /// Select the portable constant-time software implementation explicitly.
    pub const SOFTWARE: Self = Self {
        aes: false,
        pmull: false,
    };

    /// Assert that the ARMv8 AES instructions and NEON are available (GHASH stays software).
    ///
    /// # Safety
    /// The caller must establish that AES and NEON are supported and enabled wherever a key
    /// made with this value can execute, including after migration. Kernel callers must also
    /// arrange SIMD register ownership and preservation.
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    pub const unsafe fn arm_aes() -> Self {
        Self {
            aes: true,
            pmull: false,
        }
    }

    /// Assert that the ARMv8 AES and 64-bit `PMULL` instructions and NEON are available.
    ///
    /// # Safety
    /// As [`arm_aes`](Self::arm_aes), and the 64x64 -> 128 bit polynomial multiply
    /// (`FEAT_PMULL`) must be supported too.
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    pub const unsafe fn arm_aes_pmull() -> Self {
        Self {
            aes: true,
            pmull: true,
        }
    }

    pub(crate) const fn pmull(self) -> bool {
        self.pmull
    }
}

/// BearSSL `br_aes_ct64_bitslice_Sbox`: the Boyar–Peralta circuit on 8 bit-planes.
#[inline(always)]
fn sbox(q: &mut [u64; 8]) {
    let x0 = q[7];
    let x1 = q[6];
    let x2 = q[5];
    let x3 = q[4];
    let x4 = q[3];
    let x5 = q[2];
    let x6 = q[1];
    let x7 = q[0];

    // Top linear transformation.
    let y14 = x3 ^ x5;
    let y13 = x0 ^ x6;
    let y9 = x0 ^ x3;
    let y8 = x0 ^ x5;
    let t0 = x1 ^ x2;
    let y1 = t0 ^ x7;
    let y4 = y1 ^ x3;
    let y12 = y13 ^ y14;
    let y2 = y1 ^ x0;
    let y5 = y1 ^ x6;
    let y3 = y5 ^ y8;
    let t1 = x4 ^ y12;
    let y15 = t1 ^ x5;
    let y20 = t1 ^ x1;
    let y6 = y15 ^ x7;
    let y10 = y15 ^ t0;
    let y11 = y20 ^ y9;
    let y7 = x7 ^ y11;
    let y17 = y10 ^ y11;
    let y19 = y10 ^ y8;
    let y16 = t0 ^ y11;
    let y21 = y13 ^ y16;
    let y18 = x0 ^ y16;

    // Non-linear section.
    let t2 = y12 & y15;
    let t3 = y3 & y6;
    let t4 = t3 ^ t2;
    let t5 = y4 & x7;
    let t6 = t5 ^ t2;
    let t7 = y13 & y16;
    let t8 = y5 & y1;
    let t9 = t8 ^ t7;
    let t10 = y2 & y7;
    let t11 = t10 ^ t7;
    let t12 = y9 & y11;
    let t13 = y14 & y17;
    let t14 = t13 ^ t12;
    let t15 = y8 & y10;
    let t16 = t15 ^ t12;
    let t17 = t4 ^ t14;
    let t18 = t6 ^ t16;
    let t19 = t9 ^ t14;
    let t20 = t11 ^ t16;
    let t21 = t17 ^ y20;
    let t22 = t18 ^ y19;
    let t23 = t19 ^ y21;
    let t24 = t20 ^ y18;

    let t25 = t21 ^ t22;
    let t26 = t21 & t23;
    let t27 = t24 ^ t26;
    let t28 = t25 & t27;
    let t29 = t28 ^ t22;
    let t30 = t23 ^ t24;
    let t31 = t22 ^ t26;
    let t32 = t31 & t30;
    let t33 = t32 ^ t24;
    let t34 = t23 ^ t33;
    let t35 = t27 ^ t33;
    let t36 = t24 & t35;
    let t37 = t36 ^ t34;
    let t38 = t27 ^ t36;
    let t39 = t29 & t38;
    let t40 = t25 ^ t39;

    let t41 = t40 ^ t37;
    let t42 = t29 ^ t33;
    let t43 = t29 ^ t40;
    let t44 = t33 ^ t37;
    let t45 = t42 ^ t41;
    let z0 = t44 & y15;
    let z1 = t37 & y6;
    let z2 = t33 & x7;
    let z3 = t43 & y16;
    let z4 = t40 & y1;
    let z5 = t29 & y7;
    let z6 = t42 & y11;
    let z7 = t45 & y17;
    let z8 = t41 & y10;
    let z9 = t44 & y12;
    let z10 = t37 & y3;
    let z11 = t33 & y4;
    let z12 = t43 & y13;
    let z13 = t40 & y5;
    let z14 = t29 & y2;
    let z15 = t42 & y9;
    let z16 = t45 & y14;
    let z17 = t41 & y8;

    // Bottom linear transformation.
    let t46 = z15 ^ z16;
    let t47 = z10 ^ z11;
    let t48 = z5 ^ z13;
    let t49 = z9 ^ z10;
    let t50 = z2 ^ z12;
    let t51 = z2 ^ z5;
    let t52 = z7 ^ z8;
    let t53 = z0 ^ z3;
    let t54 = z6 ^ z7;
    let t55 = z16 ^ z17;
    let t56 = z12 ^ t48;
    let t57 = t50 ^ t53;
    let t58 = z4 ^ t46;
    let t59 = z3 ^ t54;
    let t60 = t46 ^ t57;
    let t61 = z14 ^ t57;
    let t62 = t52 ^ t58;
    let t63 = t49 ^ t58;
    let t64 = z4 ^ t59;
    let t65 = t61 ^ t62;
    let t66 = z1 ^ t63;
    let s0 = t59 ^ t63;
    let s6 = t56 ^ !t62;
    let s7 = t48 ^ !t60;
    let t67 = t64 ^ t65;
    let s3 = t53 ^ t66;
    let s4 = t51 ^ t66;
    let s5 = t47 ^ t65;
    let s1 = t64 ^ !s3;
    let s2 = t55 ^ !t67;

    q[7] = s0;
    q[6] = s1;
    q[5] = s2;
    q[4] = s3;
    q[3] = s4;
    q[2] = s5;
    q[1] = s6;
    q[0] = s7;
}

#[inline(always)]
fn swapn(q: &mut [u64; 8], cl: u64, ch: u64, s: u32, x: usize, y: usize) {
    let a = q[x];
    let b = q[y];
    q[x] = (a & cl) | ((b & cl) << s);
    q[y] = ((a & ch) >> s) | (b & ch);
}

/// BearSSL `br_aes_ct64_ortho`: transposes between the "one word per 64-bit lane of bytes"
/// layout and the bitsliced one (an involution).
#[inline(always)]
fn ortho(q: &mut [u64; 8]) {
    const C2: (u64, u64) = (0x5555_5555_5555_5555, 0xAAAA_AAAA_AAAA_AAAA);
    const C4: (u64, u64) = (0x3333_3333_3333_3333, 0xCCCC_CCCC_CCCC_CCCC);
    const C8: (u64, u64) = (0x0F0F_0F0F_0F0F_0F0F, 0xF0F0_F0F0_F0F0_F0F0);
    // Written out (not a loop over index pairs) so that even unoptimized builds index `q` only
    // with constants.
    swapn(q, C2.0, C2.1, 1, 0, 1);
    swapn(q, C2.0, C2.1, 1, 2, 3);
    swapn(q, C2.0, C2.1, 1, 4, 5);
    swapn(q, C2.0, C2.1, 1, 6, 7);
    swapn(q, C4.0, C4.1, 2, 0, 2);
    swapn(q, C4.0, C4.1, 2, 1, 3);
    swapn(q, C4.0, C4.1, 2, 4, 6);
    swapn(q, C4.0, C4.1, 2, 5, 7);
    swapn(q, C8.0, C8.1, 4, 0, 4);
    swapn(q, C8.0, C8.1, 4, 1, 5);
    swapn(q, C8.0, C8.1, 4, 2, 6);
    swapn(q, C8.0, C8.1, 4, 3, 7);
}

/// BearSSL `br_aes_ct64_interleave_in`: one block (4 little-endian words) into two words.
#[inline(always)]
fn interleave_in(w: &[u32]) -> (u64, u64) {
    let mut x = [w[0] as u64, w[1] as u64, w[2] as u64, w[3] as u64];
    for v in &mut x {
        *v |= *v << 16;
        *v &= 0x0000_FFFF_0000_FFFF;
        *v |= *v << 8;
        *v &= 0x00FF_00FF_00FF_00FF;
    }
    (x[0] | (x[2] << 8), x[1] | (x[3] << 8))
}

/// BearSSL `br_aes_ct64_interleave_out`: the inverse of [`interleave_in`].
#[inline(always)]
fn interleave_out(w: &mut [u32], q0: u64, q1: u64) {
    let mut x = [
        q0 & 0x00FF_00FF_00FF_00FF,
        q1 & 0x00FF_00FF_00FF_00FF,
        (q0 >> 8) & 0x00FF_00FF_00FF_00FF,
        (q1 >> 8) & 0x00FF_00FF_00FF_00FF,
    ];
    for (o, v) in w.iter_mut().zip(&mut x) {
        *v |= *v >> 8;
        *v &= 0x0000_FFFF_0000_FFFF;
        *o = (*v as u32) | ((*v >> 16) as u32);
    }
}

#[inline(always)]
fn add_round_key(q: &mut [u64; 8], sk: &[u64]) {
    for (a, k) in q.iter_mut().zip(sk) {
        *a ^= k;
    }
}

#[inline(always)]
fn shift_rows(q: &mut [u64; 8]) {
    for x in q.iter_mut() {
        let v = *x;
        *x = (v & 0x0000_0000_0000_FFFF)
            | ((v & 0x0000_0000_FFF0_0000) >> 4)
            | ((v & 0x0000_0000_000F_0000) << 12)
            | ((v & 0x0000_FF00_0000_0000) >> 8)
            | ((v & 0x0000_00FF_0000_0000) << 8)
            | ((v & 0xF000_0000_0000_0000) >> 12)
            | ((v & 0x0FFF_0000_0000_0000) << 4);
    }
}

#[inline(always)]
fn rotr32(x: u64) -> u64 {
    x.rotate_left(32)
}

#[inline(always)]
fn mix_columns(q: &mut [u64; 8]) {
    let [q0, q1, q2, q3, q4, q5, q6, q7] = *q;
    let r0 = q0.rotate_right(16);
    let r1 = q1.rotate_right(16);
    let r2 = q2.rotate_right(16);
    let r3 = q3.rotate_right(16);
    let r4 = q4.rotate_right(16);
    let r5 = q5.rotate_right(16);
    let r6 = q6.rotate_right(16);
    let r7 = q7.rotate_right(16);
    q[0] = q7 ^ r7 ^ r0 ^ rotr32(q0 ^ r0);
    q[1] = q0 ^ r0 ^ q7 ^ r7 ^ r1 ^ rotr32(q1 ^ r1);
    q[2] = q1 ^ r1 ^ r2 ^ rotr32(q2 ^ r2);
    q[3] = q2 ^ r2 ^ q7 ^ r7 ^ r3 ^ rotr32(q3 ^ r3);
    q[4] = q3 ^ r3 ^ q7 ^ r7 ^ r4 ^ rotr32(q4 ^ r4);
    q[5] = q4 ^ r4 ^ r5 ^ rotr32(q5 ^ r5);
    q[6] = q5 ^ r5 ^ r6 ^ rotr32(q6 ^ r6);
    q[7] = q6 ^ r6 ^ r7 ^ rotr32(q7 ^ r7);
}

/// BearSSL `br_aes_ct64_bitslice_invSbox`: the inverse S-box is the forward circuit between
/// two fixed XOR tweaks (the AES affine map's constant folded into them), so no second
/// circuit and no table lookup exists.
#[inline(always)]
fn inv_sbox(q: &mut [u64; 8]) {
    let (q0, q1, q2, q3, q4, q5, q6, q7) = (!q[0], !q[1], q[2], q[3], q[4], !q[5], !q[6], q[7]);
    q[7] = q1 ^ q4 ^ q6;
    q[6] = q0 ^ q3 ^ q5;
    q[5] = q7 ^ q2 ^ q4;
    q[4] = q6 ^ q1 ^ q3;
    q[3] = q5 ^ q0 ^ q2;
    q[2] = q4 ^ q7 ^ q1;
    q[1] = q3 ^ q6 ^ q0;
    q[0] = q2 ^ q5 ^ q7;

    sbox(q);

    let (q0, q1, q2, q3, q4, q5, q6, q7) = (!q[0], !q[1], q[2], q[3], q[4], !q[5], !q[6], q[7]);
    q[7] = q1 ^ q4 ^ q6;
    q[6] = q0 ^ q3 ^ q5;
    q[5] = q7 ^ q2 ^ q4;
    q[4] = q6 ^ q1 ^ q3;
    q[3] = q5 ^ q0 ^ q2;
    q[2] = q4 ^ q7 ^ q1;
    q[1] = q3 ^ q6 ^ q0;
    q[0] = q2 ^ q5 ^ q7;
}

/// BearSSL `inv_shift_rows`: the inverse of [`shift_rows`].
#[inline(always)]
fn inv_shift_rows(q: &mut [u64; 8]) {
    for x in q.iter_mut() {
        let v = *x;
        *x = (v & 0x0000_0000_0000_FFFF)
            | ((v & 0x0000_0000_0FFF_0000) << 4)
            | ((v & 0x0000_0000_F000_0000) >> 12)
            | ((v & 0x0000_00FF_0000_0000) << 8)
            | ((v & 0x0000_FF00_0000_0000) >> 8)
            | ((v & 0x000F_0000_0000_0000) << 12)
            | ((v & 0xFFF0_0000_0000_0000) >> 4);
    }
}

/// BearSSL `inv_mix_columns`: the inverse of [`mix_columns`] (matrix 0e 0b 0d 09 per column).
#[inline(always)]
fn inv_mix_columns(q: &mut [u64; 8]) {
    let [q0, q1, q2, q3, q4, q5, q6, q7] = *q;
    let r0 = q0.rotate_right(16);
    let r1 = q1.rotate_right(16);
    let r2 = q2.rotate_right(16);
    let r3 = q3.rotate_right(16);
    let r4 = q4.rotate_right(16);
    let r5 = q5.rotate_right(16);
    let r6 = q6.rotate_right(16);
    let r7 = q7.rotate_right(16);
    q[0] = q5 ^ q6 ^ q7 ^ r0 ^ r5 ^ r7 ^ rotr32(q0 ^ q5 ^ q6 ^ r0 ^ r5);
    q[1] = q0 ^ q5 ^ r0 ^ r1 ^ r5 ^ r6 ^ r7 ^ rotr32(q1 ^ q5 ^ q7 ^ r1 ^ r5 ^ r6);
    q[2] = q0 ^ q1 ^ q6 ^ r1 ^ r2 ^ r6 ^ r7 ^ rotr32(q0 ^ q2 ^ q6 ^ r2 ^ r6 ^ r7);
    q[3] = q0
        ^ q1
        ^ q2
        ^ q5
        ^ q6
        ^ r0
        ^ r2
        ^ r3
        ^ r5
        ^ rotr32(q0 ^ q1 ^ q3 ^ q5 ^ q6 ^ q7 ^ r0 ^ r3 ^ r5 ^ r7);
    q[4] = q1
        ^ q2
        ^ q3
        ^ q5
        ^ r1
        ^ r3
        ^ r4
        ^ r5
        ^ r6
        ^ r7
        ^ rotr32(q1 ^ q2 ^ q4 ^ q5 ^ q7 ^ r1 ^ r4 ^ r5 ^ r6);
    q[5] =
        q2 ^ q3 ^ q4 ^ q6 ^ r2 ^ r4 ^ r5 ^ r6 ^ r7 ^ rotr32(q2 ^ q3 ^ q5 ^ q6 ^ r2 ^ r5 ^ r6 ^ r7);
    q[6] = q3 ^ q4 ^ q5 ^ q7 ^ r3 ^ r5 ^ r6 ^ r7 ^ rotr32(q3 ^ q4 ^ q6 ^ q7 ^ r3 ^ r6 ^ r7);
    q[7] = q4 ^ q5 ^ q6 ^ r4 ^ r6 ^ r7 ^ rotr32(q4 ^ q5 ^ q7 ^ r4 ^ r7);
}

/// FIPS 197 `SubWord` through the bitsliced S-box (BearSSL `sub_word`).
fn sub_word(x: u32) -> u32 {
    let mut q = [0u64; 8];
    q[0] = x as u64;
    ortho(&mut q);
    sbox(&mut q);
    ortho(&mut q);
    let r = q[0] as u32;
    q.zeroize();
    r
}

const RCON: [u8; 10] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1B, 0x36];

/// An expanded AES key (128 or 256 bits) in the bitsliced layout; the common core of
/// [`Aes128`] and [`Aes256`].
pub(crate) struct AesKey {
    /// Bitsliced round keys, or (when `hw` is set) the plain round keys, 16 bytes each.
    sk: [u64; SK_WORDS],
    rounds: usize,
    /// 1 when the round keys are in the hardware layout (a `usize` keeps the type free of
    /// padding bytes). Set only by [`Features::arm_aes`] keys.
    hw: usize,
}

impl AesKey {
    /// An all-zero key (no rounds): only a placeholder to be keyed in place with
    /// [`set_key`](Self::set_key); callers track whether it was.
    pub(crate) const fn zeroed() -> AesKey {
        AesKey {
            sk: [0; SK_WORDS],
            rounds: 0,
            hw: 0,
        }
    }

    /// Whether [`set_key`](Self::set_key) ran (a zeroed key has no rounds).
    pub(crate) fn is_keyed(&self) -> bool {
        self.rounds != 0
    }

    /// FIPS 197 section 5.2 key expansion.
    pub(crate) fn new(key: &[u8]) -> AesKey {
        let mut k = AesKey::zeroed();
        k.set_key(key);
        k
    }

    /// FIPS 197 section 5.2 key expansion (BearSSL `br_aes_ct64_keysched` +
    /// `br_aes_ct64_skey_expand`) written straight into `self`, so the expanded key exists in
    /// one place only (no value of this ~1 KB type is returned and moved). `key` is 16 or 32
    /// bytes (callers pass fixed arrays). The temporaries are erased; the dead stack of this
    /// frame is the caller's to scrub (`aead::aes_gcm` does).
    pub(crate) fn set_key(&mut self, key: &[u8]) {
        self.set_key_with(key, Features::SOFTWARE);
    }

    /// [`set_key`](Self::set_key) with the round keys laid out for the instructions `features`
    /// asserts.
    pub(crate) fn set_key_with(&mut self, key: &[u8], features: Features) {
        let nk = key.len() / 4;
        let rounds = nk + 6;
        let nkf = (rounds + 1) * 4;
        let mut w = [0u32; 60];
        for (i, c) in key.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_le_bytes(*c);
        }
        let mut tmp = w[nk - 1];
        let (mut j, mut k) = (0, 0);
        for i in nk..nkf {
            if j == 0 {
                tmp = tmp.rotate_right(8);
                tmp = sub_word(tmp) ^ RCON[k] as u32;
            } else if nk > 6 && j == 4 {
                tmp = sub_word(tmp);
            }
            tmp ^= w[i - nk];
            w[i] = tmp;
            j += 1;
            if j == nk {
                j = 0;
                k += 1;
            }
        }
        tmp.zeroize();

        self.sk.zeroize();
        self.rounds = rounds;
        self.hw = usize::from(features.aes);
        if self.hw != 0 {
            // Plain round keys: the key-schedule words in memory order (little endian).
            for (r, words) in w[..nkf].as_chunks::<4>().0.iter().enumerate() {
                self.sk[2 * r] = u64::from(words[0]) | (u64::from(words[1]) << 32);
                self.sk[2 * r + 1] = u64::from(words[2]) | (u64::from(words[3]) << 32);
            }
            w.zeroize();
            crate::zeroize::erasure_probe!(w);
            return;
        }
        let mut q = [0u64; 8];
        let mut comp = [0u64; 2];
        for (r, words) in w[..nkf].as_chunks::<4>().0.iter().enumerate() {
            let (a, b) = interleave_in(words);
            q = [a, a, a, a, b, b, b, b];
            ortho(&mut q);
            comp = [
                (q[0] & 0x1111_1111_1111_1111)
                    | (q[1] & 0x2222_2222_2222_2222)
                    | (q[2] & 0x4444_4444_4444_4444)
                    | (q[3] & 0x8888_8888_8888_8888),
                (q[4] & 0x1111_1111_1111_1111)
                    | (q[5] & 0x2222_2222_2222_2222)
                    | (q[6] & 0x4444_4444_4444_4444)
                    | (q[7] & 0x8888_8888_8888_8888),
            ];
            // skey_expand: spread each nibble bit back over the four bits of its nibble.
            for (h, c) in comp.iter().enumerate() {
                let x0 = c & 0x1111_1111_1111_1111;
                let x1 = (c & 0x2222_2222_2222_2222) >> 1;
                let x2 = (c & 0x4444_4444_4444_4444) >> 2;
                let x3 = (c & 0x8888_8888_8888_8888) >> 3;
                let v = r * 8 + h * 4;
                self.sk[v] = (x0 << 4).wrapping_sub(x0);
                self.sk[v + 1] = (x1 << 4).wrapping_sub(x1);
                self.sk[v + 2] = (x2 << 4).wrapping_sub(x2);
                self.sk[v + 3] = (x3 << 4).wrapping_sub(x3);
            }
        }
        comp.zeroize();
        q.zeroize();
        w.zeroize();
        crate::zeroize::erasure_probe!(w);
        crate::zeroize::erasure_probe!(q);
        crate::zeroize::erasure_probe!(comp);
    }

    /// The 8 stored words of round key `r` (tests only).
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn round_words(&self, r: usize) -> [u64; 8] {
        let mut o = [0u64; 8];
        o.copy_from_slice(&self.sk[r * 8..r * 8 + 8]);
        o
    }

    /// Encrypts the four blocks in `w` (4 little-endian words each) in place.
    #[inline(never)]
    fn encrypt_words(&self, w: &mut [u32; 16]) {
        let mut q = [0u64; 8];
        for i in 0..4 {
            (q[i], q[i + 4]) = interleave_in(&w[4 * i..4 * i + 4]);
        }
        ortho(&mut q);
        add_round_key(&mut q, &self.sk[..8]);
        for u in 1..self.rounds {
            sbox(&mut q);
            shift_rows(&mut q);
            mix_columns(&mut q);
            add_round_key(&mut q, &self.sk[u * 8..u * 8 + 8]);
        }
        sbox(&mut q);
        shift_rows(&mut q);
        add_round_key(&mut q, &self.sk[self.rounds * 8..self.rounds * 8 + 8]);
        ortho(&mut q);
        for i in 0..4 {
            interleave_out(&mut w[4 * i..4 * i + 4], q[i], q[i + 4]);
        }
        q.zeroize();
    }

    /// Decrypts the four blocks in `w` (4 little-endian words each) in place: FIPS 197
    /// `InvCipher` (BearSSL `br_aes_ct64_bitslice_decrypt`), on the same expanded keys as
    /// [`encrypt_words`](Self::encrypt_words).
    #[inline(never)]
    fn decrypt_words(&self, w: &mut [u32; 16]) {
        let mut q = [0u64; 8];
        for i in 0..4 {
            (q[i], q[i + 4]) = interleave_in(&w[4 * i..4 * i + 4]);
        }
        ortho(&mut q);
        add_round_key(&mut q, &self.sk[self.rounds * 8..self.rounds * 8 + 8]);
        for u in (1..self.rounds).rev() {
            inv_shift_rows(&mut q);
            inv_sbox(&mut q);
            add_round_key(&mut q, &self.sk[u * 8..u * 8 + 8]);
            inv_mix_columns(&mut q);
        }
        inv_shift_rows(&mut q);
        inv_sbox(&mut q);
        add_round_key(&mut q, &self.sk[..8]);
        ortho(&mut q);
        for i in 0..4 {
            interleave_out(&mut w[4 * i..4 * i + 4], q[i], q[i + 4]);
        }
        q.zeroize();
    }

    pub(crate) fn encrypt_block(&self, block: &mut [u8; 16]) {
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        if self.hw != 0 {
            // SAFETY: `hw` is set only by a key made with `Features::arm_aes*`, whose caller
            // asserted AES and NEON; `sk` holds `rounds + 1` plain round keys (rounds is 10
            // or 14, so at most 240 of the array's 960 bytes).
            unsafe { arm::encrypt_block(&self.sk, self.rounds, block) };
            return;
        }
        let mut w = [0u32; 16];
        for (i, c) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_le_bytes(*c);
        }
        self.encrypt_words(&mut w);
        for (i, c) in block.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *c = w[i].to_le_bytes();
        }
        w.zeroize();
    }

    pub(crate) fn decrypt_block(&self, block: &mut [u8; 16]) {
        // Only software-keyed `AesKey`s decrypt (AES-KW): no public constructor keys a block
        // cipher for the ARM instructions, so an AESD path would be code nothing runs or tests.
        assert!(self.hw == 0, "AES decryption needs a software key schedule");
        let mut w = [0u32; 16];
        for (i, c) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_le_bytes(*c);
        }
        self.decrypt_words(&mut w);
        for (i, c) in block.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *c = w[i].to_le_bytes();
        }
        w.zeroize();
    }

    /// Counter mode with a 96-bit IV and a 32-bit big-endian counter starting at `ctr`
    /// (incremented modulo 2^32, GCM's `inc32`): XORs the keystream into `data`. The caller
    /// bounds the length so the counter does not wrap within one message (GCM: at most
    /// 2^32 - 2 blocks after its first counter).
    pub(crate) fn ctr32_xor(&self, iv: &[u8; 12], ctr: u32, data: &mut [u8]) {
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        if self.hw != 0 {
            // SAFETY: as in `encrypt_block`.
            unsafe { arm::ctr32_xor(&self.sk, self.rounds, iv, ctr, data) };
            return;
        }
        let mut ivw = [0u32; 3];
        for (i, c) in iv.as_chunks::<4>().0.iter().enumerate() {
            ivw[i] = u32::from_le_bytes(*c);
        }
        let mut w = [0u32; 16];
        let mut ks = [0u8; 64];
        let mut cc = ctr;
        for chunk in data.chunks_mut(64) {
            for b in 0..4 {
                w[4 * b..4 * b + 3].copy_from_slice(&ivw);
                w[4 * b + 3] = cc.wrapping_add(b as u32).swap_bytes();
            }
            self.encrypt_words(&mut w);
            for (o, x) in ks.as_chunks_mut::<4>().0.iter_mut().zip(&w) {
                *o = x.to_le_bytes();
            }
            for (d, k) in chunk.iter_mut().zip(&ks) {
                *d ^= k;
            }
            cc = cc.wrapping_add(4);
        }
        w.zeroize();
        ks.zeroize();
        ivw.zeroize();
    }
}

/// AESE/AESMC encryption over plain round keys.
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
mod arm {
    use super::SK_WORDS;
    use crate::zeroize::Zeroize;
    use core::arch::aarch64::*;

    /// One block through `rounds` rounds. The loop bound is the public round count.
    ///
    /// # Safety
    /// AES and NEON must be supported; `sk` holds `rounds + 1` round keys (`rounds` is 10
    /// or 14).
    #[inline]
    #[target_feature(enable = "aes")]
    unsafe fn encrypt_one(sk: &[u64; SK_WORDS], rounds: usize, block: uint8x16_t) -> uint8x16_t {
        let rk = sk.as_ptr().cast::<u8>();
        // SAFETY: every load reads 16 bytes at offset 16 * i with i <= rounds <= 14, inside
        // the 960 byte array; `vld1q_u8` has no alignment requirement. The caller guarantees
        // the instruction set.
        unsafe {
            let mut b = block;
            for i in 0..rounds - 1 {
                b = vaesmcq_u8(vaeseq_u8(b, vld1q_u8(rk.add(16 * i))));
            }
            b = vaeseq_u8(b, vld1q_u8(rk.add(16 * (rounds - 1))));
            veorq_u8(b, vld1q_u8(rk.add(16 * rounds)))
        }
    }

    /// # Safety
    /// As [`encrypt_one`].
    #[target_feature(enable = "aes")]
    pub(super) unsafe fn encrypt_block(sk: &[u64; SK_WORDS], rounds: usize, block: &mut [u8; 16]) {
        // SAFETY: `block` is 16 bytes, loaded then stored; the caller guarantees the rest.
        unsafe {
            let b = encrypt_one(sk, rounds, vld1q_u8(block.as_ptr()));
            vst1q_u8(block.as_mut_ptr(), b);
        }
    }

    /// GCM counter mode, one block at a time: `IV || counter (big endian)`.
    ///
    /// # Safety
    /// As [`encrypt_one`].
    #[target_feature(enable = "aes")]
    pub(super) unsafe fn ctr32_xor(
        sk: &[u64; SK_WORDS],
        rounds: usize,
        iv: &[u8; 12],
        ctr: u32,
        data: &mut [u8],
    ) {
        let mut cb = [0u8; 16];
        cb[..12].copy_from_slice(iv);
        let mut ks = [0u8; 16];
        let mut cc = ctr;
        for chunk in data.chunks_mut(16) {
            cb[12..].copy_from_slice(&cc.to_be_bytes());
            // SAFETY: `cb` and `ks` are 16 bytes; the caller guarantees the instruction set.
            unsafe {
                let k = encrypt_one(sk, rounds, vld1q_u8(cb.as_ptr()));
                vst1q_u8(ks.as_mut_ptr(), k);
            }
            // The length of the last chunk is public.
            for (d, k) in chunk.iter_mut().zip(&ks) {
                *d ^= k;
            }
            cc = cc.wrapping_add(1);
        }
        cb.zeroize();
        ks.zeroize();
    }
}

impl Drop for AesKey {
    fn drop(&mut self) {
        self.sk.zeroize();
    }
}

/// AES with a 128-bit key. Not `Copy`, not printable, round keys erased on drop.
pub struct Aes128(pub(crate) AesKey);

/// AES with a 256-bit key. Not `Copy`, not printable, round keys erased on drop.
pub struct Aes256(pub(crate) AesKey);

impl Aes128 {
    pub const KEY_LEN: usize = 16;

    pub fn new(key: &[u8; 16]) -> Aes128 {
        Aes128(AesKey::new(key))
    }

    /// Encrypts one block in place (FIPS 197 `Cipher`). For known-answer tests and building
    /// modes; it costs as much as four blocks.
    pub fn encrypt_block(&self, block: &mut [u8; 16]) {
        self.0.encrypt_block(block);
    }

    /// Decrypts one block in place (FIPS 197 `InvCipher`), inverse of
    /// [`encrypt_block`](Self::encrypt_block).
    pub fn decrypt_block(&self, block: &mut [u8; 16]) {
        self.0.decrypt_block(block);
    }
}

impl Aes256 {
    pub const KEY_LEN: usize = 32;

    pub fn new(key: &[u8; 32]) -> Aes256 {
        Aes256(AesKey::new(key))
    }

    /// Encrypts one block in place (FIPS 197 `Cipher`).
    pub fn encrypt_block(&self, block: &mut [u8; 16]) {
        self.0.encrypt_block(block);
    }

    /// Decrypts one block in place (FIPS 197 `InvCipher`), inverse of
    /// [`encrypt_block`](Self::encrypt_block).
    pub fn decrypt_block(&self, block: &mut [u8; 16]) {
        self.0.decrypt_block(block);
    }
}

impl core::fmt::Debug for Aes128 {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Aes128(..)")
    }
}

impl core::fmt::Debug for Aes256 {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Aes256(..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The AES S-box from its definition (FIPS 197 section 5.1.1): multiplicative inverse in
    /// GF(2^8) mod x^8+x^4+x^3+x+1, then the affine map. Slow, table-free, independent.
    fn sbox_reference(x: u8) -> u8 {
        fn mul(mut a: u8, mut b: u8) -> u8 {
            let mut p = 0;
            while b != 0 {
                if b & 1 != 0 {
                    p ^= a;
                }
                let hi = a & 0x80;
                a <<= 1;
                if hi != 0 {
                    a ^= 0x1b;
                }
                b >>= 1;
            }
            p
        }
        // x^254 = x^-1 (0 maps to 0).
        let mut inv = 1u8;
        for _ in 0..254 {
            inv = mul(inv, x);
        }
        if x == 0 {
            inv = 0;
        }
        inv ^ inv.rotate_left(1)
            ^ inv.rotate_left(2)
            ^ inv.rotate_left(3)
            ^ inv.rotate_left(4)
            ^ 0x63
    }

    /// The bitsliced circuit equals the S-box on all 256 inputs, in every byte position of the
    /// four-block batch.
    #[test]
    fn bitsliced_sbox_truth_table() {
        for base in (0..256).step_by(64) {
            // 64 bytes: every position gets a distinct input.
            let mut bytes = [0u8; 64];
            for (i, b) in bytes.iter_mut().enumerate() {
                *b = (base + i) as u8;
            }
            let mut w = [0u32; 16];
            for (i, c) in bytes.as_chunks::<4>().0.iter().enumerate() {
                w[i] = u32::from_le_bytes(*c);
            }
            let mut q = [0u64; 8];
            for i in 0..4 {
                (q[i], q[i + 4]) = interleave_in(&w[4 * i..4 * i + 4]);
            }
            ortho(&mut q);
            sbox(&mut q);
            ortho(&mut q);
            for i in 0..4 {
                interleave_out(&mut w[4 * i..4 * i + 4], q[i], q[i + 4]);
            }
            for (i, x) in w.iter().enumerate() {
                for (j, b) in x.to_le_bytes().iter().enumerate() {
                    let input = bytes[4 * i + j];
                    assert_eq!(*b, sbox_reference(input), "S({input:#04x})");
                }
            }
        }
        for x in [0u32, 0x0102_0304, 0xffff_ffff, 0x5311_cafe] {
            let want = u32::from_le_bytes(x.to_le_bytes().map(sbox_reference));
            assert_eq!(sub_word(x), want);
        }
    }

    #[test]
    fn transposition_round_trips() {
        let mut q = [0u64; 8];
        for (i, v) in q.iter_mut().enumerate() {
            *v = 0x0123_4567_89ab_cdefu64.rotate_left(7 * i as u32) ^ i as u64;
        }
        let orig = q;
        ortho(&mut q);
        assert_ne!(q, orig);
        ortho(&mut q);
        assert_eq!(q, orig);
        let w = [0xdead_beefu32, 0x0102_0304, 0xa5a5_5a5a, 0x8000_0001];
        let (a, b) = interleave_in(&w);
        let mut back = [0u32; 4];
        interleave_out(&mut back, a, b);
        assert_eq!(back, w);
    }

    /// FIPS 197 Appendix A.1 / A.3: the last expanded key words, read back from the
    /// bitsliced layout (round key = the cipher of a zero state over one round, so checked
    /// indirectly: AddRoundKey alone on the transposed zero block yields w[4r..4r+4]).
    #[test]
    fn key_expansion_last_words() {
        fn round_key(k: &AesKey, r: usize) -> [u32; 4] {
            let mut q = [0u64; 8];
            add_round_key(&mut q, &k.sk[r * 8..r * 8 + 8]);
            ortho(&mut q);
            let mut w = [0u32; 4];
            interleave_out(&mut w, q[0], q[4]);
            w.map(u32::swap_bytes)
        }
        // A.1: key 2b7e1516 28aed2a6 abf71588 09cf4f3c; w40..w43.
        let k = AesKey::new(&[
            0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf,
            0x4f, 0x3c,
        ]);
        assert_eq!(
            round_key(&k, 0),
            [0x2b7e1516, 0x28aed2a6, 0xabf71588, 0x09cf4f3c]
        );
        assert_eq!(
            round_key(&k, 1),
            [0xa0fafe17, 0x88542cb1, 0x23a33939, 0x2a6c7605]
        );
        assert_eq!(
            round_key(&k, 10),
            [0xd014f9a8, 0xc9ee2589, 0xe13f0cc8, 0xb6630ca6]
        );
        // A.3: key 603deb10 15ca71be 2b73aef0 857d7781 1f352c07 3b6108d7 2d9810a3 0914dff4;
        // w56..w59.
        let k = AesKey::new(&[
            0x60, 0x3d, 0xeb, 0x10, 0x15, 0xca, 0x71, 0xbe, 0x2b, 0x73, 0xae, 0xf0, 0x85, 0x7d,
            0x77, 0x81, 0x1f, 0x35, 0x2c, 0x07, 0x3b, 0x61, 0x08, 0xd7, 0x2d, 0x98, 0x10, 0xa3,
            0x09, 0x14, 0xdf, 0xf4,
        ]);
        assert_eq!(
            round_key(&k, 2),
            [0x9ba35411, 0x8e6925af, 0xa51a8b5f, 0x2067fcde]
        );
        assert_eq!(
            round_key(&k, 14),
            [0xfe4890d1, 0xe6188d0b, 0x046df344, 0x706c631e]
        );
    }

    /// The inverse S-box undoes the reference S-box on all 256 inputs, batched four blocks
    /// at a time like `bitsliced_sbox_truth_table` (the batch runs 64 outputs of the
    /// reference S-box through `inv_sbox` and expects the original bytes back).
    #[test]
    fn inv_sbox_undoes_sbox() {
        for base in (0..256).step_by(64) {
            let mut bytes = [0u8; 64];
            for (i, b) in bytes.iter_mut().enumerate() {
                *b = (base + i) as u8;
            }
            let mut outputs = [0u8; 64];
            for (j, b) in bytes.iter().enumerate() {
                outputs[j] = sbox_reference(*b);
            }
            let mut w = [0u32; 16];
            for (i, c) in outputs.as_chunks::<4>().0.iter().enumerate() {
                w[i] = u32::from_le_bytes(*c);
            }
            let mut q = [0u64; 8];
            for i in 0..4 {
                (q[i], q[i + 4]) = interleave_in(&w[4 * i..4 * i + 4]);
            }
            ortho(&mut q);
            inv_sbox(&mut q);
            ortho(&mut q);
            for i in 0..4 {
                interleave_out(&mut w[4 * i..4 * i + 4], q[i], q[i + 4]);
            }
            for (i, x) in w.iter().enumerate() {
                for (j, b) in x.to_le_bytes().iter().enumerate() {
                    assert_eq!(*b, bytes[4 * i + j], "S^-1(S({:#04x}))", bytes[4 * i + j]);
                }
            }
        }
    }

    /// encrypt_block then decrypt_block is the identity, both key sizes (the RFC 3394
    /// vectors in `tests/w01_wpa.rs` are the full inverse cipher's known answers).
    #[test]
    fn block_round_trip() {
        for k in 0..4u8 {
            let mut key = [0u8; 16];
            key.fill(k);
            let aes = Aes128::new(&key);
            let mut block = [0u8; 16];
            block[..8].fill(k);
            let plain = block;
            aes.encrypt_block(&mut block);
            assert_ne!(block, plain);
            aes.decrypt_block(&mut block);
            assert_eq!(block, plain);

            let mut key = [0u8; 32];
            key[..16].fill(k);
            key[16..].fill(k.wrapping_add(1));
            let aes = Aes256::new(&key);
            let mut block = plain;
            aes.encrypt_block(&mut block);
            aes.decrypt_block(&mut block);
            assert_eq!(block, plain);
        }
    }
}
