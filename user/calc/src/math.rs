//! Constants and functions beyond the four operations: powers, factorial, logarithms,
//! exponential and trigonometry, in [`Decimal`] arithmetic (see the crate docs for their
//! precision).

use crate::Error;
use crate::decimal::{Decimal, P10, Rest, digits};
use crate::eval::Angle;

/// π to 19 digits.
pub const PI: Decimal = Decimal::from_parts(false, 3_141_592_653_589_793_238, -18);
/// e to 19 digits.
pub const E: Decimal = Decimal::from_parts(false, 2_718_281_828_459_045_235, -18);
const HALF_PI: Decimal = Decimal::from_parts(false, 1_570_796_326_794_896_619, -18);
const PI_180: Decimal = Decimal::from_parts(false, 1_745_329_251_994_329_577, -20);
const LN10: Decimal = Decimal::from_parts(false, 2_302_585_092_994_045_684, -18);
/// ln10 = LN10_HI + LN10_LO (14 + 19 digits).
const LN10_HI: Decimal = Decimal::from_parts(false, 23_025_850_929_940, -13);
const LN10_LO: Decimal = Decimal::from_parts(false, 4_568_401_799_145_468_436, -32);
const LN2: Decimal = Decimal::from_parts(false, 6_931_471_805_599_453_094, -19);

fn int(v: i64) -> Decimal {
    Decimal::from_i64(v)
}

/// Rounds to the nearest integer (half away from zero); `None` beyond ±10^18.
fn round_int(x: Decimal) -> Option<i64> {
    if x.magnitude() > 17 {
        return None;
    }
    let (neg, c, e) = x.parts();
    let c = c as u128;
    let v = if e >= 0 {
        c * P10[e as usize]
    } else if -e > 19 {
        0
    } else {
        let u = P10[-e as usize];
        let (q, r) = (c / u, c % u);
        if 2 * r >= u { q + 1 } else { q }
    };
    let v = v as i64;
    Some(if neg { -v } else { v })
}

/// True when a series term no longer changes the 19-digit sum.
fn negligible(term: Decimal, sum: Decimal) -> bool {
    term.is_zero() || (!sum.is_zero() && term.magnitude() < sum.magnitude() - 21)
}

/// `x^y`.
pub fn pow(x: Decimal, y: Decimal) -> Result<Decimal, Error> {
    if let Some(n) = y.to_i64() {
        // Each squaring doubles the relative error of the base, so long chains (about
        // n × 5·10^-20) would show in the 16th digit: beyond 256 go through exp/ln, whose
        // error does not grow with n — unless the base is a power of ten (exact).
        // That only pays off for bases near 1 (where ln x is small and exact enough).
        let ten_power = x.normalized().parts().1 == 1;
        let near_one = x.abs().try_sub(Decimal::ONE)?.magnitude() < -1;
        if n.unsigned_abs() <= 256 || ten_power || !near_one || x.is_zero() {
            return x.powi(n);
        }
        let v = exp(y.try_mul(ln(x.abs())?)?)?;
        return Ok(if x.is_negative() && n % 2 != 0 {
            v.negate()
        } else {
            v
        });
    }
    if y == Decimal::from_parts(false, 5, -1) {
        return x.sqrt();
    }
    let whole = y.is_integer(); // beyond i64: a multiple of 10, so even
    if x.is_zero() {
        return if y.is_negative() {
            Err(Error::DivisionByZero)
        } else {
            Ok(Decimal::ZERO)
        };
    }
    if x.is_negative() && !whole {
        return Err(Error::Domain("Negative number to a fractional power"));
    }
    exp(y.try_mul(ln(x.abs())?)?)
}

/// `n!` for whole `n` (overflows past 3248).
pub fn factorial(x: Decimal) -> Result<Decimal, Error> {
    let n = match x.to_i64() {
        Some(n) if n >= 0 => n,
        _ if x.is_integer() && !x.is_negative() => return Err(Error::Overflow),
        _ => return Err(Error::Domain("Factorial needs a whole number \u{2265} 0")),
    };
    if n > 3300 {
        return Err(Error::Overflow);
    }
    let mut acc = Decimal::ONE;
    for k in 2..=n {
        acc = acc.try_mul(int(k))?;
    }
    Ok(acc)
}

/// `e^x`.
pub fn exp(x: Decimal) -> Result<Decimal, Error> {
    if x.is_zero() {
        return Ok(Decimal::ONE);
    }
    // e^23100 > 10^10000.
    if x.magnitude() > 5 || x.abs().cmp(&int(23_100)).is_gt() {
        return if x.is_negative() {
            Ok(Decimal::ZERO)
        } else {
            Err(Error::Overflow)
        };
    }
    // x = k·ln10 + r, |r| <= ln10/2: e^x = 10^k · e^r.
    // ln10 split so that k·LN10_HI is exact (k has at most 4 digits): the reduction then
    // loses nothing beyond the rounding of x itself.
    let k = round_int(x.try_div(LN10)?).unwrap_or(0);
    let r = x
        .try_sub(int(k).try_mul(LN10_HI)?)?
        .try_sub(int(k).try_mul(LN10_LO)?)?;
    let (mut sum, mut term) = (Decimal::ONE, Decimal::ONE);
    for n in 1..60 {
        term = term.try_mul(r)?.try_div(int(n))?;
        sum = sum.try_add(term)?;
        if negligible(term, sum) {
            break;
        }
    }
    sum.scale10(k)
        .or_else(|e| if k < 0 { Ok(Decimal::ZERO) } else { Err(e) })
}

/// `2·atanh((m-1)/(m+1)) = ln m`, fast for m near 1.
fn ln_near_one(m: Decimal) -> Result<Decimal, Error> {
    let z = m.try_sub(Decimal::ONE)?.try_div(m.try_add(Decimal::ONE)?)?;
    let z2 = z.try_mul(z)?;
    // Terms first, then summed from the smallest so their roundings stay below z's ulp.
    let mut terms = [Decimal::ZERO; 64];
    let (mut pow, mut n) = (z, 0);
    while n < terms.len() {
        pow = pow.try_mul(z2)?;
        let term = pow.try_div(int(2 * n as i64 + 3))?;
        terms[n] = term;
        n += 1;
        if negligible(term, z) {
            break;
        }
    }
    let mut tail = Decimal::ZERO;
    for t in terms[..n].iter().rev() {
        tail = tail.try_add(*t)?;
    }
    z.try_add(tail)?.try_mul(int(2))
}

/// Natural logarithm.
pub fn ln(x: Decimal) -> Result<Decimal, Error> {
    if x.is_zero() || x.is_negative() {
        return Err(Error::Domain("Logarithm of zero or a negative number"));
    }
    if x == Decimal::ONE {
        return Ok(Decimal::ZERO);
    }
    let half = Decimal::from_parts(false, 5, -1);
    if !x.cmp(&half).is_lt() && !x.cmp(&int(2)).is_gt() {
        return ln_near_one(x);
    }
    // x = m · 2^j · 10^k with m in [0.75, 1.5).
    let k = x.magnitude();
    let mut m = x.scale10(-k)?;
    let mut j = 0;
    let limit = Decimal::from_parts(false, 15, -1);
    while !m.cmp(&limit).is_lt() {
        m = m.try_div(int(2))?;
        j += 1;
    }
    ln_near_one(m)?
        .try_add(int(j).try_mul(LN2)?)?
        .try_add(int(k).try_mul(LN10)?)
}

/// Base-10 logarithm (exact for powers of ten).
pub fn log10(x: Decimal) -> Result<Decimal, Error> {
    if x.is_zero() || x.is_negative() {
        return Err(Error::Domain("Logarithm of zero or a negative number"));
    }
    let (_, c, _) = x.normalized().parts();
    if c == 1 {
        return Ok(int(x.magnitude()));
    }
    ln(x)?.try_div(LN10)
}

/// Taylor series of sine and cosine for |r| <= ~π/4.
fn sin_cos_series(r: Decimal) -> Result<(Decimal, Decimal), Error> {
    if r.is_zero() {
        return Ok((Decimal::ZERO, Decimal::ONE));
    }
    let r2 = r.try_mul(r)?.negate();
    let (mut s, mut ts) = (r, r);
    let (mut c, mut tc) = (Decimal::ONE, Decimal::ONE);
    for k in 1..40i64 {
        ts = ts.try_mul(r2)?.try_div(int((2 * k) * (2 * k + 1)))?;
        tc = tc.try_mul(r2)?.try_div(int((2 * k - 1) * (2 * k)))?;
        s = s.try_add(ts)?;
        c = c.try_add(tc)?;
        if negligible(ts, s) && negligible(tc, c) {
            break;
        }
    }
    Ok((s, c))
}

/// `x mod m` in `[0, m]`, computed exactly (the top end only by rounding of a tiny
/// negative `x`).
fn rem_exact(x: Decimal, m: u64) -> Result<Decimal, Error> {
    let (neg, c, e) = x.parts();
    let (c, m128) = (c as u128, m as u128);
    let (r, scale, modulus) = if e >= 0 {
        let mut p = 1u128;
        for _ in 0..e {
            p = p * 10 % m128;
        }
        (c % m128 * p % m128, 0i64, m128)
    } else if -e as i64 + digits(m128) as i64 <= 38 {
        let modulus = m128 * P10[-e as usize];
        (c % modulus, e as i64, modulus)
    } else {
        // Too small to matter against m.
        return if neg { Ok(int(m as i64)) } else { Ok(x) };
    };
    let r = if neg && r != 0 { modulus - r } else { r };
    Decimal::round(false, r, scale, Rest::Zero)
}

/// Sine and cosine of `x` in the given unit, with exact values at multiples of 30° and 45°.
fn sin_cos(x: Decimal, angle: Angle) -> Result<(Decimal, Decimal), Error> {
    if x.magnitude() > 9 {
        return Err(Error::Domain("Angle too large"));
    }
    let (q, s, c) = match angle {
        Angle::Degrees => {
            let r = rem_exact(x, 360)?;
            let q = (0..4)
                .rev()
                .find(|&q| !r.cmp(&int(90 * q)).is_lt())
                .unwrap_or(0);
            let a = r.try_sub(int(90 * q))?;
            let half = Decimal::from_parts(false, 5, -1);
            let (s, c) = if a.is_zero() {
                (Decimal::ZERO, Decimal::ONE)
            } else if a == int(30) {
                (half, sin_cos_series(int(60).try_mul(PI_180)?)?.0)
            } else if a == int(60) {
                (sin_cos_series(int(60).try_mul(PI_180)?)?.0, half)
            } else if a == int(45) {
                let v = half.sqrt()?;
                (v, v)
            } else if a.cmp(&int(45)).is_lt() {
                sin_cos_series(a.try_mul(PI_180)?)?
            } else {
                let (s, c) = sin_cos_series(int(90).try_sub(a)?.try_mul(PI_180)?)?;
                (c, s)
            };
            (q % 4, s, c)
        }
        Angle::Radians => {
            let n = round_int(x.try_div(HALF_PI)?).unwrap_or(0);
            let mut r = x.try_sub(int(n).try_mul(HALF_PI)?)?;
            // Below the rounding noise of n·π/2: the argument was a multiple of π/2.
            if n != 0 && r.magnitude() < x.magnitude() - 17 {
                r = Decimal::ZERO;
            }
            let (s, c) = sin_cos_series(r)?;
            (n.rem_euclid(4), s, c)
        }
    };
    Ok(match q {
        0 => (s, c),
        1 => (c, s.negate()),
        2 => (s.negate(), c.negate()),
        _ => (c.negate(), s),
    })
}

/// Sine.
pub fn sin(x: Decimal, angle: Angle) -> Result<Decimal, Error> {
    sin_cos(x, angle).map(|v| v.0)
}

/// Cosine.
pub fn cos(x: Decimal, angle: Angle) -> Result<Decimal, Error> {
    sin_cos(x, angle).map(|v| v.1)
}

/// Tangent; an error where the cosine is exactly 0.
pub fn tan(x: Decimal, angle: Angle) -> Result<Decimal, Error> {
    let (s, c) = sin_cos(x, angle)?;
    if c.is_zero() {
        return Err(Error::Domain("Tangent is undefined here"));
    }
    s.try_div(c)
}
