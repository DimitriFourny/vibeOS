//! Windowed-sinc polyphase sample-rate converter and channel mapper.
//!
//! Supports arbitrary rate conversion in `8000..=192000` Hz, keeping exact rational phase and
//! filter history across calls so chunked streaming yields bit-for-bit identical output to a
//! single-call conversion. Also provides `mono <-> stereo` and up-to-8-channel surround downmix.

use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use crate::format::MAX_CHANNELS;
use crate::math::{bessel_i0, sin_f64, sqrt_f64};

/// Minimum sample rate supported by [`Resampler`] in Hz.
pub const MIN_RESAMPLE_RATE: u32 = 8_000;

/// Maximum sample rate supported by [`Resampler`] in Hz.
pub const MAX_RESAMPLE_RATE: u32 = 192_000;

const BASE_TAPS: usize = 64;
const MAX_TAPS: usize = 256;
const MAX_EXACT_PHASES: usize = 512;
const INTERP_PHASES: usize = 256;
const KAISER_BETA: f64 = 8.5;

/// Errors returned by resampler and channel-mapping operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResampleError {
    /// Sample rate is outside `8000..=192000`.
    UnsupportedRate(u32),
    /// Channel count is outside `1..=8`.
    InvalidChannels(u8),
    /// Input or output slice length is not a multiple of the channel count, or output too small.
    InvalidLength,
}

impl fmt::Display for ResampleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResampleError::UnsupportedRate(r) => write!(f, "unsupported sample rate: {r}"),
            ResampleError::InvalidChannels(c) => write!(f, "invalid channel count: {c}"),
            ResampleError::InvalidLength => f.write_str("invalid or unaligned buffer length"),
        }
    }
}

/// Progress reported by [`Resampler::process`] and [`Resampler::flush`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResampleProgress {
    /// Interleaved `f32` samples consumed from `input` (always a multiple of `channels`).
    pub consumed: usize,
    /// Interleaved `f32` samples written to `output` (always a multiple of `channels`).
    pub produced: usize,
}

#[inline]
fn gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

fn build_phase_table(
    taps: usize,
    num_phases: usize,
    fc: f64,
    include_guard_phase: bool,
) -> Vec<f32> {
    let half = (taps / 2) as f64;
    let total_phases = if include_guard_phase {
        num_phases + 1
    } else {
        num_phases
    };
    let inv_i0_beta = 1.0 / bessel_i0(KAISER_BETA);
    let mut table = vec![0.0f32; total_phases * taps];

    for p in 0..total_phases {
        let frac = (p as f64) / (num_phases as f64);
        let row = &mut table[p * taps..(p + 1) * taps];
        let mut sum = 0.0f64;

        for (k, slot) in row.iter_mut().enumerate() {
            let dt = (half - 1.0) - (k as f64) + frac;
            let sinc = if dt.abs() < 1e-12 {
                2.0 * fc
            } else {
                let arg = 2.0 * core::f64::consts::PI * fc * dt;
                sin_f64(arg) / (core::f64::consts::PI * dt)
            };
            let u = dt / half;
            let win = if u.abs() >= 1.0 {
                0.0
            } else {
                bessel_i0(KAISER_BETA * sqrt_f64(1.0 - u * u)) * inv_i0_beta
            };
            let w = sinc * win;
            *slot = w as f32;
            sum += w;
        }

        if sum != 0.0 {
            let inv_sum = 1.0 / sum;
            for slot in row.iter_mut() {
                *slot = ((*slot as f64) * inv_sum) as f32;
            }
        }
    }

    table
}

/// Stateful windowed-sinc polyphase sample-rate converter.
///
/// Works identically whether an entire buffer is processed in one call or split across
/// arbitrary frame chunks (bit-for-bit deterministic).
#[derive(Clone, Debug)]
pub struct Resampler {
    src_rate: u32,
    dst_rate: u32,
    channels: u8,
    identity: bool,
    taps: usize,
    half: usize,
    exact_phases: Option<u32>,
    phase_table: Vec<f32>,
    // Double-mirrored ring buffer of `2 * taps * channels` floats for contiguous tap slices.
    ring: Vec<f32>,
    head: usize,
    primed: usize,
    need_input: u64,
    phase_num: u64,
    frames_fed: u64,
    flush_remaining: usize,
    flushing: bool,
}

impl Resampler {
    /// Creates a new resampler converting `src_rate` Hz -> `dst_rate` Hz for `channels` (`1..=8`).
    pub fn new(src_rate: u32, dst_rate: u32, channels: u8) -> Result<Self, ResampleError> {
        if !(MIN_RESAMPLE_RATE..=MAX_RESAMPLE_RATE).contains(&src_rate) {
            return Err(ResampleError::UnsupportedRate(src_rate));
        }
        if !(MIN_RESAMPLE_RATE..=MAX_RESAMPLE_RATE).contains(&dst_rate) {
            return Err(ResampleError::UnsupportedRate(dst_rate));
        }
        if channels == 0 || channels > MAX_CHANNELS {
            return Err(ResampleError::InvalidChannels(channels));
        }

        if src_rate == dst_rate {
            return Ok(Self {
                src_rate,
                dst_rate,
                channels,
                identity: true,
                taps: 0,
                half: 0,
                exact_phases: None,
                phase_table: Vec::new(),
                ring: Vec::new(),
                head: 0,
                primed: 0,
                need_input: 0,
                phase_num: 0,
                frames_fed: 0,
                flush_remaining: 0,
                flushing: false,
            });
        }

        let mut taps = if dst_rate >= src_rate {
            BASE_TAPS
        } else {
            let scaled = (BASE_TAPS as u64 * src_rate as u64).div_ceil(dst_rate as u64) as usize;
            let even = (scaled + 1) & !1;
            even.clamp(BASE_TAPS, MAX_TAPS)
        };
        if !taps.is_multiple_of(2) {
            taps += 1;
        }
        let half = taps / 2;

        let fc = if dst_rate >= src_rate {
            0.455
        } else {
            0.455 * (dst_rate as f64) / (src_rate as f64)
        };

        let g = gcd_u32(src_rate, dst_rate);
        let reduced_dst = dst_rate / g;
        let (exact_phases, phase_table) = if (reduced_dst as usize) <= MAX_EXACT_PHASES {
            (
                Some(reduced_dst),
                build_phase_table(taps, reduced_dst as usize, fc, false),
            )
        } else {
            (None, build_phase_table(taps, INTERP_PHASES, fc, true))
        };

        let ch = channels as usize;
        let mut r = Self {
            src_rate,
            dst_rate,
            channels,
            identity: false,
            taps,
            half,
            exact_phases,
            phase_table,
            ring: vec![0.0f32; 2 * taps * ch],
            head: 0,
            primed: 0,
            need_input: 0,
            phase_num: 0,
            frames_fed: 0,
            flush_remaining: 0,
            flushing: false,
        };
        r.reset();
        Ok(r)
    }

    /// Resets the resampler state to the beginning of a stream without reallocating tables.
    pub fn reset(&mut self) {
        self.head = 0;
        self.phase_num = 0;
        self.need_input = 0;
        self.frames_fed = 0;
        self.flush_remaining = 0;
        self.flushing = false;
        if !self.identity {
            self.ring.fill(0.0);
            // Pre-fill `half - 1` leading zeros so the first output frame centers on input frame 0
            // once `half + 1` input frames have arrived.
            let leading = self.half - 1;
            self.head = leading;
            self.primed = leading;
        } else {
            self.primed = 0;
        }
    }

    /// Returns the input sample rate in Hz.
    #[inline]
    pub fn src_rate(&self) -> u32 {
        self.src_rate
    }

    /// Returns the output sample rate in Hz.
    #[inline]
    pub fn dst_rate(&self) -> u32 {
        self.dst_rate
    }

    /// Returns the channel count (`1..=8`).
    #[inline]
    pub fn channels(&self) -> u8 {
        self.channels
    }

    /// Upper bound on output samples produced for `in_samples` interleaved samples.
    pub fn max_output_len(&self, in_samples: usize) -> usize {
        let ch = self.channels as usize;
        let in_frames = in_samples / ch;
        let out_frames = ((in_frames as u64 * self.dst_rate as u64).div_ceil(self.src_rate as u64)
            + self.taps as u64
            + 4) as usize;
        out_frames * ch
    }

    #[inline]
    fn push_frame(&mut self, frame: &[f32]) {
        let ch = self.channels as usize;
        let p0 = self.head * ch;
        let p1 = (self.head + self.taps) * ch;
        self.ring[p0..p0 + ch].copy_from_slice(frame);
        self.ring[p1..p1 + ch].copy_from_slice(frame);
        self.head += 1;
        if self.head == self.taps {
            self.head = 0;
        }
        if self.primed < self.taps {
            self.primed += 1;
        } else if self.need_input > 0 {
            self.need_input -= 1;
        }
    }

    #[inline]
    fn eval_frame(&self, out_frame: &mut [f32]) {
        let ch = self.channels as usize;
        let win = &self.ring[self.head * ch..(self.head + self.taps) * ch];

        if let Some(n_phases) = self.exact_phases {
            let p_idx = ((self.phase_num * n_phases as u64) / (self.dst_rate as u64)) as usize;
            let coeffs = &self.phase_table[p_idx * self.taps..(p_idx + 1) * self.taps];
            convolve(win, coeffs, ch, out_frame);
        } else {
            let scaled = (self.phase_num as f64 * INTERP_PHASES as f64) / (self.dst_rate as f64);
            let p_idx = (scaled as usize).min(INTERP_PHASES - 1);
            let alpha = (scaled - (p_idx as f64)) as f32;
            let c0 = &self.phase_table[p_idx * self.taps..(p_idx + 1) * self.taps];
            let c1 = &self.phase_table[(p_idx + 1) * self.taps..(p_idx + 2) * self.taps];
            convolve_interp(win, c0, c1, alpha, ch, out_frame);
        }
    }

    #[inline]
    fn step_phase(&mut self) {
        self.phase_num += self.src_rate as u64;
        if self.phase_num >= self.dst_rate as u64 {
            let adv = self.phase_num / (self.dst_rate as u64);
            self.phase_num %= self.dst_rate as u64;
            self.need_input += adv;
        }
    }

    /// Processes interleaved `input` frames into `output`.
    ///
    /// Both slices must be multiples of `channels`. Returns how many samples were consumed
    /// and produced.
    pub fn process(
        &mut self,
        input: &[f32],
        output: &mut [f32],
    ) -> Result<ResampleProgress, ResampleError> {
        let ch = self.channels as usize;
        if !input.len().is_multiple_of(ch) || !output.len().is_multiple_of(ch) {
            return Err(ResampleError::InvalidLength);
        }

        if self.identity {
            let n = input.len().min(output.len());
            output[..n].copy_from_slice(&input[..n]);
            self.frames_fed += (n / ch) as u64;
            return Ok(ResampleProgress {
                consumed: n,
                produced: n,
            });
        }

        let mut in_pos = 0usize;
        let mut out_pos = 0usize;

        loop {
            while self.primed == self.taps && self.need_input == 0 {
                if out_pos + ch > output.len() {
                    return Ok(ResampleProgress {
                        consumed: in_pos,
                        produced: out_pos,
                    });
                }
                self.eval_frame(&mut output[out_pos..out_pos + ch]);
                out_pos += ch;
                self.step_phase();
            }

            if in_pos + ch > input.len() {
                break;
            }
            self.push_frame(&input[in_pos..in_pos + ch]);
            in_pos += ch;
            self.frames_fed += 1;
        }

        Ok(ResampleProgress {
            consumed: in_pos,
            produced: out_pos,
        })
    }

    /// Flushes remaining tail frames at end-of-stream by feeding zero padding into the filter.
    ///
    /// Call repeatedly until `produced == 0` (when `output` is non-empty).
    pub fn flush(&mut self, output: &mut [f32]) -> Result<ResampleProgress, ResampleError> {
        let ch = self.channels as usize;
        if !output.len().is_multiple_of(ch) {
            return Err(ResampleError::InvalidLength);
        }
        if self.identity || self.frames_fed == 0 {
            return Ok(ResampleProgress {
                consumed: 0,
                produced: 0,
            });
        }
        if !self.flushing {
            self.flushing = true;
            self.flush_remaining = self.half;
        }

        let zeros = [0.0f32; MAX_CHANNELS as usize];
        let mut out_pos = 0usize;
        loop {
            while self.primed == self.taps && self.need_input == 0 {
                if out_pos + ch > output.len() {
                    return Ok(ResampleProgress {
                        consumed: 0,
                        produced: out_pos,
                    });
                }
                self.eval_frame(&mut output[out_pos..out_pos + ch]);
                out_pos += ch;
                self.step_phase();
            }
            if self.flush_remaining == 0 {
                break;
            }
            self.push_frame(&zeros[..ch]);
            self.flush_remaining -= 1;
        }

        Ok(ResampleProgress {
            consumed: 0,
            produced: out_pos,
        })
    }

    /// Convenience helper: resamples an entire interleaved slice (including tail flush).
    pub fn process_all(&mut self, input: &[f32]) -> Result<Vec<f32>, ResampleError> {
        let ch = self.channels as usize;
        if !input.len().is_multiple_of(ch) {
            return Err(ResampleError::InvalidLength);
        }
        let mut out = vec![0.0f32; self.max_output_len(input.len())];
        let mut out_pos = 0usize;
        let mut in_pos = 0usize;
        while in_pos < input.len() {
            let p = self.process(&input[in_pos..], &mut out[out_pos..])?;
            in_pos += p.consumed;
            out_pos += p.produced;
            if p.consumed == 0 && p.produced == 0 {
                out.resize(out.len() + 1024 * ch, 0.0);
            }
        }
        loop {
            if out_pos == out.len() {
                out.resize(out.len() + 1024 * ch, 0.0);
            }
            let p = self.flush(&mut out[out_pos..])?;
            out_pos += p.produced;
            if p.produced == 0 {
                break;
            }
        }
        out.truncate(out_pos);
        Ok(out)
    }
}

#[inline]
fn convolve(win: &[f32], coeffs: &[f32], ch: usize, out_frame: &mut [f32]) {
    if ch == 1 {
        let mut acc = 0.0f32;
        for (&s, &c) in win.iter().zip(coeffs.iter()) {
            acc += s * c;
        }
        out_frame[0] = acc;
    } else if ch == 2 {
        let mut acc_l = 0.0f32;
        let mut acc_r = 0.0f32;
        for (pair, &c) in win.as_chunks::<2>().0.iter().zip(coeffs.iter()) {
            acc_l += pair[0] * c;
            acc_r += pair[1] * c;
        }
        out_frame[0] = acc_l;
        out_frame[1] = acc_r;
    } else {
        out_frame.fill(0.0);
        for (frame, &c) in win.chunks_exact(ch).zip(coeffs.iter()) {
            for (o, &s) in out_frame.iter_mut().zip(frame.iter()) {
                *o += s * c;
            }
        }
    }
}

#[inline]
fn convolve_interp(
    win: &[f32],
    c0: &[f32],
    c1: &[f32],
    alpha: f32,
    ch: usize,
    out_frame: &mut [f32],
) {
    if ch == 1 {
        let mut a0 = 0.0f32;
        let mut a1 = 0.0f32;
        for ((&s, &w0), &w1) in win.iter().zip(c0.iter()).zip(c1.iter()) {
            a0 += s * w0;
            a1 += s * w1;
        }
        out_frame[0] = a0 + alpha * (a1 - a0);
    } else if ch == 2 {
        let mut l0 = 0.0f32;
        let mut r0 = 0.0f32;
        let mut l1 = 0.0f32;
        let mut r1 = 0.0f32;
        for ((pair, &w0), &w1) in win.as_chunks::<2>().0.iter().zip(c0.iter()).zip(c1.iter()) {
            l0 += pair[0] * w0;
            r0 += pair[1] * w0;
            l1 += pair[0] * w1;
            r1 += pair[1] * w1;
        }
        out_frame[0] = l0 + alpha * (l1 - l0);
        out_frame[1] = r0 + alpha * (r1 - r0);
    } else {
        for c in 0..ch {
            let mut a0 = 0.0f32;
            let mut a1 = 0.0f32;
            for (k, (&w0, &w1)) in c0.iter().zip(c1.iter()).enumerate() {
                let s = win[k * ch + c];
                a0 += s * w0;
                a1 += s * w1;
            }
            out_frame[c] = a0 + alpha * (a1 - a0);
        }
    }
}

/// Duplicates each mono sample in `mono` into `[L, R]` pairs in `stereo`.
///
/// Returns the number of stereo floats written (`2 * mono.len()`).
pub fn mono_to_stereo(mono: &[f32], stereo: &mut [f32]) -> Result<usize, ResampleError> {
    let needed = mono.len().checked_mul(2).ok_or(ResampleError::InvalidLength)?;
    if stereo.len() < needed {
        return Err(ResampleError::InvalidLength);
    }
    for (&m, lr) in mono.iter().zip(stereo[..needed].as_chunks_mut::<2>().0.iter_mut()) {
        lr[0] = m;
        lr[1] = m;
    }
    Ok(needed)
}

/// Averages interleaved `[L, R]` stereo frames in `stereo` into `mono` (`0.5 * (L + R)`).
///
/// Returns the number of mono floats written (`stereo.len() / 2`).
pub fn stereo_to_mono(stereo: &[f32], mono: &mut [f32]) -> Result<usize, ResampleError> {
    if !stereo.len().is_multiple_of(2) {
        return Err(ResampleError::InvalidLength);
    }
    let frames = stereo.len() / 2;
    if mono.len() < frames {
        return Err(ResampleError::InvalidLength);
    }
    for (lr, m) in stereo.as_chunks::<2>().0.iter().zip(mono[..frames].iter_mut()) {
        *m = 0.5 * (lr[0] + lr[1]);
    }
    Ok(frames)
}

/// Downmixes `1..=8` interleaved channels to interleaved stereo `[L, R]`.
///
/// Channel ordering follows standard ITU/SMPTE layout:
/// - 1: `[C]`
/// - 2: `[L, R]`
/// - 3: `[L, R, C]`
/// - 4: `[L, R, Ls, Rs]`
/// - 5: `[L, R, C, Ls, Rs]`
/// - 6 (5.1): `[L, R, C, LFE, Ls, Rs]`
/// - 7 (6.1): `[L, R, C, LFE, Cs, Ls, Rs]`
/// - 8 (7.1): `[L, R, C, LFE, Ls, Rs, Lrs, Rrs]`
///
/// Returns the number of stereo floats written (`frames * 2`).
pub fn downmix_to_stereo(
    src: &[f32],
    src_channels: u8,
    stereo: &mut [f32],
) -> Result<usize, ResampleError> {
    if src_channels == 0 || src_channels > MAX_CHANNELS {
        return Err(ResampleError::InvalidChannels(src_channels));
    }
    let ch = src_channels as usize;
    if !src.len().is_multiple_of(ch) {
        return Err(ResampleError::InvalidLength);
    }
    let frames = src.len() / ch;
    let needed = frames.checked_mul(2).ok_or(ResampleError::InvalidLength)?;
    if stereo.len() < needed {
        return Err(ResampleError::InvalidLength);
    }

    const INV_SQRT2: f32 = core::f32::consts::FRAC_1_SQRT_2;

    match src_channels {
        1 => return mono_to_stereo(src, stereo),
        2 => {
            stereo[..needed].copy_from_slice(src);
            return Ok(needed);
        }
        3 => {
            for (f, lr) in src
                .as_chunks::<3>()
                .0
                .iter()
                .zip(stereo[..needed].as_chunks_mut::<2>().0.iter_mut())
            {
                let c = INV_SQRT2 * f[2];
                lr[0] = f[0] + c;
                lr[1] = f[1] + c;
            }
        }
        4 => {
            for (f, lr) in src
                .as_chunks::<4>()
                .0
                .iter()
                .zip(stereo[..needed].as_chunks_mut::<2>().0.iter_mut())
            {
                lr[0] = f[0] + INV_SQRT2 * f[2];
                lr[1] = f[1] + INV_SQRT2 * f[3];
            }
        }
        5 => {
            for (f, lr) in src
                .as_chunks::<5>()
                .0
                .iter()
                .zip(stereo[..needed].as_chunks_mut::<2>().0.iter_mut())
            {
                let c = INV_SQRT2 * f[2];
                lr[0] = f[0] + c + INV_SQRT2 * f[3];
                lr[1] = f[1] + c + INV_SQRT2 * f[4];
            }
        }
        6 => {
            for (f, lr) in src
                .as_chunks::<6>()
                .0
                .iter()
                .zip(stereo[..needed].as_chunks_mut::<2>().0.iter_mut())
            {
                let common = INV_SQRT2 * f[2] + 0.5 * f[3];
                lr[0] = f[0] + common + INV_SQRT2 * f[4];
                lr[1] = f[1] + common + INV_SQRT2 * f[5];
            }
        }
        7 => {
            for (f, lr) in src
                .as_chunks::<7>()
                .0
                .iter()
                .zip(stereo[..needed].as_chunks_mut::<2>().0.iter_mut())
            {
                let common = INV_SQRT2 * f[2] + 0.5 * f[3] + 0.5 * f[4];
                lr[0] = f[0] + common + INV_SQRT2 * f[5];
                lr[1] = f[1] + common + INV_SQRT2 * f[6];
            }
        }
        8 => {
            for (f, lr) in src
                .as_chunks::<8>()
                .0
                .iter()
                .zip(stereo[..needed].as_chunks_mut::<2>().0.iter_mut())
            {
                let common = INV_SQRT2 * f[2] + 0.5 * f[3];
                lr[0] = f[0] + common + INV_SQRT2 * (f[4] + f[6]);
                lr[1] = f[1] + common + INV_SQRT2 * (f[5] + f[7]);
            }
        }
        _ => unreachable!(),
    }

    Ok(needed)
}
