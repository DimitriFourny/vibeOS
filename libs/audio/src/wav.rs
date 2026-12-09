//! Streaming RIFF/WAVE reader and writer.
//!
//! Supports PCM (`U8`, `S16LE`, `S24LE`, `S32LE`), IEEE float (`F32LE`), and
//! `WAVE_FORMAT_EXTENSIBLE`, odd-size chunk padding, and skipping unknown chunks.
//! The decoder works incrementally from arbitrary input slices with bounded memory
//! (never allocating proportional to declared chunk sizes).

use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use crate::format::{
    decode_to_f32, encode_from_f32, DitherRng, FormatError, SampleFormat, StreamFormat,
};

const MAX_FMT_SIZE: usize = 4096;
const MAX_CHUNKS: u32 = 4096;
const MAX_FRAME_BYTES: usize = 32; // 8 channels * 4 bytes

// KSDATAFORMAT_SUBTYPE_PCM: {00000001-0000-0010-8000-00aa00389b71}
const SUBTYPE_PCM: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71,
];

// KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: {00000003-0000-0010-8000-00aa00389b71}
const SUBTYPE_IEEE_FLOAT: [u8; 16] = [
    0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71,
];

/// Errors returned while decoding or encoding WAV streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WavError {
    /// Header or chunk structure is malformed or violates bounds.
    Invalid(&'static str),
    /// Valid WAV feature or sample width not supported by `vibe-audio`.
    Unsupported(&'static str),
    /// Input ended before the declared `data` chunk completed.
    Truncated,
    /// Sample/stream format validation or buffer conversion failed.
    Format(FormatError),
}

impl From<FormatError> for WavError {
    fn from(e: FormatError) -> Self {
        WavError::Format(e)
    }
}

impl fmt::Display for WavError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WavError::Invalid(msg) => write!(f, "invalid WAV: {msg}"),
            WavError::Unsupported(msg) => write!(f, "unsupported WAV: {msg}"),
            WavError::Truncated => f.write_str("truncated WAV stream"),
            WavError::Format(e) => write!(f, "WAV format error: {e}"),
        }
    }
}

/// Progress returned by one [`WavDecoder::decode`] call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecodeProgress {
    /// Bytes consumed from `input`.
    pub consumed: usize,
    /// Interleaved `f32` samples written to `out`.
    pub produced: usize,
    /// `true` once the entire `data` chunk has been decoded.
    pub done: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum State {
    RiffHeader,
    ChunkHeader,
    FmtBody {
        remaining: usize,
        pad: bool,
    },
    Skip {
        remaining: u64,
    },
    Data {
        remaining: u64,
    },
    Done,
    Failed(WavError),
}

/// Streaming RIFF/WAVE decoder.
///
/// Feed arbitrarily-sized input byte chunks to [`WavDecoder::decode`] and drain decoded
/// interleaved `f32` frames. Call [`WavDecoder::finish`] at EOF to verify the stream was
/// not truncated.
#[derive(Clone, Debug)]
pub struct WavDecoder {
    state: State,
    header_buf: [u8; 12],
    header_len: usize,
    riff_remaining: u64,
    chunks_seen: u32,
    fmt_buf: Vec<u8>,
    format: Option<StreamFormat>,
    data_bytes: Option<u64>,
    frame_buf: [u8; MAX_FRAME_BYTES],
    frame_len: usize,
}

impl Default for WavDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl WavDecoder {
    /// Creates a new streaming WAV decoder.
    pub fn new() -> Self {
        Self {
            state: State::RiffHeader,
            header_buf: [0u8; 12],
            header_len: 0,
            riff_remaining: 0,
            chunks_seen: 0,
            fmt_buf: Vec::new(),
            format: None,
            data_bytes: None,
            frame_buf: [0u8; MAX_FRAME_BYTES],
            frame_len: 0,
        }
    }

    /// Returns the parsed [`StreamFormat`] once the `fmt ` chunk has been read.
    #[inline]
    pub fn format(&self) -> Option<StreamFormat> {
        self.format
    }

    /// Returns the declared `data` chunk byte length once its chunk header has been read.
    #[inline]
    pub fn data_bytes(&self) -> Option<u64> {
        self.data_bytes
    }

    fn fail(&mut self, err: WavError) -> Result<DecodeProgress, WavError> {
        self.state = State::Failed(err);
        Err(err)
    }

    /// Feeds `input` bytes and writes decoded interleaved `f32` frames into `out`.
    pub fn decode(
        &mut self,
        input: &[u8],
        out: &mut [f32],
    ) -> Result<DecodeProgress, WavError> {
        let mut in_pos = 0usize;
        let mut out_pos = 0usize;

        loop {
            match self.state {
                State::Failed(err) => return Err(err),
                State::Done => {
                    return Ok(DecodeProgress {
                        consumed: in_pos,
                        produced: out_pos,
                        done: true,
                    });
                }
                State::RiffHeader => {
                    let need = 12 - self.header_len;
                    let take = need.min(input.len() - in_pos);
                    self.header_buf[self.header_len..self.header_len + take]
                        .copy_from_slice(&input[in_pos..in_pos + take]);
                    self.header_len += take;
                    in_pos += take;
                    if self.header_len < 12 {
                        break;
                    }
                    if &self.header_buf[0..4] != b"RIFF" || &self.header_buf[8..12] != b"WAVE" {
                        return self.fail(WavError::Invalid("missing RIFF/WAVE header"));
                    }
                    let riff_size = u32::from_le_bytes([
                        self.header_buf[4],
                        self.header_buf[5],
                        self.header_buf[6],
                        self.header_buf[7],
                    ]) as u64;
                    if riff_size < 4 {
                        return self.fail(WavError::Invalid("RIFF size smaller than WAVE tag"));
                    }
                    self.riff_remaining = riff_size - 4;
                    self.header_len = 0;
                    self.state = State::ChunkHeader;
                }
                State::ChunkHeader => {
                    if self.riff_remaining < 8 {
                        return self.fail(WavError::Invalid("RIFF ended before data chunk"));
                    }
                    let need = 8 - self.header_len;
                    let take = need.min(input.len() - in_pos);
                    self.header_buf[self.header_len..self.header_len + take]
                        .copy_from_slice(&input[in_pos..in_pos + take]);
                    self.header_len += take;
                    in_pos += take;
                    if self.header_len < 8 {
                        break;
                    }
                    self.header_len = 0;
                    self.chunks_seen = self.chunks_seen.saturating_add(1);
                    if self.chunks_seen > MAX_CHUNKS {
                        return self.fail(WavError::Invalid("too many RIFF chunks"));
                    }
                    self.riff_remaining -= 8;

                    let id = [
                        self.header_buf[0],
                        self.header_buf[1],
                        self.header_buf[2],
                        self.header_buf[3],
                    ];
                    let size = u32::from_le_bytes([
                        self.header_buf[4],
                        self.header_buf[5],
                        self.header_buf[6],
                        self.header_buf[7],
                    ]) as u64;
                    let pad = size & 1;

                    if &id == b"fmt " {
                        if self.format.is_some() {
                            return self.fail(WavError::Invalid("duplicate fmt chunk"));
                        }
                        if size < 16 || size > MAX_FMT_SIZE as u64 {
                            return self.fail(WavError::Invalid("invalid fmt chunk size"));
                        }
                        let padded = size + pad;
                        if padded > self.riff_remaining {
                            return self.fail(WavError::Invalid("fmt chunk exceeds RIFF size"));
                        }
                        self.riff_remaining -= padded;
                        self.fmt_buf.clear();
                        self.fmt_buf.reserve(size as usize);
                        self.state = State::FmtBody {
                            remaining: size as usize,
                            pad: pad != 0,
                        };
                    } else if &id == b"data" {
                        let Some(fmt) = self.format else {
                            return self.fail(WavError::Invalid("data chunk before fmt chunk"));
                        };
                        if size > self.riff_remaining {
                            return self.fail(WavError::Invalid("data chunk exceeds RIFF size"));
                        }
                        let frame_bytes = fmt.frame_bytes() as u64;
                        if !size.is_multiple_of(frame_bytes) {
                            return self
                                .fail(WavError::Invalid("data size not aligned to frame size"));
                        }
                        self.riff_remaining -= size;
                        self.data_bytes = Some(size);
                        self.frame_len = 0;
                        if size == 0 {
                            self.state = State::Done;
                        } else {
                            self.state = State::Data { remaining: size };
                        }
                    } else {
                        let padded = size + pad;
                        if padded > self.riff_remaining {
                            return self.fail(WavError::Invalid("chunk exceeds RIFF size"));
                        }
                        self.riff_remaining -= padded;
                        if padded == 0 {
                            self.state = State::ChunkHeader;
                        } else {
                            self.state = State::Skip { remaining: padded };
                        }
                    }
                }
                State::FmtBody { remaining, pad } => {
                    let take = remaining.min(input.len() - in_pos);
                    self.fmt_buf.extend_from_slice(&input[in_pos..in_pos + take]);
                    in_pos += take;
                    let left = remaining - take;
                    if left > 0 {
                        self.state = State::FmtBody {
                            remaining: left,
                            pad,
                        };
                        break;
                    }
                    let fmt = match parse_fmt_chunk(&self.fmt_buf) {
                        Ok(f) => f,
                        Err(e) => return self.fail(e),
                    };
                    self.format = Some(fmt);
                    self.fmt_buf.clear();
                    self.fmt_buf.shrink_to_fit();
                    if pad {
                        self.state = State::Skip { remaining: 1 };
                    } else {
                        self.state = State::ChunkHeader;
                    }
                }
                State::Skip { remaining } => {
                    let avail = (input.len() - in_pos) as u64;
                    if avail == 0 {
                        break;
                    }
                    let skip = remaining.min(avail);
                    in_pos += skip as usize;
                    let left = remaining - skip;
                    if left == 0 {
                        self.state = State::ChunkHeader;
                    } else {
                        self.state = State::Skip { remaining: left };
                        break;
                    }
                }
                State::Data { mut remaining } => {
                    let fmt = match self.format {
                        Some(f) => f,
                        None => return self.fail(WavError::Invalid("missing fmt chunk")),
                    };
                    let ch = fmt.channels as usize;
                    let fb = fmt.frame_bytes();

                    // First complete any partial frame carried across chunks.
                    if self.frame_len > 0 {
                        if out.len() - out_pos < ch {
                            break;
                        }
                        let need = fb - self.frame_len;
                        let avail = (input.len() - in_pos).min(remaining as usize);
                        let take = need.min(avail);
                        self.frame_buf[self.frame_len..self.frame_len + take]
                            .copy_from_slice(&input[in_pos..in_pos + take]);
                        self.frame_len += take;
                        in_pos += take;
                        remaining -= take as u64;
                        if self.frame_len < fb {
                            self.state = State::Data { remaining };
                            break;
                        }
                        decode_to_f32(
                            fmt.format,
                            &self.frame_buf[..fb],
                            &mut out[out_pos..out_pos + ch],
                        )?;
                        out_pos += ch;
                        self.frame_len = 0;
                    }

                    // Decode whole frames directly from `input`.
                    let avail_bytes = (input.len() - in_pos).min(remaining as usize);
                    let in_frames = avail_bytes / fb;
                    let out_frames = (out.len() - out_pos) / ch;
                    let frames = in_frames.min(out_frames);
                    if frames > 0 {
                        let byte_len = frames * fb;
                        let sample_len = frames * ch;
                        decode_to_f32(
                            fmt.format,
                            &input[in_pos..in_pos + byte_len],
                            &mut out[out_pos..out_pos + sample_len],
                        )?;
                        in_pos += byte_len;
                        out_pos += sample_len;
                        remaining -= byte_len as u64;
                    }

                    if remaining == 0 {
                        self.state = State::Done;
                        continue;
                    }

                    // Buffer any trailing sub-frame bytes if we hit the end of `input`.
                    let leftover_in = input.len() - in_pos;
                    if leftover_in > 0 && leftover_in < fb && (out.len() - out_pos) >= ch {
                        let take = leftover_in.min(remaining as usize);
                        self.frame_buf[..take].copy_from_slice(&input[in_pos..in_pos + take]);
                        self.frame_len = take;
                        in_pos += take;
                        remaining -= take as u64;
                    }

                    self.state = State::Data { remaining };
                    break;
                }
            }
        }

        Ok(DecodeProgress {
            consumed: in_pos,
            produced: out_pos,
            done: matches!(self.state, State::Done),
        })
    }

    /// Verifies at end-of-input that the WAV `data` chunk completed cleanly.
    pub fn finish(&self) -> Result<(), WavError> {
        match self.state {
            State::Done => Ok(()),
            State::Failed(err) => Err(err),
            _ => Err(WavError::Truncated),
        }
    }
}

fn parse_fmt_chunk(buf: &[u8]) -> Result<StreamFormat, WavError> {
    if buf.len() < 16 {
        return Err(WavError::Invalid("fmt chunk shorter than 16 bytes"));
    }
    let tag = u16::from_le_bytes([buf[0], buf[1]]);
    let channels_u16 = u16::from_le_bytes([buf[2], buf[3]]);
    let sample_rate = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
    let _byte_rate = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
    let block_align = u16::from_le_bytes([buf[12], buf[13]]);
    let bits_per_sample = u16::from_le_bytes([buf[14], buf[15]]);

    if channels_u16 == 0 || channels_u16 > 8 {
        return Err(WavError::Format(FormatError::InvalidChannels(
            channels_u16.min(u8::MAX as u16) as u8,
        )));
    }
    let channels = channels_u16 as u8;

    let sample_format = match tag {
        1 => pcm_format_from_bits(bits_per_sample)?,
        3 => float_format_from_bits(bits_per_sample)?,
        0xFFFE => {
            if buf.len() < 40 {
                return Err(WavError::Invalid("extensible fmt chunk shorter than 40 bytes"));
            }
            let cb_size = u16::from_le_bytes([buf[16], buf[17]]);
            if cb_size < 22 {
                return Err(WavError::Invalid("extensible fmt cbSize < 22"));
            }
            let valid_bits = u16::from_le_bytes([buf[18], buf[19]]);
            if valid_bits > bits_per_sample
                || (valid_bits != 0 && valid_bits != bits_per_sample)
            {
                return Err(WavError::Unsupported("unsupported valid bits per sample"));
            }
            let subformat = &buf[24..40];
            if subformat == SUBTYPE_PCM {
                pcm_format_from_bits(bits_per_sample)?
            } else if subformat == SUBTYPE_IEEE_FLOAT {
                float_format_from_bits(bits_per_sample)?
            } else {
                return Err(WavError::Unsupported("unsupported WAVE_FORMAT_EXTENSIBLE subtype"));
            }
        }
        _ => return Err(WavError::Unsupported("unsupported WAV format tag")),
    };

    let fmt = StreamFormat::new(sample_rate, channels, sample_format)?;
    if block_align as usize != fmt.frame_bytes() {
        return Err(WavError::Invalid("fmt block_align mismatch"));
    }
    Ok(fmt)
}

fn pcm_format_from_bits(bits: u16) -> Result<SampleFormat, WavError> {
    match bits {
        8 => Ok(SampleFormat::U8),
        16 => Ok(SampleFormat::S16LE),
        24 => Ok(SampleFormat::S24LE),
        32 => Ok(SampleFormat::S32LE),
        _ => Err(WavError::Unsupported("unsupported PCM bit depth")),
    }
}

fn float_format_from_bits(bits: u16) -> Result<SampleFormat, WavError> {
    match bits {
        32 => Ok(SampleFormat::F32LE),
        _ => Err(WavError::Unsupported("unsupported IEEE float bit depth")),
    }
}

/// Decodes an entire RIFF/WAVE byte slice into `(StreamFormat, Vec<f32>)`.
pub fn decode_wav(bytes: &[u8]) -> Result<(StreamFormat, Vec<f32>), WavError> {
    let mut dec = WavDecoder::new();
    let mut out = Vec::new();
    let mut scratch = [0.0f32; 4096];
    let mut pos = 0usize;

    loop {
        let p = dec.decode(&bytes[pos..], &mut scratch)?;
        pos += p.consumed;
        if p.produced > 0 {
            out.extend_from_slice(&scratch[..p.produced]);
        }
        if p.done {
            break;
        }
        if p.consumed == 0 && p.produced == 0 {
            return Err(WavError::Truncated);
        }
    }
    dec.finish()?;
    let fmt = dec
        .format()
        .ok_or(WavError::Invalid("missing fmt chunk"))?;
    Ok((fmt, out))
}

/// Streaming RIFF/WAVE writer helper.
pub struct WavEncoder;

impl WavEncoder {
    /// Builds a standard 44-byte RIFF/WAVE header for `num_frames` frames in `format`.
    pub fn header(format: StreamFormat, num_frames: u32) -> Result<[u8; 44], WavError> {
        let frame_bytes = format.frame_bytes() as u64;
        let data_bytes = (num_frames as u64)
            .checked_mul(frame_bytes)
            .ok_or(WavError::Invalid("WAV data size overflow"))?;
        let riff_size = data_bytes
            .checked_add(36)
            .ok_or(WavError::Invalid("WAV RIFF size overflow"))?;
        if riff_size > u32::MAX as u64 {
            return Err(WavError::Invalid("WAV exceeds 4 GiB RIFF limit"));
        }
        let byte_rate = format.byte_rate();
        if byte_rate > u32::MAX as u64 {
            return Err(WavError::Invalid("WAV byte rate overflow"));
        }

        let tag: u16 = if format.format.is_float() { 3 } else { 1 };
        let mut hdr = [0u8; 44];
        hdr[0..4].copy_from_slice(b"RIFF");
        hdr[4..8].copy_from_slice(&(riff_size as u32).to_le_bytes());
        hdr[8..12].copy_from_slice(b"WAVE");
        hdr[12..16].copy_from_slice(b"fmt ");
        hdr[16..20].copy_from_slice(&16u32.to_le_bytes());
        hdr[20..22].copy_from_slice(&tag.to_le_bytes());
        hdr[22..24].copy_from_slice(&(format.channels as u16).to_le_bytes());
        hdr[24..28].copy_from_slice(&format.sample_rate.to_le_bytes());
        hdr[28..32].copy_from_slice(&(byte_rate as u32).to_le_bytes());
        hdr[32..34].copy_from_slice(&(format.frame_bytes() as u16).to_le_bytes());
        hdr[34..36].copy_from_slice(&format.format.bits_per_sample().to_le_bytes());
        hdr[36..40].copy_from_slice(b"data");
        hdr[40..44].copy_from_slice(&(data_bytes as u32).to_le_bytes());
        Ok(hdr)
    }

    /// Encodes interleaved `f32` frames into `out` according to `format`.
    pub fn write_frames(
        format: StreamFormat,
        samples: &[f32],
        out: &mut [u8],
        dither: Option<&mut DitherRng>,
    ) -> Result<usize, WavError> {
        if !samples.len().is_multiple_of(format.channels as usize) {
            return Err(WavError::Invalid("sample slice not aligned to frame channels"));
        }
        Ok(encode_from_f32(format.format, samples, out, dither)?)
    }
}

/// Encodes interleaved `f32` samples into a complete RIFF/WAVE buffer (without dither).
pub fn encode_wav(format: StreamFormat, samples: &[f32]) -> Result<Vec<u8>, WavError> {
    encode_wav_impl(format, samples, None)
}

/// Encodes interleaved `f32` samples into a complete RIFF/WAVE buffer, applying TPDF
/// dithering when `format.format == SampleFormat::S16LE`.
pub fn encode_wav_dithered(
    format: StreamFormat,
    samples: &[f32],
    rng: &mut DitherRng,
) -> Result<Vec<u8>, WavError> {
    encode_wav_impl(format, samples, Some(rng))
}

fn encode_wav_impl(
    format: StreamFormat,
    samples: &[f32],
    dither: Option<&mut DitherRng>,
) -> Result<Vec<u8>, WavError> {
    let ch = format.channels as usize;
    if !samples.len().is_multiple_of(ch) {
        return Err(WavError::Invalid("sample slice not aligned to frame channels"));
    }
    let num_frames = samples.len() / ch;
    let num_frames_u32 =
        u32::try_from(num_frames).map_err(|_| WavError::Invalid("frame count exceeds u32"))?;
    let header = WavEncoder::header(format, num_frames_u32)?;
    let data_bytes = num_frames
        .checked_mul(format.frame_bytes())
        .ok_or(WavError::Invalid("WAV size overflow"))?;
    let pad = data_bytes & 1;
    let mut out = vec![0u8; 44 + data_bytes + pad];
    out[..44].copy_from_slice(&header);
    WavEncoder::write_frames(format, samples, &mut out[44..44 + data_bytes], dither)?;
    Ok(out)
}
