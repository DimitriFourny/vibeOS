//! `f32` helpers: `core` has no `floor`/`sin`/... without `std`.

#[inline]
pub(crate) fn floor(x: f32) -> f32 {
    if !(x.abs() < 8_388_608.0) {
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

/// Rounds to the nearest integer pixel.
#[inline]
pub(crate) fn iround(x: f32) -> i32 {
    round(x) as i32
}

/// Sine and cosine (geometry setup only; ~1e-6 accurate).
pub(crate) fn sin_cos(a: f32) -> (f32, f32) {
    use core::f32::consts::{PI, TAU};
    let mut x = a - TAU * floor(a / TAU + 0.5);
    if !x.is_finite() {
        x = 0.0;
    }
    let mut cs = 1.0;
    if x > PI / 2.0 {
        x = PI - x;
        cs = -1.0;
    } else if x < -PI / 2.0 {
        x = -PI - x;
        cs = -1.0;
    }
    let x2 = x * x;
    let s = x * (1.0 - x2 / 6.0 * (1.0 - x2 / 20.0 * (1.0 - x2 / 42.0 * (1.0 - x2 / 72.0 * (1.0 - x2 / 110.0)))));
    let c = 1.0 - x2 / 2.0 * (1.0 - x2 / 12.0 * (1.0 - x2 / 30.0 * (1.0 - x2 / 56.0 * (1.0 - x2 / 90.0))));
    (s, cs * c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trig_and_rounding() {
        for i in -40..40 {
            let a = i as f32 * 0.37;
            let (s, c) = sin_cos(a);
            assert!((s * s + c * c - 1.0).abs() < 1e-4, "{a}");
        }
        let (s, c) = sin_cos(core::f32::consts::FRAC_PI_2);
        assert!((s - 1.0).abs() < 1e-5 && c.abs() < 1e-5);
        assert_eq!(floor(-1.5), -2.0);
        assert_eq!(ceil(1.2), 2.0);
        assert_eq!(iround(2.5), 3);
        assert_eq!(iround(-0.4), 0);
    }
}
