//! Small `f32` helpers: `core` has no `floor`/`sqrt`/... without `std`, so we carry our own.
//!
//! They are exact for the ranges we use (|x| < 2^23 for rounding helpers) and never panic.

/// Largest magnitude above which every `f32` is already an integer.
const INT_THRESHOLD: f32 = 8_388_608.0; // 2^23

#[inline]
pub(crate) fn floor(x: f32) -> f32 {
    // NaN and huge values are returned unchanged (`!(a < b)` is true for NaN).
    if !(x.abs() < INT_THRESHOLD) {
        return x;
    }
    let t = x as i32 as f32;
    if t > x { t - 1.0 } else { t }
}

#[inline]
pub(crate) fn ceil(x: f32) -> f32 {
    -floor(-x)
}

#[inline]
pub(crate) fn round(x: f32) -> f32 {
    floor(x + 0.5)
}

#[inline]
#[allow(clippy::manual_clamp)] // `clamp` would propagate NaN; this maps NaN to 0.
pub(crate) fn clamp01(x: f32) -> f32 {
    // `max`/`min` return the non-NaN operand, so NaN maps to 0.
    x.max(0.0).min(1.0)
}

/// Square root via a bit-level initial guess refined by Newton iterations
/// (relative error well below 1e-6 for normal inputs). Negative/NaN input yields 0.
#[inline]
pub(crate) fn sqrt(x: f32) -> f32 {
    if !(x > 0.0) {
        return 0.0;
    }
    if x == f32::INFINITY {
        return x;
    }
    let mut y = f32::from_bits((x.to_bits() >> 1) + 0x1fbd_1df5);
    y = 0.5 * (y + x / y);
    y = 0.5 * (y + x / y);
    y = 0.5 * (y + x / y);
    y
}

/// Converts `x` to `i32`, saturating; NaN maps to 0. (Rust `as` casts already saturate.)
#[inline]
pub(crate) fn to_i32(x: f32) -> i32 {
    x as i32
}

/// Coverage in `[0, 1]` to an alpha byte.
#[inline]
pub(crate) fn cov_to_u8(c: f32) -> u32 {
    (clamp01(c) * 255.0 + 0.5) as u32
}

/// Sine and cosine for angles in radians (used only for geometry setup, not per pixel).
pub(crate) fn sin_cos(a: f32) -> (f32, f32) {
    const PI: f32 = core::f32::consts::PI;
    const TAU: f32 = core::f32::consts::TAU;
    // Range-reduce to [-PI, PI].
    let mut x = a - TAU * floor(a / TAU + 0.5);
    if !x.is_finite() {
        x = 0.0;
    }
    // Reduce to [-PI/2, PI/2] using sin(PI - x) = sin(x), cos(PI - x) = -cos(x).
    let mut csign = 1.0;
    if x > PI / 2.0 {
        x = PI - x;
        csign = -1.0;
    } else if x < -PI / 2.0 {
        x = -PI - x;
        csign = -1.0;
    }
    let x2 = x * x;
    // Taylor series to x^11 / x^10: error < 1e-7 on [-PI/2, PI/2].
    let s = x
        * (1.0
            - x2 / 6.0
                * (1.0 - x2 / 20.0 * (1.0 - x2 / 42.0 * (1.0 - x2 / 72.0 * (1.0 - x2 / 110.0)))));
    let c = 1.0
        - x2 / 2.0 * (1.0 - x2 / 12.0 * (1.0 - x2 / 30.0 * (1.0 - x2 / 56.0 * (1.0 - x2 / 90.0))));
    (s, c * csign)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding() {
        for &(x, f, c) in &[
            (0.0f32, 0.0f32, 0.0f32),
            (1.5, 1.0, 2.0),
            (-1.5, -2.0, -1.0),
            (-0.25, -1.0, -0.0),
            (3.0, 3.0, 3.0),
            (-3.0, -3.0, -3.0),
            (1e10, 1e10, 1e10),
        ] {
            assert_eq!(floor(x), f, "floor {x}");
            assert_eq!(ceil(x), c, "ceil {x}");
        }
        assert!(floor(f32::NAN).is_nan());
        assert_eq!(round(2.5), 3.0);
        assert_eq!(round(-2.4), -2.0);
    }

    #[test]
    fn sqrt_accuracy() {
        let mut x = 1e-6f32;
        while x < 1e9 {
            let r = sqrt(x);
            let exact = (x as f64).sqrt();
            assert!(((r as f64 - exact) / exact).abs() < 1e-6, "{x}");
            x *= 1.37;
        }
        assert_eq!(sqrt(0.0), 0.0);
        assert_eq!(sqrt(-1.0), 0.0);
        assert_eq!(sqrt(f32::NAN), 0.0);
    }

    #[test]
    fn trig() {
        let mut a = -10.0f32;
        while a < 10.0 {
            let (s, c) = sin_cos(a);
            assert!((s as f64 - (a as f64).sin()).abs() < 1e-5, "sin {a}");
            assert!((c as f64 - (a as f64).cos()).abs() < 1e-5, "cos {a}");
            a += 0.01;
        }
    }
}
