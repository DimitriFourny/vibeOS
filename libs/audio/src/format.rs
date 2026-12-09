//! Sample formats, stream format descriptors, conversions to/from `f32`, and TPDF dithering.

use core::fmt;

use crate::math::{round_f32, round_f64};

/// Minimum allowed stream sample rate in Hz.
pub const MIN_SAMPLE_RATE: u32 = 1;

/// Maximum allowed stream sample rate in Hz.
pub const MAX_SAMPLE_RATE: u32 = 192_000;

/// Maximum number of interleaved channels per stream.
pub const MAX_CHANNELS: u8 = 8;

/// Wire/storage PCM or float sample representation (all multi-byte formats are little-endian).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SampleFormat {
    /// Unsigned 8-bit PCM (`0..=255`, silence at `128`).
    U8,
    /// Signed 16-bit little-endian PCM (`-32768..=32767`).
    S16LE,
    /// Signed 24-bit little-endian PCM packed in 3 bytes (`-8388608..=8388607`).
    S24LE,
    /// Signed 32-bit little-endian PCM (`-2147483648..=2147483647`).
    S32LE,
    /// IEEE-754 32-bit little-endian float (nominal range `[-1.0, 1.0]`).
    F32LE,
}

impl SampleFormat {
    /// Number of bytes occupied by a single channel sample.
    #[inline]
    pub const fn bytes_per_sample(self) -> usize {
        match self {
            SampleFormat::U8 => 1,
            SampleFormat::S16LE => 2,
            SampleFormat::S24LE => 3,
            SampleFormat::S32LE | SampleFormat::F32LE => 4,
        }
    }

    /// Number of bits per sample.
    #[inline]
    pub const fn bits_per_sample(self) -> u16 {
        (self.bytes_per_sample() * 8) as u16
    }

    /// Returns `true` if this format stores IEEE floating-point samples.
    #[inline]
    pub const fn is_float(self) -> bool {
        matches!(self, SampleFormat::F32LE)
    }
}

/// Errors produced when validating stream formats or converting sample buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormatError {
    /// Sample rate is zero or exceeds [`MAX_SAMPLE_RATE`].
    InvalidSampleRate(u32),
    /// Channel count is outside `1..=8`.
    InvalidChannels(u8),
    /// Input byte slice length is not a multiple of the sample byte width.
    MisalignedInput,
    /// Output buffer is too small for the requested conversion.
    OutputTooSmall,
}

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FormatError::InvalidSampleRate(r) => write!(f, "invalid sample rate: {r}"),
            FormatError::InvalidChannels(c) => write!(f, "invalid channel count: {c}"),
            FormatError::MisalignedInput => f.write_str("input buffer not aligned to sample width"),
            FormatError::OutputTooSmall => f.write_str("output buffer too small"),
        }
    }
}

/// Descriptor for an interleaved audio stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StreamFormat {
    /// Frames per second (Hz).
    pub sample_rate: u32,
    /// Number of interleaved channels (`1..=8`).
    pub channels: u8,
    /// Sample encoding.
    pub format: SampleFormat,
}

impl StreamFormat {
    /// Creates a validated [`StreamFormat`].
    pub const fn new(
        sample_rate: u32,
        channels: u8,
        format: SampleFormat,
    ) -> Result<Self, FormatError> {
        if sample_rate < MIN_SAMPLE_RATE || sample_rate > MAX_SAMPLE_RATE {
            return Err(FormatError::InvalidSampleRate(sample_rate));
        }
        if channels == 0 || channels > MAX_CHANNELS {
            return Err(FormatError::InvalidChannels(channels));
        }
        Ok(Self {
            sample_rate,
            channels,
            format,
        })
    }

    /// Bytes occupied by one multi-channel frame.
    #[inline]
    pub const fn frame_bytes(self) -> usize {
        (self.channels as usize) * self.format.bytes_per_sample()
    }

    /// Bytes per second (`sample_rate * frame_bytes`).
    #[inline]
    pub const fn byte_rate(self) -> u64 {
        (self.sample_rate as u64) * (self.frame_bytes() as u64)
    }
}

/// Small seeded PRNG for Triangular Probability Density Function (TPDF) dithering.
///
/// Uses SplitMix64 so every seed (including `0`) produces an independent, statelessly-seeded
/// sequence with zero global state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DitherRng {
    state: u64,
}

impl DitherRng {
    /// Creates a new dither PRNG from an arbitrary 64-bit seed.
    #[inline]
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Generates the next pseudo-random `u32`.
    #[inline]
    pub fn next_u32(&mut self) -> u32 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        (z >> 32) as u32
    }

    /// Generates one TPDF dither value in `(-1.0, 1.0)` LSBs (zero mean, peak-to-peak 2 LSBs).
    #[inline]
    pub fn next_tpdf_lsb(&mut self) -> f32 {
        const INV_2_24: f32 = 1.0 / 16_777_216.0;
        let u1 = ((self.next_u32() >> 8) as f32) * INV_2_24;
        let u2 = ((self.next_u32() >> 8) as f32) * INV_2_24;
        u1 - u2
    }
}

#[inline]
fn sanitize_clamp(x: f32) -> f32 {
    if x.is_nan() {
        0.0
    } else {
        x.clamp(-1.0, 1.0)
    }
}

/// Converts an unsigned 8-bit PCM sample to normalized `f32` (`[-1.0, 127/128]`).
#[inline]
pub fn u8_to_f32(v: u8) -> f32 {
    ((v as i32) - 128) as f32 / 128.0
}

/// Converts a normalized `f32` sample to unsigned 8-bit PCM (clamped and rounded).
#[inline]
pub fn f32_to_u8(x: f32) -> u8 {
    let scaled = round_f32(sanitize_clamp(x) * 128.0 + 128.0) as i32;
    scaled.clamp(0, 255) as u8
}

/// Converts a signed 16-bit PCM sample to normalized `f32` (`[-1.0, 32767/32768]`).
#[inline]
pub fn s16_to_f32(v: i16) -> f32 {
    (v as f32) / 32_768.0
}

/// Converts a normalized `f32` sample to signed 16-bit PCM (clamped and rounded, no dither).
#[inline]
pub fn f32_to_s16(x: f32) -> i16 {
    let scaled = round_f32(sanitize_clamp(x) * 32_768.0) as i32;
    scaled.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

/// Converts a normalized `f32` sample to signed 16-bit PCM with TPDF dithering and clamping.
#[inline]
pub fn f32_to_s16_dithered(x: f32, rng: &mut DitherRng) -> i16 {
    let dither = rng.next_tpdf_lsb();
    let scaled = round_f32(sanitize_clamp(x) * 32_768.0 + dither) as i32;
    scaled.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

/// Converts a 3-byte little-endian signed 24-bit PCM sample to normalized `f32`.
#[inline]
pub fn s24_to_f32(bytes: [u8; 3]) -> f32 {
    let raw = (bytes[0] as i32) | ((bytes[1] as i32) << 8) | (((bytes[2] as i8) as i32) << 16);
    (raw as f32) / 8_388_608.0
}

/// Converts a normalized `f32` sample to 3-byte little-endian signed 24-bit PCM.
#[inline]
pub fn f32_to_s24(x: f32) -> [u8; 3] {
    let scaled = (round_f32(sanitize_clamp(x) * 8_388_608.0) as i32).clamp(-8_388_608, 8_388_607);
    [scaled as u8, (scaled >> 8) as u8, (scaled >> 16) as u8]
}

/// Converts a signed 32-bit PCM sample to normalized `f32`.
#[inline]
pub fn s32_to_f32(v: i32) -> f32 {
    (v as f32) / 2_147_483_648.0
}

/// Converts a normalized `f32` sample to signed 32-bit PCM (clamped and rounded).
#[inline]
pub fn f32_to_s32(x: f32) -> i32 {
    let clamped = sanitize_clamp(x) as f64;
    let scaled = round_f64(clamped * 2_147_483_648.0);
    if scaled >= i32::MAX as f64 {
        i32::MAX
    } else if scaled <= i32::MIN as f64 {
        i32::MIN
    } else {
        scaled as i32
    }
}

/// Decodes a little-endian `f32` sample, mapping NaN to `0.0`.
#[inline]
pub fn f32_le_to_f32(bytes: [u8; 4]) -> f32 {
    let v = f32::from_le_bytes(bytes);
    if v.is_nan() { 0.0 } else { v }
}

/// Encodes a working `f32` sample to little-endian IEEE `f32`, mapping NaN to `0.0`.
#[inline]
pub fn f32_to_f32_le(x: f32) -> [u8; 4] {
    let clean = if x.is_nan() { 0.0 } else { x };
    clean.to_le_bytes()
}

/// Decodes raw PCM/float bytes in `format` into working `f32` samples.
///
/// Returns the number of samples written to `dst`.
pub fn decode_to_f32(
    format: SampleFormat,
    src: &[u8],
    dst: &mut [f32],
) -> Result<usize, FormatError> {
    let bps = format.bytes_per_sample();
    if !src.len().is_multiple_of(bps) {
        return Err(FormatError::MisalignedInput);
    }
    let count = src.len() / bps;
    if dst.len() < count {
        return Err(FormatError::OutputTooSmall);
    }
    match format {
        SampleFormat::U8 => {
            for (d, &b) in dst[..count].iter_mut().zip(src.iter()) {
                *d = u8_to_f32(b);
            }
        }
        SampleFormat::S16LE => {
            for (d, &chunk) in dst[..count].iter_mut().zip(src.as_chunks::<2>().0.iter()) {
                *d = s16_to_f32(i16::from_le_bytes(chunk));
            }
        }
        SampleFormat::S24LE => {
            for (d, &chunk) in dst[..count].iter_mut().zip(src.as_chunks::<3>().0.iter()) {
                *d = s24_to_f32(chunk);
            }
        }
        SampleFormat::S32LE => {
            for (d, &chunk) in dst[..count].iter_mut().zip(src.as_chunks::<4>().0.iter()) {
                *d = s32_to_f32(i32::from_le_bytes(chunk));
            }
        }
        SampleFormat::F32LE => {
            for (d, &chunk) in dst[..count].iter_mut().zip(src.as_chunks::<4>().0.iter()) {
                *d = f32_le_to_f32(chunk);
            }
        }
    }
    Ok(count)
}

/// Encodes working `f32` samples into raw bytes in `format`.
///
/// When `format` is [`SampleFormat::S16LE`] and `dither` is `Some(rng)`, TPDF dither is added
/// before rounding and clamping. Returns the number of bytes written to `dst`.
pub fn encode_from_f32(
    format: SampleFormat,
    src: &[f32],
    dst: &mut [u8],
    dither: Option<&mut DitherRng>,
) -> Result<usize, FormatError> {
    let bps = format.bytes_per_sample();
    let needed = src.len().checked_mul(bps).ok_or(FormatError::OutputTooSmall)?;
    if dst.len() < needed {
        return Err(FormatError::OutputTooSmall);
    }
    match format {
        SampleFormat::U8 => {
            for (&s, out) in src.iter().zip(dst[..needed].iter_mut()) {
                *out = f32_to_u8(s);
            }
        }
        SampleFormat::S16LE => match dither {
            Some(rng) => {
                for (&s, chunk) in src.iter().zip(dst[..needed].as_chunks_mut::<2>().0.iter_mut()) {
                    *chunk = f32_to_s16_dithered(s, rng).to_le_bytes();
                }
            }
            None => {
                for (&s, chunk) in src.iter().zip(dst[..needed].as_chunks_mut::<2>().0.iter_mut()) {
                    *chunk = f32_to_s16(s).to_le_bytes();
                }
            }
        },
        SampleFormat::S24LE => {
            for (&s, chunk) in src.iter().zip(dst[..needed].as_chunks_mut::<3>().0.iter_mut()) {
                *chunk = f32_to_s24(s);
            }
        }
        SampleFormat::S32LE => {
            for (&s, chunk) in src.iter().zip(dst[..needed].as_chunks_mut::<4>().0.iter_mut()) {
                *chunk = f32_to_s32(s).to_le_bytes();
            }
        }
        SampleFormat::F32LE => {
            for (&s, chunk) in src.iter().zip(dst[..needed].as_chunks_mut::<4>().0.iter_mut()) {
                *chunk = f32_to_f32_le(s);
            }
        }
    }
    Ok(needed)
}

/// Converts raw samples directly from `src_fmt` to `dst_fmt` via the internal `f32` format
/// without allocating.
///
/// When narrowing to [`SampleFormat::S16LE`] from a wider format (`S24LE`, `S32LE`, `F32LE`)
/// and `dither` is `Some(rng)`, TPDF dither is applied. Returns the number of bytes written.
pub fn convert_samples(
    src_fmt: SampleFormat,
    src: &[u8],
    dst_fmt: SampleFormat,
    dst: &mut [u8],
    mut dither: Option<&mut DitherRng>,
) -> Result<usize, FormatError> {
    let src_bps = src_fmt.bytes_per_sample();
    if !src.len().is_multiple_of(src_bps) {
        return Err(FormatError::MisalignedInput);
    }
    let count = src.len() / src_bps;
    let dst_bps = dst_fmt.bytes_per_sample();
    let needed = count.checked_mul(dst_bps).ok_or(FormatError::OutputTooSmall)?;
    if dst.len() < needed {
        return Err(FormatError::OutputTooSmall);
    }
    let apply_dither = matches!(dst_fmt, SampleFormat::S16LE)
        && matches!(
            src_fmt,
            SampleFormat::S24LE | SampleFormat::S32LE | SampleFormat::F32LE
        );

    for i in 0..count {
        let s_off = i * src_bps;
        let sample = match src_fmt {
            SampleFormat::U8 => u8_to_f32(src[s_off]),
            SampleFormat::S16LE => s16_to_f32(i16::from_le_bytes([src[s_off], src[s_off + 1]])),
            SampleFormat::S24LE => s24_to_f32([src[s_off], src[s_off + 1], src[s_off + 2]]),
            SampleFormat::S32LE => s32_to_f32(i32::from_le_bytes([
                src[s_off],
                src[s_off + 1],
                src[s_off + 2],
                src[s_off + 3],
            ])),
            SampleFormat::F32LE => f32_le_to_f32([
                src[s_off],
                src[s_off + 1],
                src[s_off + 2],
                src[s_off + 3],
            ]),
        };

        let d_off = i * dst_bps;
        match dst_fmt {
            SampleFormat::U8 => dst[d_off] = f32_to_u8(sample),
            SampleFormat::S16LE => {
                let v = if apply_dither {
                    match &mut dither {
                        Some(rng) => f32_to_s16_dithered(sample, rng),
                        None => f32_to_s16(sample),
                    }
                } else {
                    f32_to_s16(sample)
                };
                dst[d_off..d_off + 2].copy_from_slice(&v.to_le_bytes());
            }
            SampleFormat::S24LE => dst[d_off..d_off + 3].copy_from_slice(&f32_to_s24(sample)),
            SampleFormat::S32LE => {
                dst[d_off..d_off + 4].copy_from_slice(&f32_to_s32(sample).to_le_bytes())
            }
            SampleFormat::F32LE => {
                dst[d_off..d_off + 4].copy_from_slice(&f32_to_f32_le(sample))
            }
        }
    }
    Ok(needed)
}
