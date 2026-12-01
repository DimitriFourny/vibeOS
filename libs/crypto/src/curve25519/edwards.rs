//! The twisted Edwards curve `-x^2 + y^2 = 1 + d·x^2·y^2` over GF(2^255 - 19) (Ed25519's).
//!
//! Construction (Hisil–Wong–Carter–Dawson, "Twisted Edwards Curves Revisited", 2008, as used
//! by ref10, ed25519-donna and curve25519-dalek):
//!
//! * points in **extended** coordinates `(X:Y:Z:T)`, `x = X/Z`, `y = Y/Z`, `T = XY/Z`;
//! * addition with the unified `add-2008-hwcd-3` formulas (`a = -1`, `k = 2d`) against a
//!   cached "Niels" form `(Y+X, Y-X, Z, 2dT)`. For `a = -1` (a square mod p) and `d` a
//!   non-square these formulas are **complete**: correct for every pair of curve points,
//!   doubling and the identity included, with no exceptional case to branch on;
//! * doubling with `dbl-2008-hwcd`, through the "completed" `((X:Z), (Y:T))` form.
//!
//! Scalar multiplication:
//! * [`EdwardsPoint::mul`] — **constant time**: signed radix-16 digits (`[-8, 8]`), a table of
//!   `1P..8P` built at run time, four doublings and one addition per digit, the table entry
//!   chosen by a full scan with masked selects and negated with a masked select. Used for
//!   everything secret (Ed25519 key generation and signing).
//! * [`EdwardsPoint::vartime_double_scalar_mul_basepoint`] — **variable time**, `[a]A + [b]B`
//!   by interleaved width-5 NAF (Straus); only for public inputs (signature verification).

use super::field::{D, D2, FieldElement, SQRT_M1};
use super::scalar::Scalar;
use crate::ct::{self, Choice, CtSelect};

#[derive(Clone, Copy, Debug)]
pub struct EdwardsPoint {
    x: FieldElement,
    y: FieldElement,
    z: FieldElement,
    t: FieldElement,
}

#[derive(Clone, Copy)]
struct ProjectivePoint {
    x: FieldElement,
    y: FieldElement,
    z: FieldElement,
}

/// `((X:Z), (Y:T))`: `x = X/Z`, `y = Y/T`. The output of additions and doublings.
#[derive(Clone, Copy)]
struct CompletedPoint {
    x: FieldElement,
    y: FieldElement,
    z: FieldElement,
    t: FieldElement,
}

/// `(Y+X, Y-X, Z, 2dT)`: a point prepared for being added.
#[derive(Clone, Copy)]
struct NielsPoint {
    y_plus_x: FieldElement,
    y_minus_x: FieldElement,
    z: FieldElement,
    t2d: FieldElement,
}

/// The standard base point B (RFC 8032: y = 4/5, x positive).
const BASEPOINT: EdwardsPoint = EdwardsPoint {
    x: FieldElement([
        1738742601995546,
        1146398526822698,
        2070867633025821,
        562264141797630,
        587772402128613,
    ]),
    y: FieldElement([
        1801439850948184,
        1351079888211148,
        450359962737049,
        900719925474099,
        1801439850948198,
    ]),
    z: FieldElement::ONE,
    t: FieldElement([
        1841354044333475,
        16398895984059,
        755974180946558,
        900171276175154,
        1821297809914039,
    ]),
};

impl CompletedPoint {
    fn to_extended(self) -> EdwardsPoint {
        EdwardsPoint {
            x: self.x.mul(&self.t),
            y: self.y.mul(&self.z),
            z: self.z.mul(&self.t),
            t: self.x.mul(&self.y),
        }
    }

    fn to_projective(self) -> ProjectivePoint {
        ProjectivePoint {
            x: self.x.mul(&self.t),
            y: self.y.mul(&self.z),
            z: self.z.mul(&self.t),
        }
    }
}

impl ProjectivePoint {
    const IDENTITY: ProjectivePoint = ProjectivePoint {
        x: FieldElement::ZERO,
        y: FieldElement::ONE,
        z: FieldElement::ONE,
    };

    /// `dbl-2008-hwcd` for `a = -1`.
    fn double(&self) -> CompletedPoint {
        let xx = self.x.square();
        let yy = self.y.square();
        let zz = self.z.square();
        let zz2 = zz.add(&zz);
        let xy2 = self.x.add(&self.y).square();
        let y = yy.add(&xx);
        let z = yy.sub(&xx);
        CompletedPoint {
            x: xy2.sub(&y),
            y,
            z,
            t: zz2.sub(&z),
        }
    }
}

impl NielsPoint {
    const IDENTITY: NielsPoint = NielsPoint {
        y_plus_x: FieldElement::ONE,
        y_minus_x: FieldElement::ONE,
        z: FieldElement::ONE,
        t2d: FieldElement::ZERO,
    };

    fn neg(&self) -> NielsPoint {
        NielsPoint {
            y_plus_x: self.y_minus_x,
            y_minus_x: self.y_plus_x,
            z: self.z,
            t2d: self.t2d.neg(),
        }
    }
}

impl CtSelect for NielsPoint {
    fn ct_select(c: Choice, a: &Self, b: &Self) -> Self {
        NielsPoint {
            y_plus_x: FieldElement::ct_select(c, &a.y_plus_x, &b.y_plus_x),
            y_minus_x: FieldElement::ct_select(c, &a.y_minus_x, &b.y_minus_x),
            z: FieldElement::ct_select(c, &a.z, &b.z),
            t2d: FieldElement::ct_select(c, &a.t2d, &b.t2d),
        }
    }
}

/// `table[|d| - 1]` (or the identity for `d = 0`), negated if `d < 0`, by scanning the whole
/// table with masked selects: the memory access pattern and timing do not depend on `d`.
fn select_signed(table: &[NielsPoint; 8], d: i8) -> NielsPoint {
    let sign = ct::barrier((d >> 7) as u8); // 0xff if negative (arithmetic shift), else 0
    let abs = (d as u8 ^ sign).wrapping_sub(sign);
    let mut t = NielsPoint::IDENTITY;
    for (j, e) in table.iter().enumerate() {
        t.ct_assign(e, ct::eq_u64(abs as u64, j as u64 + 1));
    }
    let neg = t.neg();
    t.ct_assign(&neg, Choice::from_bit(sign & 1));
    t
}

impl EdwardsPoint {
    pub const IDENTITY: EdwardsPoint = EdwardsPoint {
        x: FieldElement::ZERO,
        y: FieldElement::ONE,
        z: FieldElement::ONE,
        t: FieldElement::ZERO,
    };

    pub const fn basepoint() -> EdwardsPoint {
        BASEPOINT
    }

    fn to_projective(self) -> ProjectivePoint {
        ProjectivePoint {
            x: self.x,
            y: self.y,
            z: self.z,
        }
    }

    fn to_niels(self) -> NielsPoint {
        NielsPoint {
            y_plus_x: self.y.add(&self.x),
            y_minus_x: self.y.sub(&self.x),
            z: self.z,
            t2d: self.t.mul(&D2),
        }
    }

    /// `add-2008-hwcd-3`.
    fn add_niels(&self, q: &NielsPoint) -> CompletedPoint {
        let pp = self.y.add(&self.x).mul(&q.y_plus_x);
        let mm = self.y.sub(&self.x).mul(&q.y_minus_x);
        let tt2d = self.t.mul(&q.t2d);
        let zz = self.z.mul(&q.z);
        let zz2 = zz.add(&zz);
        CompletedPoint {
            x: pp.sub(&mm),
            y: pp.add(&mm),
            z: zz2.add(&tt2d),
            t: zz2.sub(&tt2d),
        }
    }

    /// `self - q` (adding the negated cached point, written out).
    fn sub_niels(&self, q: &NielsPoint) -> CompletedPoint {
        let pm = self.y.add(&self.x).mul(&q.y_minus_x);
        let mp = self.y.sub(&self.x).mul(&q.y_plus_x);
        let tt2d = self.t.mul(&q.t2d);
        let zz = self.z.mul(&q.z);
        let zz2 = zz.add(&zz);
        CompletedPoint {
            x: pm.sub(&mp),
            y: pm.add(&mp),
            z: zz2.sub(&tt2d),
            t: zz2.add(&tt2d),
        }
    }

    pub fn add(&self, q: &EdwardsPoint) -> EdwardsPoint {
        self.add_niels(&q.to_niels()).to_extended()
    }

    pub fn sub(&self, q: &EdwardsPoint) -> EdwardsPoint {
        self.sub_niels(&q.to_niels()).to_extended()
    }

    pub fn neg(&self) -> EdwardsPoint {
        EdwardsPoint {
            x: self.x.neg(),
            y: self.y,
            z: self.z,
            t: self.t.neg(),
        }
    }

    pub fn double(&self) -> EdwardsPoint {
        self.to_projective().double().to_extended()
    }

    /// `[2^k]self`, `k >= 1`.
    fn mul_by_pow2(&self, k: u32) -> EdwardsPoint {
        let mut p = self.to_projective();
        for _ in 1..k {
            p = p.double().to_projective();
        }
        p.double().to_extended()
    }

    /// `[8]self`.
    pub fn mul_by_cofactor(&self) -> EdwardsPoint {
        self.mul_by_pow2(3)
    }

    /// `[s]self` in constant time (see the module docs).
    pub fn mul(&self, s: &Scalar) -> EdwardsPoint {
        let mut table = [NielsPoint::IDENTITY; 8];
        let mut multiple = *self;
        let p = self.to_niels();
        table[0] = p;
        for entry in table.iter_mut().skip(1) {
            multiple = multiple.add_niels(&p).to_extended();
            *entry = multiple.to_niels();
        }
        let mut digits = s.to_radix16();
        let mut q = EdwardsPoint::IDENTITY;
        for i in (0..64).rev() {
            if i != 63 {
                q = q.mul_by_pow2(4);
            }
            q = q.add_niels(&select_signed(&table, digits[i])).to_extended();
        }
        // Every entry and the running multiple are secret multiples of the point when the
        // scalar is secret.
        crate::zeroize::Zeroize::zeroize(&mut digits);
        for e in table.iter_mut() {
            for f in [&mut e.y_plus_x, &mut e.y_minus_x, &mut e.z, &mut e.t2d] {
                crate::zeroize::Zeroize::zeroize(&mut f.0);
            }
        }
        for f in [
            &mut multiple.x,
            &mut multiple.y,
            &mut multiple.z,
            &mut multiple.t,
        ] {
            crate::zeroize::Zeroize::zeroize(&mut f.0);
        }
        q
    }

    /// `[s]B` in constant time.
    pub fn mul_base(s: &Scalar) -> EdwardsPoint {
        BASEPOINT.mul(s)
    }

    /// `[a]A + [b]B`, **variable time** (public inputs only).
    pub fn vartime_double_scalar_mul_basepoint(
        a: &Scalar,
        big_a: &EdwardsPoint,
        b: &Scalar,
    ) -> EdwardsPoint {
        let a_naf = a.non_adjacent_form_vartime(5);
        let b_naf = b.non_adjacent_form_vartime(5);
        let table_a = odd_multiples(big_a);
        let table_b = odd_multiples(&BASEPOINT);
        let Some(top) = (0..256).rev().find(|&i| a_naf[i] != 0 || b_naf[i] != 0) else {
            return EdwardsPoint::IDENTITY;
        };
        let mut r = ProjectivePoint::IDENTITY;
        let mut i = top;
        loop {
            let mut t = r.double();
            for (naf, table) in [(&a_naf, &table_a), (&b_naf, &table_b)] {
                let d = naf[i];
                if d > 0 {
                    t = t.to_extended().add_niels(&table[(d / 2) as usize]);
                } else if d < 0 {
                    t = t.to_extended().sub_niels(&table[(-d / 2) as usize]);
                }
            }
            if i == 0 {
                return t.to_extended();
            }
            r = t.to_projective();
            i -= 1;
        }
    }

    /// RFC 8032 section 5.1.2 encoding: `y` with the low bit of `x` in bit 255.
    pub fn compress(&self) -> [u8; 32] {
        let zinv = self.z.invert();
        let x = self.x.mul(&zinv);
        let y = self.y.mul(&zinv);
        let mut b = y.to_bytes();
        b[31] ^= x.is_negative().mask_u8() & 0x80;
        b
    }

    /// RFC 8032 section 5.1.3 decoding, strictly: `None` if `y >= p` (non-canonical), if
    /// `x^2 = (y^2 - 1)/(d·y^2 + 1)` has no root, or if `x = 0` with the sign bit set.
    /// Variable time (decoding works on public data).
    pub fn decompress_vartime(b: &[u8; 32]) -> Option<EdwardsPoint> {
        let sign = b[31] >> 7;
        let y = FieldElement::from_bytes(b);
        let mut canonical = *b;
        canonical[31] &= 0x7f;
        if y.to_bytes() != canonical {
            return None;
        }
        let yy = y.square();
        let u = yy.sub(&FieldElement::ONE);
        let v = yy.mul(&D).add(&FieldElement::ONE); // never 0: d is not a square
        // Candidate root x = u·v^3·(u·v^7)^((p-5)/8) (RFC 8032 section 5.1.3 step 2).
        let v3 = v.square().mul(&v);
        let v7 = v3.square().mul(&v);
        let mut x = u.mul(&v3).mul(&u.mul(&v7).pow_p58());
        let vxx = v.mul(&x.square());
        if vxx != u {
            if vxx != u.neg() {
                return None;
            }
            x = x.mul(&SQRT_M1);
        }
        let x_zero = x.is_zero().into_bool();
        if x_zero && sign == 1 {
            return None;
        }
        if x.is_negative().into_bool() != (sign == 1) {
            x = x.neg();
        }
        Some(EdwardsPoint {
            x,
            y,
            z: FieldElement::ONE,
            t: x.mul(&y),
        })
    }

    /// Whether this is the neutral element.
    pub fn is_identity(&self) -> Choice {
        // (0 : Z : Z)
        self.x.is_zero() & self.y.ct_eq(&self.z)
    }

    /// Whether `[8]self` is the identity (the point lies in the 8-torsion subgroup).
    pub fn is_small_order(&self) -> Choice {
        self.mul_by_cofactor().is_identity()
    }

    /// Projective equality: `X1·Z2 = X2·Z1` and `Y1·Z2 = Y2·Z1`.
    pub fn ct_eq(&self, other: &EdwardsPoint) -> Choice {
        self.x.mul(&other.z).ct_eq(&other.x.mul(&self.z))
            & self.y.mul(&other.z).ct_eq(&other.y.mul(&self.z))
    }

    /// Whether the extended coordinates satisfy the curve equation and `X·Y = Z·T`
    /// (a consistency check for tests).
    pub fn is_valid(&self) -> bool {
        let (xx, yy, zz) = (self.x.square(), self.y.square(), self.z.square());
        // -X^2 Z^2 + Y^2 Z^2 = Z^4 + d X^2 Y^2  (the curve equation times Z^4)
        let lhs = yy.sub(&xx).mul(&zz);
        let rhs = zz.square().add(&D.mul(&xx).mul(&yy));
        lhs == rhs && self.x.mul(&self.y) == self.z.mul(&self.t) && !self.z.is_zero().into_bool()
    }
}

impl PartialEq for EdwardsPoint {
    fn eq(&self, other: &Self) -> bool {
        self.ct_eq(other).into_bool()
    }
}

impl Eq for EdwardsPoint {}

/// `[P, 3P, 5P, ..., 15P]` for width-5 NAF digits.
fn odd_multiples(p: &EdwardsPoint) -> [NielsPoint; 8] {
    let p2 = p.double().to_niels();
    let mut t = [p.to_niels(); 8];
    let mut m = *p;
    for e in t.iter_mut().skip(1) {
        m = m.add_niels(&p2).to_extended();
        *e = m.to_niels();
    }
    t
}
