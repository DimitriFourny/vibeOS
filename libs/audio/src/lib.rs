//! # vibe-audio — pure audio core for vibeOS
//!
//! Pure computation (`no_std` + `alloc`, `#![forbid(unsafe_code)]`, zero third-party crates,
//! no syscalls, no global state). Designed for host testing and use in the userspace audio
//! server and `/bin/play`.
//!
//! ## Internal working format
//!
//! All processing (resampling, channel mapping, mixing, volume ramping, synthesis) uses
//! `f32` normalized to `[-1.0, 1.0]` as the internal working format:
//! - Userspace on `aarch64-unknown-none` runs with hard-float/NEON enabled.
//! - `f32` carries 24 bits of significand precision, representing `U8`, `S16LE`, and `S24LE`
//!   losslessly while providing natural floating-point headroom above `±1.0` so intermediate
//!   mixer sums and filter overshoots never wrap before the final soft-clipping stage.
//!
//! ## Modules
//!
//! - [`format`]: [`SampleFormat`], [`StreamFormat`], conversions to/from `f32`, and TPDF dither
//!   ([`DitherRng`]) when narrowing to 16-bit PCM.
//! - [`wav`]: streaming RIFF/WAVE reader ([`WavDecoder`]) and writer ([`WavEncoder`]) supporting
//!   PCM, IEEE float, and `WAVE_FORMAT_EXTENSIBLE`.
//! - [`resample`]: windowed-sinc polyphase rate converter (`8000..=192000` Hz) and channel
//!   mapper (`mono <-> stereo`, up to 8-channel surround downmix to stereo).
//! - [`mix`]: bounded-source stereo [`Mixer`], perceptual [`Volume`] curve (dB steps),
//!   click-free gain ramps, and soft-clipping headroom protection.
//! - [`tone`]: phase-continuous [`ToneGenerator`] and parameterized [`SystemSound`] synthesis.

#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod format;
pub mod mix;
pub mod resample;
pub mod tone;
pub mod wav;

pub use format::{DitherRng, FormatError, SampleFormat, StreamFormat};
pub use mix::{soft_clip, GainRamp, MixError, Mixer, SourceId, Volume, MAX_SOURCES};
pub use resample::{
    downmix_to_stereo, mono_to_stereo, stereo_to_mono, ResampleError, ResampleProgress, Resampler,
    MAX_RESAMPLE_RATE, MIN_RESAMPLE_RATE,
};
pub use tone::{
    synthesize_sound, synthesize_sound_stereo, SoundSynth, SystemSound, ToneError, ToneGenerator,
};
pub use wav::{
    decode_wav, encode_wav, encode_wav_dithered, DecodeProgress, WavDecoder, WavEncoder, WavError,
};

/// Minimal pure-Rust `no_std` floating-point math helpers (zero `std` dependency).
pub(crate) mod math {
    const INT_THRESHOLD_F32: f32 = 8_388_608.0; // 2^23
    const INT_THRESHOLD_F64: f64 = 4_503_599_627_370_496.0; // 2^52

    #[inline]
    pub(crate) fn floor_f32(x: f32) -> f32 {
        if !x.is_finite() || x.abs() >= INT_THRESHOLD_F32 {
            return x;
        }
        let t = x as i32 as f32;
        if t > x { t - 1.0 } else { t }
    }

    #[inline]
    pub(crate) fn round_f32(x: f32) -> f32 {
        if !x.is_finite() || x.abs() >= INT_THRESHOLD_F32 {
            return x;
        }
        // Round half away from zero for deterministic symmetric PCM rounding.
        if x >= 0.0 {
            floor_f32(x + 0.5)
        } else {
            -floor_f32(-x + 0.5)
        }
    }

    #[inline]
    pub(crate) fn floor_f64(x: f64) -> f64 {
        if !x.is_finite() || x.abs() >= INT_THRESHOLD_F64 {
            return x;
        }
        let t = x as i64 as f64;
        if t > x { t - 1.0 } else { t }
    }

    #[inline]
    pub(crate) fn round_f64(x: f64) -> f64 {
        if !x.is_finite() || x.abs() >= INT_THRESHOLD_F64 {
            return x;
        }
        if x >= 0.0 {
            floor_f64(x + 0.5)
        } else {
            -floor_f64(-x + 0.5)
        }
    }

    /// Square root in `f64` via IEEE-754 exponent halving + Newton-Raphson.
    #[inline]
    pub(crate) fn sqrt_f64(x: f64) -> f64 {
        if x.is_nan() || x <= 0.0 {
            return 0.0;
        }
        if x == f64::INFINITY {
            return x;
        }
        let mut y = f64::from_bits((x.to_bits() >> 1) + 0x1ff8_0000_0000_0000);
        for _ in 0..6 {
            y = 0.5 * (y + x / y);
        }
        y
    }

    /// Sine in `f64` for any finite angle in radians.
    pub(crate) fn sin_f64(a: f64) -> f64 {
        const PI: f64 = core::f64::consts::PI;
        const TAU: f64 = core::f64::consts::TAU;
        if !a.is_finite() {
            return 0.0;
        }
        let mut x = a - TAU * floor_f64(a / TAU + 0.5);
        if x > PI * 0.5 {
            x = PI - x;
        } else if x < -PI * 0.5 {
            x = -PI - x;
        }
        let x2 = x * x;
        // 17th-degree odd Taylor polynomial: max error < 1e-13 on [-PI/2, PI/2].
        x * (1.0
            - x2 / 6.0
                * (1.0
                    - x2 / 20.0
                        * (1.0
                            - x2 / 42.0
                                * (1.0
                                    - x2 / 72.0
                                        * (1.0
                                            - x2 / 110.0
                                                * (1.0 - x2 / 156.0 * (1.0 - x2 / 210.0 * (1.0 - x2 / 272.0))))))))
    }

    /// Exponential function `e^x` in `f64`.
    pub(crate) fn exp_f64(x: f64) -> f64 {
        const LN2: f64 = core::f64::consts::LN_2;
        if x.is_nan() {
            return 0.0;
        }
        if x < -745.0 {
            return 0.0;
        }
        if x > 709.0 {
            return f64::INFINITY;
        }
        let k = round_f64(x / LN2) as i64;
        let r = x - (k as f64) * LN2;
        // |r| <= ln(2)/2 ~ 0.3466; 12-term Taylor series achieves full f64 precision.
        let mut term = 1.0;
        let mut sum = 1.0;
        let mut i = 1.0;
        while i <= 14.0 {
            term *= r / i;
            sum += term;
            i += 1.0;
        }
        if k <= -1022 {
            // Subnormal range fallback: split into two multiplications.
            let half = k / 2;
            let s1 = f64::from_bits(((half + 1023) as u64) << 52);
            let s2 = f64::from_bits((((k - half) + 1023) as u64) << 52);
            sum * s1 * s2
        } else {
            let scale = f64::from_bits(((k + 1023) as u64) << 52);
            sum * scale
        }
    }

    #[inline]
    pub(crate) fn exp_f32(x: f32) -> f32 {
        exp_f64(x as f64) as f32
    }

    /// Converts decibels to linear amplitude (`10^(db / 20)`).
    #[inline]
    pub(crate) fn db_to_linear(db: f32) -> f32 {
        // 10^(db/20) = exp(db * ln(10) / 20)
        const LN10_OVER_20: f64 = core::f64::consts::LN_10 / 20.0;
        exp_f64((db as f64) * LN10_OVER_20) as f32
    }

    /// Modified Bessel function of the first kind, order 0 (`I_0(x)`), for Kaiser windows.
    pub(crate) fn bessel_i0(x: f64) -> f64 {
        let half_x = 0.5 * x.abs();
        let mut sum = 1.0;
        let mut term = 1.0;
        let mut k = 1.0;
        for _ in 0..64 {
            let ratio = half_x / k;
            term *= ratio * ratio;
            sum += term;
            if term <= sum * 1e-16 {
                break;
            }
            k += 1.0;
        }
        sum
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn math_accuracy() {
            for i in -500..=500 {
                let a = (i as f64) * 0.031;
                assert!((sin_f64(a) - a.sin()).abs() < 1e-11, "sin({a})");
            }
            for i in -200..=100 {
                let x = (i as f64) * 0.1;
                let got = exp_f64(x);
                let exact = x.exp();
                let rel = (got - exact).abs() / exact.max(1e-300);
                assert!(rel < 1e-12, "exp({x}): got {got}, exact {exact}");
            }
            assert!(sqrt_f64(2.0) - core::f64::consts::SQRT_2 < 1e-14);
            // I0(0) = 1.0; I0(3.0) ~= 4.880792585865024
            assert!((bessel_i0(0.0) - 1.0).abs() < 1e-15);
            assert!((bessel_i0(3.0) - 4.880_792_585_865_024).abs() < 1e-12);
        }
    }
}
