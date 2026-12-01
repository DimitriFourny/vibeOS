//! Differential tests: the optimized arithmetic against `common::Big`, a slow schoolbook
//! big-integer reference written independently in the test code (binary long division for
//! every reduction). Inputs are random (a fixed-seed SplitMix64, never the clock) and
//! adversarial (limb boundaries, all ones, p-1, p, p+1, 2^255-1, non-canonical encodings,
//! limbs at the proved input bound 2^54).

mod common;

use common::{Big, Rng, hex, hex_n, order_l, p25519};
use vibe_crypto::curve25519::field::{D, D2, SQRT_M1};
use vibe_crypto::curve25519::{EdwardsPoint, FieldElement, Scalar};
use vibe_crypto::mac::Poly1305;
use vibe_crypto::x25519;

// ---- GF(2^255 - 19) ---------------------------------------------------------------------------

fn fe_value(f: &FieldElement) -> Big {
    let l = f.limbs();
    let mut v = Big::zero();
    for (i, x) in l.iter().enumerate() {
        v = v.add(&Big::from_u64(*x).mul(&Big::pow2(51 * i)));
    }
    v
}

fn fe_check(f: &FieldElement, want: &Big, what: &str) {
    let p = p25519();
    assert!(
        f.limbs().iter().all(|&x| x < 1 << 52),
        "{what}: limb bound broken: {:?}",
        f.limbs()
    );
    assert_eq!(fe_value(f).rem(&p), want.rem(&p), "{what}: value");
    // The encoding is the canonical residue.
    assert_eq!(
        Big::from_le(&f.to_bytes()),
        want.rem(&p),
        "{what}: to_bytes"
    );
}

/// Byte strings for the adversarial field inputs.
fn special_fe_bytes() -> Vec<[u8; 32]> {
    let p = p25519();
    let mut v: Vec<Big> = vec![
        Big::zero(),
        Big::from_u64(1),
        Big::from_u64(2),
        Big::from_u64(19),
        Big::from_u64(121665),
        p.sub(&Big::from_u64(1)),
        p.clone(),
        p.add(&Big::from_u64(1)),
        p.add(&Big::from_u64(18)), // 2^255 - 1, the largest 255-bit value
        p.sub(&Big::from_u64(2)),
        Big::pow2(255).sub(&Big::from_u64(20)),
    ];
    for k in 1..5 {
        v.push(Big::pow2(51 * k));
        v.push(Big::pow2(51 * k).sub(&Big::from_u64(1)));
        v.push(Big::pow2(51 * k).add(&Big::from_u64(1)));
    }
    for k in [64, 128, 192, 254] {
        v.push(Big::pow2(k));
        v.push(Big::pow2(k).sub(&Big::from_u64(1)));
    }
    let mut out: Vec<[u8; 32]> = v.iter().map(|x| x.to_le(32).try_into().unwrap()).collect();
    out.push([0xff; 32]); // top bit set: must be ignored
    let mut t = [0u8; 32];
    t[31] = 0x80; // only the ignored top bit
    out.push(t);
    out
}

/// Interesting limb patterns at the proved input bound (limbs < 2^54).
fn special_limbs() -> Vec<[u64; 5]> {
    let max54 = (1u64 << 54) - 1;
    let max52 = (1u64 << 52) - 1;
    let max51 = (1u64 << 51) - 1;
    vec![
        [max54; 5],
        [max52; 5],
        [max51; 5],
        [max54, 0, max54, 0, max54],
        [0, max54, 0, max54, 0],
        [max51 - 18, max51, max51, max51, max51], // p in limbs
        [max51 - 17, max51, max51, max51, max51], // p + 1
        [1 << 51, 0, 0, 0, 0],
        [0, 0, 0, 0, 1 << 51], // 2^255 = 19
    ]
}

fn random_limbs(rng: &mut Rng, bits: u32) -> [u64; 5] {
    core::array::from_fn(|_| rng.next() >> (64 - bits))
}

#[test]
fn field_constants() {
    let p = p25519();
    let inv = |x: &Big| x.pow_mod(&p.sub(&Big::from_u64(2)), &p);
    let d = p
        .sub(&Big::from_u64(121665))
        .mul(&inv(&Big::from_u64(121666)))
        .rem(&p);
    assert_eq!(fe_value(&D).rem(&p), d);
    assert_eq!(fe_value(&D2).rem(&p), d.add(&d).rem(&p));
    let i = fe_value(&SQRT_M1);
    assert_eq!(i.mul(&i).rem(&p), p.sub(&Big::from_u64(1)));
    // sqrt(-1) = 2^((p-1)/4), as the RFC 8032 decoder assumes.
    let e = p.sub(&Big::from_u64(1)).rem(&Big::pow2(400)); // p - 1
    let quarter = {
        // (p - 1) / 4 by shifting: p - 1 = 2^255 - 20 is divisible by 4.
        Big::pow2(253).sub(&Big::from_u64(5))
    };
    assert_eq!(quarter.add(&quarter).add(&quarter).add(&quarter), e);
    assert_eq!(Big::from_u64(2).pow_mod(&quarter, &p), i);
}

#[test]
fn field_random_and_special_inputs() {
    let p = p25519();
    let mut rng = Rng(0x5eed_f1e1d);
    let mut inputs: Vec<FieldElement> = special_fe_bytes()
        .iter()
        .map(FieldElement::from_bytes)
        .collect();
    inputs.extend(special_limbs().into_iter().map(FieldElement::from_limbs));
    for _ in 0..60 {
        inputs.push(FieldElement::from_bytes(&rng.bytes()));
        inputs.push(FieldElement::from_limbs(random_limbs(&mut rng, 54)));
        inputs.push(FieldElement::from_limbs(random_limbs(&mut rng, 52)));
    }
    for (i, a) in inputs.iter().enumerate() {
        let av = fe_value(a);
        // Unary operations.
        fe_check(&a.square(), &av.mul(&av), "square");
        fe_check(&a.neg(), &p.mul(&Big::from_u64(4)).sub(&av.rem(&p)), "neg");
        fe_check(
            &a.mul_small(121665),
            &av.mul(&Big::from_u64(121665)),
            "mul_small",
        );
        let k = (rng.next() >> 44) as u32; // < 2^20
        fe_check(
            &a.mul_small(k),
            &av.mul(&Big::from_u64(k as u64)),
            "mul_small random",
        );
        fe_check(&a.pow2k(3), &av.pow_mod(&Big::from_u64(8), &p), "pow2k");
        assert_eq!(a.is_zero().into_bool(), av.rem(&p).is_zero(), "is_zero");
        assert_eq!(
            a.is_negative().into_bool(),
            av.rem(&p).bit(0),
            "is_negative"
        );
        // Binary operations against a few partners (quadratic in a subset only).
        for b in inputs.iter().skip(i % 7).step_by(9) {
            let bv = fe_value(b);
            fe_check(&a.add(b), &av.add(&bv), "add");
            fe_check(&a.sub(b), &av.add(&p).sub(&bv.rem(&p)), "sub");
            fe_check(&a.mul(b), &av.mul(&bv), "mul");
            assert_eq!(a.ct_eq(b).into_bool(), av.rem(&p) == bv.rem(&p), "ct_eq");
        }
    }
}

#[test]
fn field_inversion_and_roots() {
    let p = p25519();
    let mut rng = Rng(7);
    let mut inputs: Vec<FieldElement> = special_fe_bytes()
        .iter()
        .map(FieldElement::from_bytes)
        .collect();
    for _ in 0..24 {
        inputs.push(FieldElement::from_bytes(&rng.bytes()));
    }
    inputs.push(FieldElement::from_limbs([(1 << 54) - 1; 5]));
    let pm2 = p.sub(&Big::from_u64(2));
    let p58 = Big::pow2(252).sub(&Big::from_u64(3));
    for a in &inputs {
        let av = fe_value(a);
        fe_check(&a.invert(), &av.pow_mod(&pm2, &p), "invert");
        fe_check(&a.pow_p58(), &av.pow_mod(&p58, &p), "pow_p58");
        if !av.rem(&p).is_zero() {
            assert!(a.mul(&a.invert()) == FieldElement::ONE);
        }
    }
}

/// A random walk: each step feeds the previous results (whose limbs sit anywhere below the
/// 2^52 invariant) into a random operation, checked against the model value.
#[test]
fn field_random_walk() {
    let p = p25519();
    let mut rng = Rng(42);
    let mut regs: Vec<(FieldElement, Big)> = (0..4)
        .map(|_| {
            let f = FieldElement::from_bytes(&rng.bytes());
            let v = fe_value(&f);
            (f, v)
        })
        .collect();
    for step in 0..4000 {
        let i = rng.below(4) as usize;
        let j = rng.below(4) as usize;
        let (a, av) = regs[i].clone();
        let (b, bv) = regs[j].clone();
        let (r, rv) = match rng.below(5) {
            0 => (a.add(&b), av.add(&bv)),
            1 => (a.sub(&b), av.add(&p).sub(&bv.rem(&p))),
            2 => (a.mul(&b), av.mul(&bv)),
            3 => (a.square(), av.mul(&av)),
            _ => (a.neg(), p.sub(&av.rem(&p))),
        };
        let rv = rv.rem(&p);
        fe_check(&r, &rv, &format!("walk step {step}"));
        let k = rng.below(4) as usize;
        regs[k] = (r, rv);
    }
}

#[test]
fn field_encoding() {
    let p = p25519();
    for b in special_fe_bytes() {
        let f = FieldElement::from_bytes(&b);
        let mut masked = b;
        masked[31] &= 0x7f;
        let v = Big::from_le(&masked);
        assert_eq!(Big::from_le(&f.to_bytes()), v.rem(&p));
        // Canonical inputs round-trip; non-canonical ones (p..2^255-1) do not.
        assert_eq!(f.to_bytes() == masked, v < p);
    }
}

// ---- scalars mod L ----------------------------------------------------------------------------

fn sc_value(s: &Scalar) -> Big {
    Big::from_le(&s.to_bytes())
}

fn special_wide() -> Vec<[u8; 64]> {
    let l = order_l();
    let mut v: Vec<Big> = vec![
        Big::zero(),
        Big::from_u64(1),
        l.sub(&Big::from_u64(1)),
        l.clone(),
        l.add(&Big::from_u64(1)),
        l.mul(&Big::from_u64(8)),
        l.mul(&l),
        l.mul(&l).sub(&Big::from_u64(1)),
        Big::pow2(252),
        Big::pow2(253).sub(&Big::from_u64(1)),
        Big::pow2(256).sub(&Big::from_u64(1)),
        Big::pow2(260),
        Big::pow2(260).sub(&Big::from_u64(1)),
        Big::pow2(512).sub(&Big::from_u64(1)),
        Big::pow2(511),
    ];
    for k in 1..10 {
        v.push(Big::pow2(52 * k).sub(&Big::from_u64(1)));
        v.push(Big::pow2(52 * k));
    }
    v.iter().map(|x| x.to_le(64).try_into().unwrap()).collect()
}

#[test]
fn scalar_wide_reduction() {
    let l = order_l();
    assert_eq!(
        Big::from_le(&vibe_crypto::curve25519::scalar::L_BYTES),
        l,
        "L_BYTES"
    );
    let mut rng = Rng(99);
    let mut inputs = special_wide();
    for _ in 0..300 {
        inputs.push(rng.bytes());
    }
    for w in &inputs {
        let s = Scalar::from_bytes_mod_order_wide(w);
        assert_eq!(
            sc_value(&s),
            Big::from_le(w).rem(&l),
            "wide {}",
            common::to_hex(w)
        );
        let n: [u8; 32] = w[..32].try_into().unwrap();
        let s = Scalar::from_bytes_mod_order(&n);
        assert_eq!(sc_value(&s), Big::from_le(&n).rem(&l));
        // Canonical parsing accepts exactly the values below L.
        let c = Scalar::from_canonical_bytes(&n);
        assert_eq!(
            c.is_some(),
            Big::from_le(&n) < l,
            "canonical {}",
            common::to_hex(&n)
        );
        if let Some(c) = c {
            assert_eq!(c.to_bytes(), n);
        }
    }
}

#[test]
fn scalar_arithmetic() {
    let l = order_l();
    let mut rng = Rng(1234);
    let mut xs: Vec<Scalar> = special_wide()
        .iter()
        .map(Scalar::from_bytes_mod_order_wide)
        .collect();
    for _ in 0..60 {
        xs.push(Scalar::from_bytes_mod_order_wide(&rng.bytes()));
    }
    for (i, a) in xs.iter().enumerate() {
        let av = sc_value(a);
        assert_eq!(sc_value(&a.neg()), l.sub(&av).rem(&l), "neg");
        for b in xs.iter().skip(i % 5).step_by(6) {
            let bv = sc_value(b);
            assert_eq!(sc_value(&a.add(b)), av.add(&bv).rem(&l), "add");
            assert_eq!(sc_value(&a.mul(b)), av.mul(&bv).rem(&l), "mul");
            let c = &xs[(i * 7 + 3) % xs.len()];
            assert_eq!(
                sc_value(&a.mul_add(b, c)),
                av.mul(&bv).add(&sc_value(c)).rem(&l),
                "mul_add"
            );
        }
    }
}

#[test]
fn scalar_digit_recodings() {
    let mut rng = Rng(5);
    let mut xs: Vec<Scalar> = special_wide()
        .iter()
        .map(Scalar::from_bytes_mod_order_wide)
        .collect();
    for _ in 0..200 {
        xs.push(Scalar::from_bytes_mod_order_wide(&rng.bytes()));
    }
    for s in &xs {
        let v = sc_value(s);
        // Signed radix 16: digits in [-8, 8], sum e[i]·16^i = s.
        let e = s.to_radix16();
        let (mut pos, mut neg) = (Big::zero(), Big::zero());
        for (i, d) in e.iter().enumerate() {
            assert!((-8..=8).contains(d));
            let t = Big::from_u64(d.unsigned_abs() as u64).mul(&Big::pow2(4 * i));
            if *d >= 0 {
                pos = pos.add(&t);
            } else {
                neg = neg.add(&t);
            }
        }
        assert_eq!(pos.sub(&neg), v, "radix16");
        // Width-5 NAF: odd digits in (-16, 16), non-zero digits at least 5 apart.
        let naf = s.non_adjacent_form_vartime(5);
        let (mut pos, mut neg) = (Big::zero(), Big::zero());
        let mut last: Option<usize> = None;
        for (i, d) in naf.iter().enumerate() {
            if *d == 0 {
                continue;
            }
            assert!(d % 2 != 0 && (-15..=15).contains(d), "naf digit {d}");
            if let Some(j) = last {
                assert!(i - j >= 5, "naf adjacency");
            }
            last = Some(i);
            let t = Big::from_u64(d.unsigned_abs() as u64).mul(&Big::pow2(i));
            if *d > 0 {
                pos = pos.add(&t);
            } else {
                neg = neg.add(&t);
            }
        }
        assert_eq!(pos.sub(&neg), v, "naf");
    }
}

// ---- Poly1305 -----------------------------------------------------------------------------------

/// RFC 8439 section 2.5.1, literally, on big integers.
fn poly1305_reference(key: &[u8; 32], msg: &[u8]) -> [u8; 16] {
    let p = Big::pow2(130).sub(&Big::from_u64(5));
    let mut r = key[..16].to_vec();
    for i in [3, 7, 11, 15] {
        r[i] &= 15;
    }
    for i in [4, 8, 12] {
        r[i] &= 252;
    }
    let r = Big::from_le(&r);
    let s = Big::from_le(&key[16..]);
    let mut acc = Big::zero();
    for chunk in msg.chunks(16) {
        let mut n = chunk.to_vec();
        n.push(1);
        acc = acc.add(&Big::from_le(&n)).mul(&r).rem(&p);
    }
    let t = acc.add(&s).rem(&Big::pow2(128));
    t.to_le(16).try_into().unwrap()
}

#[test]
fn poly1305_against_reference() {
    let mut rng = Rng(1305);
    let mut keys: Vec<[u8; 32]> = Vec::new();
    // r = 0, r = 1, r with every allowed bit, s = 0, s = all ones.
    let mut k = [0u8; 32];
    keys.push(k);
    k[0] = 1;
    keys.push(k);
    k[16..].fill(0xff);
    keys.push(k);
    keys.push([0xff; 32]); // clamps to the largest r
    let mut k = [0xff; 32];
    k[16..].fill(0);
    keys.push(k);
    for _ in 0..40 {
        keys.push(rng.bytes());
    }
    let mut msgs: Vec<Vec<u8>> = vec![
        vec![],
        vec![0xff; 16],
        vec![0xff; 17],
        vec![0xff; 64],
        vec![0xff; 1000],
        vec![0; 48],
    ];
    // With r = 1, h after two blocks is c1 + c2 and can be steered to [p, 2^130): blocks that
    // make the accumulator exactly p - 1, p, p + 1 and 2^130 - 1 before the final reduction.
    let p = Big::pow2(130).sub(&Big::from_u64(5));
    let full = Big::pow2(128);
    for target in [
        p.sub(&Big::from_u64(1)),
        p.clone(),
        p.add(&Big::from_u64(1)),
        p.add(&Big::from_u64(4)),
        Big::pow2(130).sub(&Big::from_u64(1)),
    ] {
        // target = (2^128 + m1) + (2^128 + m2) + (2^128 + m3), each m < 2^128.
        let max = full.sub(&Big::from_u64(1));
        let mut rest = target.sub(&full.mul(&Big::from_u64(3)));
        let mut m = Vec::new();
        for _ in 0..3 {
            let mi = if rest > max {
                max.clone()
            } else {
                rest.clone()
            };
            rest = rest.sub(&mi);
            m.extend(mi.to_le(16));
        }
        assert!(rest.is_zero());
        msgs.push(m);
    }
    for len in [1, 15, 31, 33, 63, 65, 129] {
        msgs.push(rng.vec(len));
    }
    for _ in 0..30 {
        let n = rng.below(300) as usize;
        msgs.push(rng.vec(n));
    }
    for k in &keys {
        for m in &msgs {
            assert_eq!(
                Poly1305::mac(k, m),
                poly1305_reference(k, m),
                "key {} len {}",
                common::to_hex(k),
                m.len()
            );
        }
    }
}

// ---- X25519 and Edwards points against an affine big-integer model ---------------------------

/// RFC 7748 section 5's ladder, transcribed on big integers.
fn x25519_reference(k: &[u8; 32], u: &[u8; 32]) -> [u8; 32] {
    let p = p25519();
    let mut k = *k;
    k[0] &= 248;
    k[31] &= 127;
    k[31] |= 64;
    let k = Big::from_le(&k);
    let mut u = *u;
    u[31] &= 127;
    let x1 = Big::from_le(&u).rem(&p);
    let (mut x2, mut z2, mut x3, mut z3) =
        (Big::from_u64(1), Big::zero(), x1.clone(), Big::from_u64(1));
    let mut swap = false;
    let m = |a: &Big, b: &Big| a.mul(b).rem(&p);
    let add = |a: &Big, b: &Big| a.add(b).rem(&p);
    let sub = |a: &Big, b: &Big| a.add(&p).sub(b).rem(&p);
    for t in (0..255).rev() {
        let kt = k.bit(t);
        if swap ^ kt {
            std::mem::swap(&mut x2, &mut x3);
            std::mem::swap(&mut z2, &mut z3);
        }
        swap = kt;
        let a = add(&x2, &z2);
        let aa = m(&a, &a);
        let b = sub(&x2, &z2);
        let bb = m(&b, &b);
        let e = sub(&aa, &bb);
        let c = add(&x3, &z3);
        let d = sub(&x3, &z3);
        let da = m(&d, &a);
        let cb = m(&c, &b);
        let t1 = add(&da, &cb);
        x3 = m(&t1, &t1);
        let t2 = sub(&da, &cb);
        z3 = m(&x1, &m(&t2, &t2));
        x2 = m(&aa, &bb);
        z2 = m(&e, &add(&aa, &m(&Big::from_u64(121665), &e)));
    }
    if swap {
        std::mem::swap(&mut x2, &mut x3);
        std::mem::swap(&mut z2, &mut z3);
    }
    let r = m(&x2, &z2.pow_mod(&p.sub(&Big::from_u64(2)), &p));
    r.to_le(32).try_into().unwrap()
}

#[test]
fn x25519_against_reference() {
    let mut rng = Rng(25519);
    let mut us: Vec<[u8; 32]> = special_fe_bytes();
    for _ in 0..4 {
        us.push(rng.bytes());
    }
    let ks: Vec<[u8; 32]> = vec![[0; 32], [0xff; 32], rng.bytes(), rng.bytes()];
    for (i, u) in us.iter().enumerate() {
        let k = &ks[i % ks.len()];
        assert_eq!(
            x25519::x25519_unchecked(k, u),
            x25519_reference(k, u),
            "u {}",
            common::to_hex(u)
        );
    }
}

/// Affine twisted Edwards addition on big integers (the textbook formula).
fn affine_add(a: &(Big, Big), b: &(Big, Big)) -> (Big, Big) {
    let p = p25519();
    let d = fe_value(&D).rem(&p);
    let inv = |x: &Big| x.pow_mod(&p.sub(&Big::from_u64(2)), &p);
    let (x1, y1) = a;
    let (x2, y2) = b;
    let t = d.mul(x1).mul(x2).rem(&p).mul(y1).mul(y2).rem(&p);
    let xn = x1.mul(y2).add(&y1.mul(x2)).rem(&p);
    let yn = y1.mul(y2).add(&x1.mul(x2)).rem(&p);
    let x = xn.mul(&inv(&Big::from_u64(1).add(&t).rem(&p))).rem(&p);
    let y = yn
        .mul(&inv(&Big::from_u64(1).add(&p).sub(&t).rem(&p)))
        .rem(&p);
    (x, y)
}

fn affine_encode(pt: &(Big, Big)) -> [u8; 32] {
    let mut b: [u8; 32] = pt.1.to_le(32).try_into().unwrap();
    if pt.0.bit(0) {
        b[31] |= 0x80;
    }
    b
}

fn affine_mul(s: &Big, pt: &(Big, Big)) -> (Big, Big) {
    let mut r = (Big::zero(), Big::from_u64(1));
    for i in (0..s.bits()).rev() {
        r = affine_add(&r, &r);
        if s.bit(i) {
            r = affine_add(&r, pt);
        }
    }
    r
}

#[test]
fn edwards_against_affine_model() {
    let base: [u8; 32] = hex_n("5866666666666666666666666666666666666666666666666666666666666666");
    let b = EdwardsPoint::basepoint();
    assert!(b.is_valid());
    assert_eq!(b.compress(), base);
    // The model's base point, decoded independently: y = 4/5, x even.
    let p = p25519();
    let y = Big::from_u64(4)
        .mul(&Big::from_u64(5).pow_mod(&p.sub(&Big::from_u64(2)), &p))
        .rem(&p);
    // x of the base point (RFC 8032 section 5.1; the even root), independently of the library.
    let bx = Big::from_le(&hex(
        "1ad5258f602d56c9b2a7259560c72c695cdcd6fd31e2a4c0fe536ecdd3366921",
    ));
    assert!(!bx.bit(0));
    // On the curve: -x^2 + y^2 = 1 + d x^2 y^2.
    let d = fe_value(&D).rem(&p);
    let xx = bx.mul(&bx).rem(&p);
    let yy = y.mul(&y).rem(&p);
    assert_eq!(
        yy.add(&p).sub(&xx).rem(&p),
        Big::from_u64(1).add(&d.mul(&xx).mul(&yy)).rem(&p)
    );
    let model_b = (bx, y);
    assert_eq!(affine_encode(&model_b), base);

    let mut rng = Rng(8032);
    let l = order_l();
    let mut scalars = vec![
        Scalar::from_bytes_mod_order(&[1; 32]),
        Scalar::ONE,
        Scalar::from_bytes_mod_order_wide(&l.sub(&Big::from_u64(1)).to_le(64).try_into().unwrap()),
    ];
    for _ in 0..3 {
        scalars.push(Scalar::from_bytes_mod_order_wide(&rng.bytes()));
    }
    for s in &scalars {
        let sv = sc_value(s);
        let want = affine_encode(&affine_mul(&sv, &model_b));
        let got = EdwardsPoint::mul_base(s);
        assert!(got.is_valid());
        assert_eq!(
            got.compress(),
            want,
            "[s]B for s = {}",
            common::to_hex(&s.to_bytes())
        );
    }
}

#[test]
fn edwards_group_laws() {
    let mut rng = Rng(77);
    let b = EdwardsPoint::basepoint();
    let l_minus_1 = Scalar::ONE.neg();
    // [L-1]B + B = identity, [L-1]B = -B.
    let m = EdwardsPoint::mul_base(&l_minus_1);
    assert!(m.add(&b).is_identity().into_bool());
    assert!(m == b.neg());
    assert!(EdwardsPoint::IDENTITY.is_small_order().into_bool());
    assert!(!b.is_small_order().into_bool());
    for _ in 0..20 {
        let x = Scalar::from_bytes_mod_order_wide(&rng.bytes());
        let y = Scalar::from_bytes_mod_order_wide(&rng.bytes());
        let px = EdwardsPoint::mul_base(&x);
        let py = EdwardsPoint::mul_base(&y);
        // Homomorphism and commutativity of the two multiplications.
        assert!(px.add(&py) == EdwardsPoint::mul_base(&x.add(&y)));
        assert!(px.mul(&y) == py.mul(&x));
        assert!(px.mul(&y) == EdwardsPoint::mul_base(&x.mul(&y)));
        // Variable-time double multiplication agrees with the constant-time one.
        let a = EdwardsPoint::mul_base(&Scalar::from_bytes_mod_order_wide(&rng.bytes()));
        let v = EdwardsPoint::vartime_double_scalar_mul_basepoint(&x, &a, &y);
        assert!(v == a.mul(&x).add(&py));
        // Complete formulas: P + P through the addition law equals doubling; P - P = O.
        assert!(px.add(&px) == px.double());
        assert!(px.sub(&px).is_identity().into_bool());
        assert!(px.add(&EdwardsPoint::IDENTITY) == px);
        // Encoding round trip.
        let e = px.compress();
        let q = EdwardsPoint::decompress_vartime(&e).unwrap();
        assert!(q == px && q.is_valid());
    }
}

/// The eight points of small order and their canonical encodings decode, are of small
/// order, and generate the 8-torsion subgroup.
#[test]
fn edwards_torsion() {
    let encodings = [
        "0100000000000000000000000000000000000000000000000000000000000000", // identity
        "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f", // (0, -1), order 2
        "0000000000000000000000000000000000000000000000000000000000000080", // order 4 (x<0)
        "0000000000000000000000000000000000000000000000000000000000000000", // order 4
        "c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac037a", // order 8
        "c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac03fa", // order 8
        "26e8958fc2b227b045c3f489f2ef98f0d5dfac05d3c63339b13802886d53fc05", // order 8
        "26e8958fc2b227b045c3f489f2ef98f0d5dfac05d3c63339b13802886d53fc85", // order 8
    ];
    let pts: Vec<EdwardsPoint> = encodings
        .iter()
        .map(|h| EdwardsPoint::decompress_vartime(&hex_n(h)).unwrap_or_else(|| panic!("{h}")))
        .collect();
    for (pt, h) in pts.iter().zip(encodings) {
        assert!(pt.is_valid(), "{h}");
        assert!(pt.is_small_order().into_bool(), "{h}");
        assert_eq!(common::to_hex(&pt.compress()), h);
    }
    // x = 0 with the sign bit set: (0, 1) and (0, -1) have non-canonical encodings.
    for bad in [
        "0100000000000000000000000000000000000000000000000000000000000080",
        "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
    ] {
        assert!(
            EdwardsPoint::decompress_vartime(&hex_n(bad)).is_none(),
            "{bad}"
        );
    }
    // y >= p is rejected (y = p, y = p + 1, y = 2^255 - 1), whatever the sign bit.
    for bad in [
        "edffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        "eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        "eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
    ] {
        assert!(
            EdwardsPoint::decompress_vartime(&hex_n(bad)).is_none(),
            "{bad}"
        );
    }
}

/// About half of all y values have no x: decoding must say so, never return a bogus point.
#[test]
fn edwards_decoding_random() {
    let mut rng = Rng(3);
    let (mut ok, mut bad) = (0, 0);
    for _ in 0..2000 {
        let b: [u8; 32] = rng.bytes();
        match EdwardsPoint::decompress_vartime(&b) {
            Some(pt) => {
                assert!(pt.is_valid());
                assert_eq!(pt.compress(), b);
                ok += 1;
            }
            None => bad += 1,
        }
    }
    assert!(ok > 800 && bad > 800, "{ok} decoded, {bad} rejected");
}
