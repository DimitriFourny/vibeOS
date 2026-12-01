//! [`Decimal`]: a base-10 floating-point number with 19 significant digits.
//!
//! A value is `(-1)^neg × coef × 10^exp` with `coef < 10^19` (a `u64`). Every operation
//! computes the exact result in 128-bit integers (or enough of it to know how to round) and
//! rounds it once to 19 significant digits, **half to even**. Decimal fractions such as `0.1`
//! are exact, so `0.1 + 0.2` is exactly `0.3`. Results whose magnitude reaches `10^10000` are
//! an [`Error::Overflow`]; results below `10^-9999` become zero.

use alloc::string::String;
use core::cmp::Ordering;

use crate::Error;

/// Significant digits kept by every operation.
pub const PRECISION: u32 = 19;
/// Largest decimal exponent of a value (`9.99…e9999`).
pub const MAX_EXP: i64 = 9999;
/// Smallest decimal exponent of a non-zero value; smaller results flush to zero.
pub const MIN_EXP: i64 = -9999;

const fn pow10_table() -> [u128; 39] {
    let mut t = [1u128; 39];
    let mut i = 1;
    while i < 39 {
        t[i] = t[i - 1] * 10;
        i += 1;
    }
    t
}

/// `10^0 ..= 10^38` (all that fits in a `u128`).
pub(crate) const P10: [u128; 39] = pow10_table();

/// Number of decimal digits of `x` (0 for 0).
pub(crate) fn digits(x: u128) -> u32 {
    P10.iter().position(|&p| x < p).unwrap_or(39) as u32
}

/// What was discarded below the last kept digit, relative to half a unit of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rest {
    Zero,
    Below,
    Half,
    Above,
}

impl Rest {
    /// Classifies a remainder `r` of a division by `unit`, given what was discarded before.
    fn of(r: u128, unit: u128, before: Rest) -> Rest {
        // `unit` is a power of ten >= 10 here, or a divisor when 2r is compared directly.
        match (2 * r).cmp(&unit) {
            Ordering::Less if r == 0 && before == Rest::Zero => Rest::Zero,
            Ordering::Less => Rest::Below,
            Ordering::Equal if before == Rest::Zero => Rest::Half,
            Ordering::Equal | Ordering::Greater => Rest::Above,
        }
    }
}

/// A decimal floating-point number (see the module docs). `Copy`, 16 bytes.
#[derive(Clone, Copy, Debug)]
pub struct Decimal {
    neg: bool,
    coef: u64,
    exp: i32,
}

impl Decimal {
    /// 0.
    pub const ZERO: Decimal = Decimal {
        neg: false,
        coef: 0,
        exp: 0,
    };
    /// 1.
    pub const ONE: Decimal = Decimal {
        neg: false,
        coef: 1,
        exp: 0,
    };

    /// `coef × 10^exp` from parts that are known to be in range (constants).
    pub const fn from_parts(neg: bool, coef: u64, exp: i32) -> Decimal {
        Decimal { neg, coef, exp }
    }

    /// An integer.
    pub fn from_i64(v: i64) -> Decimal {
        // 19 digits always fit (|i64| < 10^19).
        Decimal {
            neg: v < 0,
            coef: v.unsigned_abs(),
            exp: 0,
        }
    }

    /// Rounds an exact value `coef × 10^exp` (plus the discarded `rest`) to [`PRECISION`]
    /// digits, half to even, and checks the range.
    pub(crate) fn round(
        neg: bool,
        mut c: u128,
        mut e: i64,
        mut rest: Rest,
    ) -> Result<Decimal, Error> {
        let n = digits(c);
        if n > PRECISION {
            let k = (n - PRECISION) as usize;
            let unit = P10[k];
            rest = Rest::of(c % unit, unit, rest);
            c /= unit;
            e += k as i64;
        }
        match rest {
            Rest::Above => c += 1,
            Rest::Half if c & 1 == 1 => c += 1,
            _ => {}
        }
        if c == P10[PRECISION as usize] {
            c = P10[PRECISION as usize - 1];
            e += 1;
        }
        if c == 0 {
            return Ok(Decimal::ZERO);
        }
        let adj = e + digits(c) as i64 - 1;
        if adj > MAX_EXP {
            return Err(Error::Overflow);
        }
        if adj < MIN_EXP {
            return Ok(Decimal::ZERO);
        }
        Ok(Decimal {
            neg,
            coef: c as u64,
            exp: e as i32,
        })
    }

    /// `(negative, coefficient, exponent)`.
    pub(crate) fn parts(&self) -> (bool, u64, i32) {
        (self.neg, self.coef, self.exp)
    }

    /// `self × 10^k` (exact unless it leaves the range).
    pub(crate) fn scale10(self, k: i64) -> Result<Decimal, Error> {
        if self.coef == 0 {
            return Ok(self);
        }
        Decimal::round(self.neg, self.coef as u128, self.exp as i64 + k, Rest::Zero)
    }

    /// True for 0.
    pub fn is_zero(&self) -> bool {
        self.coef == 0
    }

    /// True for values below zero.
    pub fn is_negative(&self) -> bool {
        self.neg && self.coef != 0
    }

    /// The decimal exponent of the leading digit (`123.4` → 2, `0.05` → -2; 0 → 0).
    pub fn magnitude(&self) -> i64 {
        if self.coef == 0 {
            0
        } else {
            self.exp as i64 + digits(self.coef as u128) as i64 - 1
        }
    }

    /// The same value with trailing zeros of the coefficient removed (`1.50` → `1.5`).
    pub fn normalized(self) -> Decimal {
        if self.coef == 0 {
            return Decimal::ZERO;
        }
        let mut d = self;
        while d.coef.is_multiple_of(10) {
            d.coef /= 10;
            d.exp += 1;
        }
        d
    }

    /// `-self`.
    pub fn negate(self) -> Decimal {
        if self.coef == 0 {
            Decimal::ZERO
        } else {
            Decimal {
                neg: !self.neg,
                ..self
            }
        }
    }

    /// `|self|`.
    pub fn abs(self) -> Decimal {
        Decimal { neg: false, ..self }
    }

    /// True if the value has no fractional part.
    pub fn is_integer(&self) -> bool {
        let d = self.normalized();
        d.exp >= 0
    }

    /// The value as an integer, if it is one and fits in an `i64`.
    pub fn to_i64(&self) -> Option<i64> {
        let d = self.normalized();
        if d.exp < 0 || d.exp > 18 {
            return if d.coef == 0 { Some(0) } else { None };
        }
        let v = (d.coef as u128).checked_mul(P10[d.exp as usize])?;
        let v = i64::try_from(v).ok()?;
        Some(if d.neg { -v } else { v })
    }

    /// `self + b`.
    pub fn try_add(self, b: Decimal) -> Result<Decimal, Error> {
        if b.coef == 0 {
            return Ok(self);
        }
        if self.coef == 0 {
            return Ok(b);
        }
        let (a, b) = if self.exp >= b.exp {
            (self, b)
        } else {
            (b, self)
        };
        let (mut ca, mut ea) = (a.coef as u128, a.exp as i64);
        let eb = b.exp as i64;
        if ea - eb > PRECISION as i64 {
            // Bring `a` to 19 digits; if `b` is still more than 19 places below, it is less
            // than a tenth of `a`'s last unit and cannot change the rounded sum.
            let s = (PRECISION - digits(ca)) as i64;
            ca *= P10[s as usize];
            ea -= s;
            if ea - eb > PRECISION as i64 {
                return Ok(a);
            }
        }
        let big = ca * P10[(ea - eb) as usize]; // < 10^38
        let small = b.coef as u128;
        let (neg, c) = if a.neg == b.neg {
            (a.neg, big + small)
        } else if big >= small {
            (a.neg, big - small)
        } else {
            (b.neg, small - big)
        };
        if c == 0 {
            return Ok(Decimal::ZERO);
        }
        Decimal::round(neg, c, eb, Rest::Zero)
    }

    /// `self - b`.
    pub fn try_sub(self, b: Decimal) -> Result<Decimal, Error> {
        self.try_add(b.negate())
    }

    /// `self × b`.
    pub fn try_mul(self, b: Decimal) -> Result<Decimal, Error> {
        if self.coef == 0 || b.coef == 0 {
            return Ok(Decimal::ZERO);
        }
        let c = self.coef as u128 * b.coef as u128;
        Decimal::round(
            self.neg != b.neg,
            c,
            self.exp as i64 + b.exp as i64,
            Rest::Zero,
        )
    }

    /// `self ÷ b`; [`Error::DivisionByZero`] if `b` is 0.
    pub fn try_div(self, b: Decimal) -> Result<Decimal, Error> {
        if b.coef == 0 {
            return Err(Error::DivisionByZero);
        }
        if self.coef == 0 {
            return Ok(Decimal::ZERO);
        }
        // Scale the dividend to 38 digits: the quotient then has at least 19.
        let ca = self.coef as u128;
        let k = 38 - digits(ca);
        let num = ca * P10[k as usize];
        let cb = b.coef as u128;
        let (q, r) = (num / cb, num % cb);
        let rest = Rest::of(r, cb, Rest::Zero);
        let e = self.exp as i64 - k as i64 - b.exp as i64;
        Decimal::round(self.neg != b.neg, q, e, rest)
    }

    /// `√self`, correctly rounded; [`Error::Domain`] for negative values.
    pub fn sqrt(self) -> Result<Decimal, Error> {
        if self.is_negative() {
            return Err(Error::Domain("Square root of a negative number"));
        }
        if self.coef == 0 {
            return Ok(Decimal::ZERO);
        }
        let (mut c, mut e) = (self.coef as u128, self.exp as i64);
        if e % 2 != 0 {
            c *= 10;
            e -= 1;
        }
        // Widen to 37–38 digits (an even shift) so the root has 19.
        let m = (38 - digits(c)) / 2;
        c *= P10[2 * m as usize];
        e -= 2 * m as i64;
        let s = isqrt(c);
        let d = c - s * s; // 0 ..= 2s
        // The exact root lies in [s, s+1): above s + 1/2 iff c > s² + s + 1/4, i.e. d > s.
        let rest = if d == 0 {
            Rest::Zero
        } else if d <= s {
            Rest::Below
        } else {
            Rest::Above
        };
        Decimal::round(false, s, e / 2, rest)
    }

    /// `self^n` for an integer `n` (square-and-multiply; each step rounds to 19 digits).
    pub fn powi(self, n: i64) -> Result<Decimal, Error> {
        if n == 0 {
            return Ok(Decimal::ONE);
        }
        if self.coef == 0 {
            return if n < 0 {
                Err(Error::DivisionByZero)
            } else {
                Ok(Decimal::ZERO)
            };
        }
        let mut base = self;
        let mut k = n.unsigned_abs();
        let mut acc = Decimal::ONE;
        // A negative power of a big number underflows instead of overflowing on the way.
        let r = loop {
            if k & 1 == 1 {
                acc = match acc.try_mul(base) {
                    Ok(v) => v,
                    Err(e) => break Err(e),
                };
            }
            k >>= 1;
            if k == 0 {
                break Ok(acc);
            }
            base = match base.try_mul(base) {
                Ok(v) => v,
                Err(e) => break Err(e),
            };
        };
        match (r, n < 0) {
            (Ok(v), false) => Ok(v),
            (Ok(v), true) => Decimal::ONE.try_div(v),
            (Err(Error::Overflow), true) => Ok(Decimal::ZERO),
            (Err(e), _) => Err(e),
        }
    }

    fn compare(&self, b: &Decimal) -> Ordering {
        match (self.is_negative(), b.is_negative()) {
            (true, false) => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            _ => {}
        }
        let m = self.abs().cmp_magnitude(&b.abs());
        if self.is_negative() { m.reverse() } else { m }
    }

    fn cmp_magnitude(&self, b: &Decimal) -> Ordering {
        match (self.coef == 0, b.coef == 0) {
            (true, true) => return Ordering::Equal,
            (true, false) => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            _ => {}
        }
        let (ma, mb) = (self.magnitude(), b.magnitude());
        if ma != mb {
            return ma.cmp(&mb);
        }
        // Same leading position: compare the coefficients aligned to 19 digits.
        let wa = self.coef as u128 * P10[(PRECISION - digits(self.coef as u128)) as usize];
        let wb = b.coef as u128 * P10[(PRECISION - digits(b.coef as u128)) as usize];
        wa.cmp(&wb)
    }

    /// Parses an unsigned decimal literal at the start of `s`: `123`, `0.5`, `.5`, `5.`,
    /// `1.5e-3` / `2E+10`. Returns the value and the number of chars used, or `None` if `s`
    /// does not start with a digit or `.digit`. More than 19 significant digits are rounded.
    pub fn parse_prefix(s: &[char]) -> Option<(Result<Decimal, Error>, usize)> {
        let mut i = 0;
        let (mut c, mut nd, mut e): (u128, u32, i64) = (0, 0, 0);
        let (mut first_extra, mut sticky) = (None::<u32>, false);
        let mut any = false;
        let mut frac = false;
        while i < s.len() {
            let ch = s[i];
            if ch == '.' && !frac {
                frac = true;
                i += 1;
                continue;
            }
            let Some(d) = ch.to_digit(10) else { break };
            any = true;
            i += 1;
            if c == 0 && d == 0 {
                if frac {
                    e -= 1;
                }
                continue;
            }
            if nd < PRECISION {
                c = c * 10 + d as u128;
                nd += 1;
                if frac {
                    e -= 1;
                }
            } else {
                match first_extra {
                    None => first_extra = Some(d),
                    Some(_) => sticky |= d != 0,
                }
                if !frac {
                    e += 1;
                }
            }
        }
        if !any {
            return None;
        }
        // Exponent: e/E, optional sign, at least one digit.
        if i < s.len() && (s[i] == 'e' || s[i] == 'E') {
            let mut j = i + 1;
            let mut eneg = false;
            if j < s.len() && matches!(s[j], '+' | '-' | '\u{2212}') {
                eneg = s[j] != '+';
                j += 1;
            }
            if j < s.len() && s[j].is_ascii_digit() {
                let mut x: i64 = 0;
                while j < s.len() && s[j].is_ascii_digit() {
                    x = (x * 10 + s[j].to_digit(10).unwrap_or(0) as i64).min(1_000_000_000);
                    j += 1;
                }
                e += if eneg { -x } else { x };
                i = j;
            }
        }
        let rest = match first_extra {
            None => Rest::Zero,
            Some(0) if !sticky => Rest::Zero,
            Some(d) if d < 5 => Rest::Below,
            Some(5) if !sticky => Rest::Half,
            Some(_) => Rest::Above,
        };
        if c == 0 {
            return Some((Ok(Decimal::ZERO), i));
        }
        Some((Decimal::round(false, c, e, rest), i))
    }

    /// Parses a whole string as a (possibly signed) literal; surrounding spaces allowed.
    pub fn parse(s: &str) -> Result<Decimal, Error> {
        let chars: alloc::vec::Vec<char> = s.trim().chars().collect();
        let (neg, body) = match chars.first() {
            Some('-' | '\u{2212}') => (true, &chars[1..]),
            Some('+') => (false, &chars[1..]),
            _ => (false, &chars[..]),
        };
        match Decimal::parse_prefix(body) {
            Some((v, n)) if n == body.len() => v.map(|v| if neg { v.negate() } else { v }),
            _ => Err(Error::Syntax(crate::Syntax::BadNumber)),
        }
    }

    /// Text for display and copying: at most `sig` significant digits (rounded half away
    /// from zero), no trailing zeros, plain notation for magnitudes `1e-7 < |x| < 10^sig`,
    /// scientific otherwise (`1.5E+20`, `-2E-9`). ASCII `-` for negatives.
    pub fn to_text(&self, sig: u32) -> String {
        let sig = sig.clamp(1, PRECISION);
        if self.coef == 0 {
            return String::from("0");
        }
        let (mut c, mut e) = (self.coef as u128, self.exp as i64);
        let n = digits(c);
        if n > sig {
            let k = (n - sig) as usize;
            let (q, r) = (c / P10[k], c % P10[k]);
            c = if 2 * r >= P10[k] { q + 1 } else { q };
            e += k as i64;
            if c == P10[sig as usize] {
                c /= 10;
                e += 1;
            }
        }
        while c.is_multiple_of(10) {
            c /= 10;
            e += 1;
        }
        let mut ds = [0u8; 40];
        let n = digits(c) as usize;
        let mut x = c;
        for k in (0..n).rev() {
            ds[k] = b'0' + (x % 10) as u8;
            x /= 10;
        }
        let ds = &ds[..n];
        let adj = e + n as i64 - 1;
        let mut out = String::new();
        if self.neg {
            out.push('-');
        }
        let push = |out: &mut String, b: &[u8]| b.iter().for_each(|&d| out.push(d as char));
        if adj >= sig as i64 || adj < -7 {
            push(&mut out, &ds[..1]);
            if n > 1 {
                out.push('.');
                push(&mut out, &ds[1..]);
            }
            out.push('E');
            out.push(if adj < 0 { '-' } else { '+' });
            out.push_str(&alloc::format!("{}", adj.unsigned_abs()));
        } else if e >= 0 {
            push(&mut out, ds);
            (0..e).for_each(|_| out.push('0'));
        } else if adj >= 0 {
            let int = (adj + 1) as usize;
            push(&mut out, &ds[..int]);
            out.push('.');
            push(&mut out, &ds[int..]);
        } else {
            out.push_str("0.");
            (0..(-adj - 1)).for_each(|_| out.push('0'));
            push(&mut out, ds);
        }
        out
    }
}

/// Numeric equality (`1.50 == 1.5`).
impl PartialEq for Decimal {
    fn eq(&self, b: &Decimal) -> bool {
        self.compare(b) == Ordering::Equal
    }
}

impl Eq for Decimal {}

/// Numeric order.
impl Ord for Decimal {
    fn cmp(&self, b: &Decimal) -> Ordering {
        self.compare(b)
    }
}

impl PartialOrd for Decimal {
    fn partial_cmp(&self, b: &Decimal) -> Option<Ordering> {
        Some(self.cmp(b))
    }
}

/// Integer square root (largest `s` with `s² <= n`).
fn isqrt(n: u128) -> u128 {
    if n < 2 {
        return n;
    }
    // Newton from an over-estimate converges monotonically down to the floor.
    let bits = 128 - n.leading_zeros();
    let mut x = 1u128 << bits.div_ceil(2);
    loop {
        let y = (x + n / x) / 2;
        if y >= x {
            return x;
        }
        x = y;
    }
}
