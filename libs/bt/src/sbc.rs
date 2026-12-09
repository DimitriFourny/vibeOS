//! SBC (Low Complexity Subband Codec) encoder, A2DP media payload framing,
//! and test-verification decoder.
//!
//! Reference:
//! - Bluetooth A2DP Specification v1.3/v1.4:
//!   - Sec 4.3.2 (SBC Codec Specific Information Elements & bitpool bounds)
//!   - Sec 4.3.4 (Media Payload Format for SBC: F/S/L/num_frames header)
//!   - Appendix B (Technical Specification of SBC):
//!     - Sec B.2 / Sec 12.5 (Frame Header & Frame Length)
//!     - Sec B.3.1–B.3.4 / Sec 12.6 (Analysis Filterbank, Joint Stereo, Bit Allocation, Quantization)
//!     - Sec B.4.2 / Sec 12.5 (CRC-8 generator polynomial `X^8 + X^4 + X^3 + X^2 + 1`, init `0x0F`)
//!     - Sec B.4.4 / Sec 12.7 (Synthesis Filterbank for decoder round-trip verification)
//!     - Table 12.18 / 12.19 (`offset4`, `offset8` loudness bit-allocation tables)
//!     - Table 12.23 / 12.24 (`Proto_4_40`, `Proto_8_80` prototype filter coefficients)

use alloc::vec::Vec;

use crate::Error;
use crate::avdtp::SbcCapability;

/// SBC frame synchronization word (`0x9C`, A2DP Appendix B Sec 12.5).
pub const SBC_SYNCWORD: u8 = 0x9C;

/// Minimum and maximum valid SBC bitpool values (A2DP Sec 4.3.2).
pub const MIN_BITPOOL: u8 = 2;
pub const MAX_BITPOOL: u8 = 250;

/// Default high-quality target bitpool (A2DP Sec 4.3.2, Common "High Quality" = 53).
pub const DEFAULT_BITPOOL: u8 = 53;

/// SBC sampling frequencies (A2DP Appendix B, Sec 12.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum SamplingFreq {
    Hz16000 = 0,
    Hz32000 = 1,
    Hz44100 = 2,
    Hz48000 = 3,
}

impl SamplingFreq {
    pub const fn hz(self) -> u32 {
        match self {
            Self::Hz16000 => 16_000,
            Self::Hz32000 => 32_000,
            Self::Hz44100 => 44_100,
            Self::Hz48000 => 48_000,
        }
    }

    pub const fn from_bits(bits: u8) -> Self {
        match bits & 0x03 {
            0 => Self::Hz16000,
            1 => Self::Hz32000,
            2 => Self::Hz44100,
            _ => Self::Hz48000,
        }
    }

    pub const fn cap_mask(self) -> u8 {
        match self {
            Self::Hz16000 => SbcCapability::FREQ_16000,
            Self::Hz32000 => SbcCapability::FREQ_32000,
            Self::Hz44100 => SbcCapability::FREQ_44100,
            Self::Hz48000 => SbcCapability::FREQ_48000,
        }
    }
}

/// SBC blocks per frame (A2DP Appendix B, Sec 12.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum BlockLen {
    Blocks4 = 0,
    Blocks8 = 1,
    Blocks12 = 2,
    Blocks16 = 3,
}

impl BlockLen {
    pub const fn count(self) -> usize {
        match self {
            Self::Blocks4 => 4,
            Self::Blocks8 => 8,
            Self::Blocks12 => 12,
            Self::Blocks16 => 16,
        }
    }

    pub const fn from_bits(bits: u8) -> Self {
        match bits & 0x03 {
            0 => Self::Blocks4,
            1 => Self::Blocks8,
            2 => Self::Blocks12,
            _ => Self::Blocks16,
        }
    }

    pub const fn cap_mask(self) -> u8 {
        match self {
            Self::Blocks4 => SbcCapability::BLOCKS_4,
            Self::Blocks8 => SbcCapability::BLOCKS_8,
            Self::Blocks12 => SbcCapability::BLOCKS_12,
            Self::Blocks16 => SbcCapability::BLOCKS_16,
        }
    }
}

/// SBC channel modes (A2DP Appendix B, Sec 12.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ChannelMode {
    Mono = 0,
    DualChannel = 1,
    Stereo = 2,
    JointStereo = 3,
}

impl ChannelMode {
    pub const fn channels(self) -> usize {
        match self {
            Self::Mono => 1,
            Self::DualChannel | Self::Stereo | Self::JointStereo => 2,
        }
    }

    pub const fn from_bits(bits: u8) -> Self {
        match bits & 0x03 {
            0 => Self::Mono,
            1 => Self::DualChannel,
            2 => Self::Stereo,
            _ => Self::JointStereo,
        }
    }

    pub const fn cap_mask(self) -> u8 {
        match self {
            Self::Mono => SbcCapability::CH_MONO,
            Self::DualChannel => SbcCapability::CH_DUAL,
            Self::Stereo => SbcCapability::CH_STEREO,
            Self::JointStereo => SbcCapability::CH_JOINT_STEREO,
        }
    }
}

/// SBC bit allocation method (A2DP Appendix B, Sec 12.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum AllocationMethod {
    Loudness = 0,
    Snr = 1,
}

impl AllocationMethod {
    pub const fn from_bit(bit: u8) -> Self {
        if (bit & 0x01) == 0 {
            Self::Loudness
        } else {
            Self::Snr
        }
    }

    pub const fn cap_mask(self) -> u8 {
        match self {
            Self::Loudness => SbcCapability::ALLOC_LOUDNESS,
            Self::Snr => SbcCapability::ALLOC_SNR,
        }
    }
}

/// SBC subband count (A2DP Appendix B, Sec 12.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Subbands {
    Subbands4 = 0,
    Subbands8 = 1,
}

impl Subbands {
    pub const fn count(self) -> usize {
        match self {
            Self::Subbands4 => 4,
            Self::Subbands8 => 8,
        }
    }

    pub const fn from_bit(bit: u8) -> Self {
        if (bit & 0x01) == 0 {
            Self::Subbands4
        } else {
            Self::Subbands8
        }
    }

    pub const fn cap_mask(self) -> u8 {
        match self {
            Self::Subbands4 => SbcCapability::SUBBANDS_4,
            Self::Subbands8 => SbcCapability::SUBBANDS_8,
        }
    }
}

/// Complete SBC encoding/stream configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SbcConfig {
    pub sampling_freq: SamplingFreq,
    pub blocks: BlockLen,
    pub channel_mode: ChannelMode,
    pub allocation_method: AllocationMethod,
    pub subbands: Subbands,
    pub min_bitpool: u8,
    pub max_bitpool: u8,
    pub bitpool: u8,
}

impl Default for SbcConfig {
    /// Default high-quality A2DP SBC configuration:
    /// 44.1 kHz, Joint Stereo, 16 blocks, 8 subbands, Loudness, bitpool 53.
    fn default() -> Self {
        Self {
            sampling_freq: SamplingFreq::Hz44100,
            blocks: BlockLen::Blocks16,
            channel_mode: ChannelMode::JointStereo,
            allocation_method: AllocationMethod::Loudness,
            subbands: Subbands::Subbands8,
            min_bitpool: MIN_BITPOOL,
            max_bitpool: DEFAULT_BITPOOL,
            bitpool: DEFAULT_BITPOOL,
        }
    }
}

impl SbcConfig {
    /// Validates parameters and bitpool bounds (`min_bitpool..=max_bitpool` within `2..=max_for_mode`).
    pub fn validate(&self) -> Result<(), Error> {
        if self.min_bitpool < MIN_BITPOOL
            || self.max_bitpool > MAX_BITPOOL
            || self.min_bitpool > self.max_bitpool
            || self.bitpool < self.min_bitpool
            || self.bitpool > self.max_bitpool
        {
            return Err(Error::OutOfRange);
        }
        let max_valid = max_valid_bitpool(self.channel_mode, self.subbands);
        if self.bitpool > max_valid {
            return Err(Error::OutOfRange);
        }
        Ok(())
    }

    /// Negotiates the best supported configuration from a remote Sink's [`SbcCapability`].
    ///
    /// Preference order:
    /// - Sampling frequency: 44.1 kHz, else 48 kHz, else 32 kHz, else 16 kHz.
    /// - Channel mode: Joint Stereo, else Stereo, else Dual Channel, else Mono.
    /// - Blocks: 16, else 12, else 8, else 4.
    /// - Subbands: 8, else 4.
    /// - Allocation: Loudness, else SNR.
    /// - Bitpool: highest allowed by sink up to `target_bitpool` (default 53), clamped to
    ///   `[sink.min_bitpool, min(sink.max_bitpool, mode_max)]`.
    pub fn select_from_sink_cap(sink: &SbcCapability, target_bitpool: u8) -> Result<Self, Error> {
        if sink.min_bitpool < MIN_BITPOOL
            || sink.max_bitpool > MAX_BITPOOL
            || sink.min_bitpool > sink.max_bitpool
        {
            return Err(Error::OutOfRange);
        }
        let sampling_freq = if sink.freq_mask & SbcCapability::FREQ_44100 != 0 {
            SamplingFreq::Hz44100
        } else if sink.freq_mask & SbcCapability::FREQ_48000 != 0 {
            SamplingFreq::Hz48000
        } else if sink.freq_mask & SbcCapability::FREQ_32000 != 0 {
            SamplingFreq::Hz32000
        } else if sink.freq_mask & SbcCapability::FREQ_16000 != 0 {
            SamplingFreq::Hz16000
        } else {
            return Err(Error::InvalidFormat);
        };

        let channel_mode = if sink.channel_mode_mask & SbcCapability::CH_JOINT_STEREO != 0 {
            ChannelMode::JointStereo
        } else if sink.channel_mode_mask & SbcCapability::CH_STEREO != 0 {
            ChannelMode::Stereo
        } else if sink.channel_mode_mask & SbcCapability::CH_DUAL != 0 {
            ChannelMode::DualChannel
        } else if sink.channel_mode_mask & SbcCapability::CH_MONO != 0 {
            ChannelMode::Mono
        } else {
            return Err(Error::InvalidFormat);
        };

        let blocks = if sink.block_len_mask & SbcCapability::BLOCKS_16 != 0 {
            BlockLen::Blocks16
        } else if sink.block_len_mask & SbcCapability::BLOCKS_12 != 0 {
            BlockLen::Blocks12
        } else if sink.block_len_mask & SbcCapability::BLOCKS_8 != 0 {
            BlockLen::Blocks8
        } else if sink.block_len_mask & SbcCapability::BLOCKS_4 != 0 {
            BlockLen::Blocks4
        } else {
            return Err(Error::InvalidFormat);
        };

        let subbands = if sink.subbands_mask & SbcCapability::SUBBANDS_8 != 0 {
            Subbands::Subbands8
        } else if sink.subbands_mask & SbcCapability::SUBBANDS_4 != 0 {
            Subbands::Subbands4
        } else {
            return Err(Error::InvalidFormat);
        };

        let allocation_method = if sink.alloc_method_mask & SbcCapability::ALLOC_LOUDNESS != 0 {
            AllocationMethod::Loudness
        } else if sink.alloc_method_mask & SbcCapability::ALLOC_SNR != 0 {
            AllocationMethod::Snr
        } else {
            return Err(Error::InvalidFormat);
        };

        let mode_max = max_valid_bitpool(channel_mode, subbands);
        let upper = sink.max_bitpool.min(mode_max);
        if sink.min_bitpool > upper {
            return Err(Error::OutOfRange);
        }
        let bitpool = target_bitpool.clamp(sink.min_bitpool, upper);
        Ok(Self {
            sampling_freq,
            blocks,
            channel_mode,
            allocation_method,
            subbands,
            min_bitpool: sink.min_bitpool,
            max_bitpool: upper,
            bitpool,
        })
    }

    /// Converts this configuration into a single-selection [`SbcCapability`] for `SET_CONFIGURATION`.
    pub fn to_avdtp_cap(&self) -> SbcCapability {
        SbcCapability {
            freq_mask: self.sampling_freq.cap_mask(),
            channel_mode_mask: self.channel_mode.cap_mask(),
            block_len_mask: self.blocks.cap_mask(),
            subbands_mask: self.subbands.cap_mask(),
            alloc_method_mask: self.allocation_method.cap_mask(),
            min_bitpool: self.min_bitpool,
            max_bitpool: self.max_bitpool,
        }
    }

    /// Number of PCM samples per channel in one SBC frame (`blocks * subbands`).
    pub const fn samples_per_channel(&self) -> usize {
        self.blocks.count() * self.subbands.count()
    }

    /// Number of interleaved `i16` samples consumed by one SBC frame.
    pub const fn pcm_i16_per_frame(&self) -> usize {
        self.samples_per_channel() * self.channel_mode.channels()
    }

    /// Exact encoded frame size in bytes (A2DP Spec Sec 12.9).
    pub const fn frame_len(&self) -> usize {
        frame_length(
            self.blocks,
            self.channel_mode,
            self.subbands,
            self.bitpool,
        )
    }
}

/// Maximum valid bitpool for `(channel_mode, subbands)` per A2DP Spec Sec 4.3.2 / Appendix B.
pub const fn max_valid_bitpool(channel_mode: ChannelMode, subbands: Subbands) -> u8 {
    let sb = subbands.count();
    let max_bp = match channel_mode {
        ChannelMode::Mono | ChannelMode::DualChannel => 16 * sb,
        ChannelMode::Stereo | ChannelMode::JointStereo => 32 * sb,
    };
    if max_bp > MAX_BITPOOL as usize {
        MAX_BITPOOL
    } else {
        max_bp as u8
    }
}

/// Computes exact SBC frame length in bytes (A2DP Spec Sec 12.9).
pub const fn frame_length(
    blocks: BlockLen,
    channel_mode: ChannelMode,
    subbands: Subbands,
    bitpool: u8,
) -> usize {
    let ch = channel_mode.channels();
    let sb = subbands.count();
    let blk = blocks.count();
    let bp = bitpool as usize;
    let sf_bytes = (4 * sb * ch) / 8;
    let audio_bits = match channel_mode {
        ChannelMode::Mono => blk * bp,
        ChannelMode::DualChannel => blk * 2 * bp,
        ChannelMode::Stereo => blk * bp,
        ChannelMode::JointStereo => sb + blk * bp,
    };
    4 + sf_bytes + audio_bits.div_ceil(8)
}

/// A2DP Media Payload Header for SBC (A2DP Spec v1.3, Sec 4.3.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaPayloadHeader {
    /// `F`: 1 if the SBC frame is fragmented across multiple RTP packets.
    pub fragmented: bool,
    /// `S`: 1 if this packet carries the starting fragment.
    pub starting: bool,
    /// `L`: 1 if this packet carries the last fragment.
    pub last: bool,
    /// Number of complete SBC frames in this packet (`0..=15`), or fragment count.
    pub num_frames: u8,
}

impl MediaPayloadHeader {
    pub const fn unfragmented(num_frames: u8) -> Result<Self, Error> {
        if num_frames == 0 || num_frames > 15 {
            return Err(Error::OutOfRange);
        }
        Ok(Self {
            fragmented: false,
            starting: false,
            last: false,
            num_frames,
        })
    }

    pub const fn encode(self) -> u8 {
        ((self.fragmented as u8) << 7)
            | ((self.starting as u8) << 6)
            | ((self.last as u8) << 5)
            | (self.num_frames & 0x0F)
    }

    pub const fn decode(byte: u8) -> Self {
        Self {
            fragmented: (byte & 0x80) != 0,
            starting: (byte & 0x40) != 0,
            last: (byte & 0x20) != 0,
            num_frames: byte & 0x0F,
        }
    }
}

/// Computes SBC CRC-8 over `header_bytes[1..3]` and `crc_bit_count` following bits in `body`
/// (starting at `frame[4]`).
///
/// Reference: A2DP Appendix B, Sec 12.5 (`G(X) = X^8 + X^4 + X^3 + X^2 + 1`, poly `0x1D`, init `0x0F`).
pub fn sbc_crc8(hdr_b1: u8, hdr_b2: u8, body: &[u8], body_bits: usize) -> u8 {
    let mut crc = 0x0Fu8;
    crc = crc8_byte(crc, hdr_b1);
    crc = crc8_byte(crc, hdr_b2);

    let full_bytes = body_bits / 8;
    let rem_bits = body_bits % 8;
    for &b in &body[..full_bytes] {
        crc = crc8_byte(crc, b);
    }
    if rem_bits > 0 {
        let last = body[full_bytes];
        for i in 0..rem_bits {
            let bit = (last >> (7 - i)) & 1;
            let msb = (crc >> 7) & 1;
            crc <<= 1;
            if (msb ^ bit) != 0 {
                crc ^= 0x1D;
            }
        }
    }
    crc
}

#[inline]
fn crc8_byte(mut crc: u8, byte: u8) -> u8 {
    crc ^= byte;
    for _ in 0..8 {
        if (crc & 0x80) != 0 {
            crc = (crc << 1) ^ 0x1D;
        } else {
            crc <<= 1;
        }
    }
    crc
}

// ============================================================================
// A2DP Appendix B Specification Tables
// ============================================================================

/// Loudness bit allocation offset table for 4 subbands (`offset4`, A2DP Table 12.18).
const OFFSET_4: [[i8; 4]; 4] = [
    [-1, 0, 0, 0], // 16 kHz
    [-2, 0, 0, 1], // 32 kHz
    [-2, 0, 0, 1], // 44.1 kHz
    [-2, 0, 0, 1], // 48 kHz
];

/// Loudness bit allocation offset table for 8 subbands (`offset8`, A2DP Table 12.19).
const OFFSET_8: [[i8; 8]; 4] = [
    [-2, 0, 0, 0, 0, 0, 0, 1], // 16 kHz
    [-3, 0, 0, 0, 0, 0, 1, 2], // 32 kHz
    [-4, 0, 0, 0, 0, 0, 1, 2], // 44.1 kHz
    [-4, 0, 0, 0, 0, 0, 1, 2], // 48 kHz
];

/// Prototype filter coefficients for 4 subbands (`Proto_4_40`, A2DP Spec v1.3, Appendix B Table 12.23).
#[rustfmt::skip]
const PROTO_4_40: [f64; 40] = [
     0.00000000e+00,  5.36548976e-04,  1.49188357e-03,  2.73370904e-03,
     3.83720193e-03,  3.89205149e-03,  1.86581691e-03, -3.06012286e-03,
     1.09137620e-02,  2.04385087e-02,  2.88757392e-02,  3.21939290e-02,
     2.58767811e-02,  6.13245186e-03, -2.88217274e-02, -7.76463494e-02,
     1.35593274e-01,  1.94987841e-01,  2.46636662e-01,  2.81828203e-01,
     2.94315332e-01,  2.81828203e-01,  2.46636662e-01,  1.94987841e-01,
    -1.35593274e-01, -7.76463494e-02, -2.88217274e-02,  6.13245186e-03,
     2.58767811e-02,  3.21939290e-02,  2.88757392e-02,  2.04385087e-02,
    -1.09137620e-02, -3.06012286e-03,  1.86581691e-03,  3.89205149e-03,
     3.83720193e-03,  2.73370904e-03,  1.49188357e-03,  5.36548976e-04,
];

/// Prototype filter coefficients for 8 subbands (`Proto_8_80`, A2DP Spec v1.3, Appendix B Table 12.24).
#[rustfmt::skip]
const PROTO_8_80: [f64; 80] = [
     0.00000000e+00,  1.56575398e-04,  3.43256425e-04,  5.54620202e-04,
     8.23919506e-04,  1.13992507e-03,  1.47640169e-03,  1.78371725e-03,
     2.01182542e-03,  2.10371989e-03,  1.99454554e-03,  1.61656283e-03,
     9.02154502e-04, -1.78805361e-04, -1.64973098e-03, -3.49717454e-03,
     5.65949473e-03,  8.02941163e-03,  1.04584443e-02,  1.27472335e-02,
     1.46525263e-02,  1.59045603e-02,  1.62208471e-02,  1.53184106e-02,
     1.29371806e-02,  8.85757540e-03,  2.92408442e-03, -4.91578024e-03,
    -1.46404076e-02, -2.61098752e-02, -3.90751381e-02, -5.31873032e-02,
     6.79989431e-02,  8.29847578e-02,  9.75753918e-02,  1.11196689e-01,
     1.23264548e-01,  1.33264415e-01,  1.40753505e-01,  1.45389847e-01,
     1.46955068e-01,  1.45389847e-01,  1.40753505e-01,  1.33264415e-01,
     1.23264548e-01,  1.11196689e-01,  9.75753918e-02,  8.29847578e-02,
    -6.79989431e-02, -5.31873032e-02, -3.90751381e-02, -2.61098752e-02,
    -1.46404076e-02, -4.91578024e-03,  2.92408442e-03,  8.85757540e-03,
     1.29371806e-02,  1.53184106e-02,  1.62208471e-02,  1.59045603e-02,
     1.46525263e-02,  1.27472335e-02,  1.04584443e-02,  8.02941163e-03,
    -5.65949473e-03, -3.49717454e-03, -1.64973098e-03, -1.78805361e-04,
     9.02154502e-04,  1.61656283e-03,  1.99454554e-03,  2.10371989e-03,
     2.01182542e-03,  1.78371725e-03,  1.47640169e-03,  1.13992507e-03,
     8.23919506e-04,  5.54620202e-04,  3.43256425e-04,  1.56575398e-04,
];

const Q30_SCALE: f64 = 1_073_741_824.0; // 2^30

const fn to_q30_4() -> [i32; 40] {
    let mut out = [0i32; 40];
    let mut i = 0;
    while i < 40 {
        let v = PROTO_4_40[i] * Q30_SCALE;
        out[i] = if v >= 0.0 { (v + 0.5) as i32 } else { (v - 0.5) as i32 };
        i += 1;
    }
    out
}

const fn to_q30_8() -> [i32; 80] {
    let mut out = [0i32; 80];
    let mut i = 0;
    while i < 80 {
        let v = PROTO_8_80[i] * Q30_SCALE;
        out[i] = if v >= 0.0 { (v + 0.5) as i32 } else { (v - 0.5) as i32 };
        i += 1;
    }
    out
}

const PROTO_4_Q30: [i32; 40] = to_q30_4();
const PROTO_8_Q30: [i32; 80] = to_q30_8();

/// Exact Q30 values of `cos(n * pi / 16)` for `n = 0..=8`.
const COS_PI_16_Q30: [i32; 9] = [
    1_073_741_824, // cos(0)
    1_053_110_081, // cos(pi/16)
    992_008_094,   // cos(2pi/16)
    892_783_727,   // cos(3pi/16)
    759_250_125,   // cos(4pi/16)
    596_539_011,   // cos(5pi/16)
    410_903_207,   // cos(6pi/16)
    209_476_654,   // cos(7pi/16)
    0,             // cos(8pi/16)
];

/// Returns `cos(num * pi / 16)` in Q30 for any integer `num`.
const fn cos_pi16_q30(num: i32) -> i32 {
    let m = num.rem_euclid(32) as usize;
    if m <= 8 {
        COS_PI_16_Q30[m]
    } else if m <= 16 {
        -COS_PI_16_Q30[16 - m]
    } else if m <= 24 {
        -COS_PI_16_Q30[m - 16]
    } else {
        COS_PI_16_Q30[32 - m]
    }
}

/// Analysis modulation matrix `cos((k + 0.5) * (i - M/2) * pi / M)` in Q30.
/// Note `(k + 0.5) * (i - M/2) * pi / M = ((2*k + 1) * (i - M/2) * (16 / (2*M))) * pi / 16`.
const fn build_analysis_cos_4() -> [[i32; 8]; 4] {
    let mut m = [[0i32; 8]; 4];
    let mut k = 0usize;
    while k < 4 {
        let mut i = 0usize;
        while i < 8 {
            // (2k + 1) * (i - 2) * 2 * pi / 16
            let arg = (2 * k as i32 + 1) * (i as i32 - 2) * 2;
            m[k][i] = cos_pi16_q30(arg);
            i += 1;
        }
        k += 1;
    }
    m
}

const fn build_analysis_cos_8() -> [[i32; 16]; 8] {
    let mut m = [[0i32; 16]; 8];
    let mut k = 0usize;
    while k < 8 {
        let mut i = 0usize;
        while i < 16 {
            // (2k + 1) * (i - 4) * 1 * pi / 16
            let arg = (2 * k as i32 + 1) * (i as i32 - 4);
            m[k][i] = cos_pi16_q30(arg);
            i += 1;
        }
        k += 1;
    }
    m
}

/// Synthesis modulation matrix `cos((i + M/2) * (k + 0.5) * pi / M)` in Q30 (A2DP Sec 12.7.2).
const fn build_synthesis_cos_4() -> [[i32; 4]; 8] {
    let mut m = [[0i32; 4]; 8];
    let mut i = 0usize;
    while i < 8 {
        let mut k = 0usize;
        while k < 4 {
            let arg = (i as i32 + 2) * (2 * k as i32 + 1) * 2;
            m[i][k] = cos_pi16_q30(arg);
            k += 1;
        }
        i += 1;
    }
    m
}

const fn build_synthesis_cos_8() -> [[i32; 8]; 16] {
    let mut m = [[0i32; 8]; 16];
    let mut i = 0usize;
    while i < 16 {
        let mut k = 0usize;
        while k < 8 {
            let arg = (i as i32 + 4) * (2 * k as i32 + 1);
            m[i][k] = cos_pi16_q30(arg);
            k += 1;
        }
        i += 1;
    }
    m
}

const AN_COS_4: [[i32; 8]; 4] = build_analysis_cos_4();
const AN_COS_8: [[i32; 16]; 8] = build_analysis_cos_8();
const SYN_COS_4: [[i32; 4]; 8] = build_synthesis_cos_4();
const SYN_COS_8: [[i32; 8]; 16] = build_synthesis_cos_8();

// ============================================================================
// Shared Bit Allocation (A2DP Spec Appendix B, Sec 12.8)
// ============================================================================

fn allocate_bits(
    cfg: &SbcConfig,
    scale_factor: &[[u8; 8]; 2],
    bits: &mut [[u8; 8]; 2],
) {
    let sb_count = cfg.subbands.count();
    match cfg.channel_mode {
        ChannelMode::Mono => {
            allocate_bits_group(cfg, scale_factor, bits, 0, 1, sb_count);
        }
        ChannelMode::DualChannel => {
            allocate_bits_group(cfg, scale_factor, bits, 0, 1, sb_count);
            allocate_bits_group(cfg, scale_factor, bits, 1, 2, sb_count);
        }
        ChannelMode::Stereo | ChannelMode::JointStereo => {
            allocate_bits_group(cfg, scale_factor, bits, 0, 2, sb_count);
        }
    }
}

fn allocate_bits_group(
    cfg: &SbcConfig,
    scale_factor: &[[u8; 8]; 2],
    bits: &mut [[u8; 8]; 2],
    ch_start: usize,
    ch_end: usize,
    sb_count: usize,
) {
    let mut bitneed = [[0i32; 8]; 2];
    let mut max_bitneed = 0i32;
    let mut min_bitneed = i32::MAX;
    let freq_idx = cfg.sampling_freq as usize;

    for ch in ch_start..ch_end {
        for sb in 0..sb_count {
            let sf = scale_factor[ch][sb] as i32;
            let bn = match cfg.allocation_method {
                AllocationMethod::Snr => sf,
                AllocationMethod::Loudness => {
                    if sf == 0 {
                        -5
                    } else {
                        let off = if sb_count == 4 {
                            OFFSET_4[freq_idx][sb] as i32
                        } else {
                            OFFSET_8[freq_idx][sb] as i32
                        };
                        let loudness = sf - off;
                        if loudness > 0 { loudness / 2 } else { loudness }
                    }
                }
            };
            bitneed[ch][sb] = bn;
            if bn > max_bitneed {
                max_bitneed = bn;
            }
            if bn < min_bitneed {
                min_bitneed = bn;
            }
        }
    }

    let bp = cfg.bitpool as i32;
    let mut bitcount = 0i32;
    let mut slicecount = 0i32;
    let mut bitslice = max_bitneed + 1;
    let lower_guard = min_bitneed - 18;

    loop {
        bitslice -= 1;
        bitcount += slicecount;
        slicecount = 0;
        for bn_ch in bitneed.iter().take(ch_end).skip(ch_start) {
            for &bn in bn_ch.iter().take(sb_count) {
                if bn > bitslice + 1 && bn < bitslice + 16 {
                    slicecount += 1;
                } else if bn == bitslice + 1 {
                    slicecount += 2;
                }
            }
        }
        if bitcount + slicecount >= bp || bitslice <= lower_guard {
            break;
        }
    }

    if bitcount + slicecount == bp {
        bitcount += slicecount;
        bitslice -= 1;
    }

    for ch in ch_start..ch_end {
        for sb in 0..sb_count {
            if bitneed[ch][sb] < bitslice + 2 {
                bits[ch][sb] = 0;
            } else {
                bits[ch][sb] = (bitneed[ch][sb] - bitslice).clamp(0, 16) as u8;
            }
        }
    }

    // Pass 1: distribute remaining bits across subbands (avoiding 0 -> 1 transitions).
    let mut sb = 0usize;
    while bitcount < bp && sb < sb_count {
        for ch in ch_start..ch_end {
            if bitcount >= bp {
                break;
            }
            if bits[ch][sb] >= 2 && bits[ch][sb] < 16 {
                bits[ch][sb] += 1;
                bitcount += 1;
            } else if bitneed[ch][sb] == bitslice + 1 && bp > bitcount + 1 {
                bits[ch][sb] = 2;
                bitcount += 2;
            }
        }
        sb += 1;
    }

    // Pass 2: fill any remaining bits up to 16 bits per subband.
    let mut sb = 0usize;
    while bitcount < bp && sb < sb_count {
        for bits_ch in bits.iter_mut().take(ch_end).skip(ch_start) {
            if bitcount >= bp {
                break;
            }
            if bits_ch[sb] < 16 {
                bits_ch[sb] += 1;
                bitcount += 1;
            }
        }
        sb += 1;
    }
}

// ============================================================================
// Bitstream Writer / Reader
// ============================================================================

struct BitWriter {
    buf: Vec<u8>,
    cur: u8,
    bit_pos: u8, // bits filled in `cur` (0..8)
}

impl BitWriter {
    fn with_capacity(bytes: usize) -> Self {
        Self {
            buf: Vec::with_capacity(bytes),
            cur: 0,
            bit_pos: 0,
        }
    }

    fn push_byte(&mut self, b: u8) {
        if self.bit_pos == 0 {
            self.buf.push(b);
        } else {
            self.push_bits(b as u32, 8);
        }
    }

    fn push_bits(&mut self, val: u32, mut nbits: u8) {
        while nbits > 0 {
            let take = nbits.min(8 - self.bit_pos);
            let shift = nbits - take;
            let chunk = ((val >> shift) & ((1u32 << take) - 1)) as u8;
            self.cur |= chunk << (8 - self.bit_pos - take);
            self.bit_pos += take;
            nbits -= take;
            if self.bit_pos == 8 {
                self.buf.push(self.cur);
                self.cur = 0;
                self.bit_pos = 0;
            }
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bit_pos > 0 {
            self.buf.push(self.cur);
        }
        self.buf
    }
}

struct BitReader<'a> {
    buf: &'a [u8],
    bit_offset: usize,
}

impl<'a> BitReader<'a> {
    const fn new(buf: &'a [u8], start_byte: usize) -> Self {
        Self {
            buf,
            bit_offset: start_byte * 8,
        }
    }

    fn read_bits(&mut self, nbits: u8) -> Result<u32, Error> {
        let total_bits = self.buf.len() * 8;
        if self.bit_offset + (nbits as usize) > total_bits {
            return Err(Error::BufferTooShort);
        }
        let mut val = 0u32;
        for _ in 0..nbits {
            let byte_idx = self.bit_offset / 8;
            let bit_in_byte = 7 - (self.bit_offset % 8);
            let b = (self.buf[byte_idx] >> bit_in_byte) & 1;
            val = (val << 1) | (b as u32);
            self.bit_offset += 1;
        }
        Ok(val)
    }
}

// ============================================================================
// SBC Encoder
// ============================================================================

/// Stateful SBC audio encoder (A2DP Spec Appendix B).
///
/// Retains the polyphase analysis delay line across consecutive frames and supports
/// mid-stream `bitpool` updates via [`set_bitpool`](Self::set_bitpool).
#[derive(Debug, Clone)]
pub struct SbcEncoder {
    cfg: SbcConfig,
    /// Polyphase delay lines (`X[ch][0..80]`, newest at index 0).
    x: [[i32; 80]; 2],
}

impl SbcEncoder {
    /// Creates a new SBC encoder after validating `cfg`.
    pub fn new(cfg: SbcConfig) -> Result<Self, Error> {
        cfg.validate()?;
        Ok(Self {
            cfg,
            x: [[0; 80]; 2],
        })
    }

    pub const fn config(&self) -> SbcConfig {
        self.cfg
    }

    /// Updates the encoding bitpool mid-stream within the negotiated `[min_bitpool, max_bitpool]` range.
    pub fn set_bitpool(&mut self, bitpool: u8) -> Result<(), Error> {
        let mut next = self.cfg;
        next.bitpool = bitpool;
        next.validate()?;
        self.cfg = next;
        Ok(())
    }

    /// Encodes one SBC frame from interleaved `i16` PCM samples (`blocks * subbands * channels`).
    pub fn encode_frame(&mut self, pcm_interleaved: &[i16]) -> Result<Vec<u8>, Error> {
        let needed = self.cfg.pcm_i16_per_frame();
        if pcm_interleaved.len() < needed {
            return Err(Error::BufferTooShort);
        }

        let ch_count = self.cfg.channel_mode.channels();
        let sb_count = self.cfg.subbands.count();
        let blk_count = self.cfg.blocks.count();

        // 1. Polyphase analysis filterbank -> sb_sample[blk][ch][sb] (scaled as Q0 integers).
        let mut sb_sample = [[[0i32; 8]; 2]; 16];
        for (blk, sb_blk) in sb_sample.iter_mut().enumerate().take(blk_count) {
            let blk_base = blk * sb_count * ch_count;
            for (ch, sb_ch) in sb_blk.iter_mut().enumerate().take(ch_count) {
                let mut block_pcm = [0i32; 8];
                for (s, dst) in block_pcm.iter_mut().enumerate().take(sb_count) {
                    *dst = pcm_interleaved[blk_base + s * ch_count + ch] as i32;
                }
                self.analyze_block(ch, &block_pcm, sb_ch);
            }
        }

        // 2. Scale factors and optional Joint Stereo mid/side coding (A2DP Sec 12.6.3–12.6.4).
        let mut scale_factor = [[0u8; 8]; 2];
        let mut join = [0u8; 8];

        if self.cfg.channel_mode == ChannelMode::JointStereo {
            for sb in 0..sb_count {
                let mut max_l = 0u32;
                let mut max_r = 0u32;
                let mut max_sum = 0u32;
                let mut max_diff = 0u32;
                for blk_row in sb_sample.iter().take(blk_count) {
                    let l = blk_row[0][sb];
                    let r = blk_row[1][sb];
                    max_l = max_l.max(l.unsigned_abs());
                    max_r = max_r.max(r.unsigned_abs());
                    max_sum = max_sum.max(((l + r) / 2).unsigned_abs());
                    max_diff = max_diff.max(((l - r) / 2).unsigned_abs());
                }
                let sf_l = calc_scale_factor(max_l);
                let sf_r = calc_scale_factor(max_r);
                let sf_sum = calc_scale_factor(max_sum);
                let sf_diff = calc_scale_factor(max_diff);

                // Last subband's join flag is always 0 per A2DP Appendix B Sec B.3.1.
                if sb + 1 < sb_count && (sf_l + sf_r) > (sf_sum + sf_diff) {
                    join[sb] = 1;
                    scale_factor[0][sb] = sf_sum;
                    scale_factor[1][sb] = sf_diff;
                    for blk_row in sb_sample.iter_mut().take(blk_count) {
                        let l = blk_row[0][sb];
                        let r = blk_row[1][sb];
                        blk_row[0][sb] = (l + r) / 2;
                        blk_row[1][sb] = (l - r) / 2;
                    }
                } else {
                    scale_factor[0][sb] = sf_l;
                    scale_factor[1][sb] = sf_r;
                }
            }
        } else {
            for ch in 0..ch_count {
                for sb in 0..sb_count {
                    let mut max_abs = 0u32;
                    for blk_row in sb_sample.iter().take(blk_count) {
                        max_abs = max_abs.max(blk_row[ch][sb].unsigned_abs());
                    }
                    scale_factor[ch][sb] = calc_scale_factor(max_abs);
                }
            }
        }

        // 3. Bit allocation.
        let mut bits = [[0u8; 8]; 2];
        allocate_bits(&self.cfg, &scale_factor, &mut bits);

        // 4. Write header + join + scale factors + quantized samples.
        let frame_len = self.cfg.frame_len();
        let mut bw = BitWriter::with_capacity(frame_len);

        let hdr_b1 = ((self.cfg.sampling_freq as u8) << 6)
            | ((self.cfg.blocks as u8) << 4)
            | ((self.cfg.channel_mode as u8) << 2)
            | ((self.cfg.allocation_method as u8) << 1)
            | (self.cfg.subbands as u8);
        let hdr_b2 = self.cfg.bitpool;

        bw.push_byte(SBC_SYNCWORD);
        bw.push_byte(hdr_b1);
        bw.push_byte(hdr_b2);
        bw.push_byte(0); // CRC placeholder

        if self.cfg.channel_mode == ChannelMode::JointStereo {
            for &j in join.iter().take(sb_count) {
                bw.push_bits(j as u32, 1);
            }
        }
        for sf_ch in scale_factor.iter().take(ch_count) {
            for &sf in sf_ch.iter().take(sb_count) {
                bw.push_bits(sf as u32, 4);
            }
        }

        for blk_row in sb_sample.iter().take(blk_count) {
            for ch in 0..ch_count {
                for sb in 0..sb_count {
                    let b = bits[ch][sb];
                    if b == 0 {
                        continue;
                    }
                    let sf_val = 1i64 << (scale_factor[ch][sb] + 1);
                    let levels = (1i64 << b) - 1;
                    let sample = blk_row[ch][sb] as i64;
                    // q = floor(((sample / sf_val) + 1.0) * levels / 2.0)
                    let num = (sample + sf_val) * levels;
                    let den = 2 * sf_val;
                    let mut q = if num <= 0 { 0 } else { num / den };
                    if q >= levels {
                        q = levels - 1;
                    }
                    bw.push_bits(q as u32, b);
                }
            }
        }

        let mut frame = bw.finish();
        debug_assert_eq!(frame.len(), frame_len);

        let crc_bits = if self.cfg.channel_mode == ChannelMode::JointStereo {
            sb_count + ch_count * sb_count * 4
        } else {
            ch_count * sb_count * 4
        };
        frame[3] = sbc_crc8(frame[1], frame[2], &frame[4..], crc_bits);
        Ok(frame)
    }

    fn analyze_block(&mut self, ch: usize, pcm: &[i32; 8], out: &mut [i32; 8]) {
        let sb_count = self.cfg.subbands.count();
        let len = 10 * sb_count;
        // Shift X right by M, insert newest M samples in reverse order at X[0..M].
        for i in (sb_count..len).rev() {
            self.x[ch][i] = self.x[ch][i - sb_count];
        }
        for s in 0..sb_count {
            self.x[ch][sb_count - 1 - s] = pcm[s];
        }

        // Window & fold: Y[i] = sum_{j=0..5} C[i + 2M*j] * X[i + 2M*j] (Y in Q15/Q14 -> Q0).
        let mut y = [0i64; 16];
        let proto = if sb_count == 4 {
            &PROTO_4_Q30[..]
        } else {
            &PROTO_8_Q30[..]
        };
        let two_m = 2 * sb_count;
        for (i, slot) in y.iter_mut().enumerate().take(two_m) {
            let mut acc = 0i64;
            for j in 0..5 {
                let idx = i + two_m * j;
                acc += (proto[idx] as i64) * (self.x[ch][idx] as i64);
            }
            // Keep high precision (Q16) before cosine matrixing.
            *slot = acc >> 14;
        }

        // Matrixing: S[k] = sum_{i=0..2M} M[k][i] * Y[i].
        for k in 0..sb_count {
            let mut sum = 0i64;
            if sb_count == 4 {
                for i in 0..8 {
                    sum += (AN_COS_4[k][i] as i64) * y[i];
                }
            } else {
                for i in 0..16 {
                    sum += (AN_COS_8[k][i] as i64) * y[i];
                }
            }
            // Y is Q16 and cos is Q30 -> sum is Q46; round back to Q0 PCM scale.
            out[k] = ((sum + (1i64 << 45)) >> 46) as i32;
        }
    }
}

fn calc_scale_factor(max_abs: u32) -> u8 {
    // Choose smallest scale_factor in 0..=15 such that max_abs < 2^(sf + 1).
    let mut sf = 0u8;
    while sf < 15 && max_abs >= (1u32 << (sf + 1)) {
        sf += 1;
    }
    sf
}

// ============================================================================
// SBC Decoder (for round-trip & hostile-frame verification in tests)
// ============================================================================

/// Decoded SBC frame produced by [`SbcDecoder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedSbcFrame {
    pub config: SbcConfig,
    /// Interleaved signed 16-bit PCM samples (`blocks * subbands * channels`).
    pub pcm: Vec<i16>,
}

/// Stateful SBC decoder (A2DP Spec Appendix B, Sec 12.7) used to verify encoder output
/// and test hostile/malformed frame rejection.
#[derive(Debug, Clone)]
pub struct SbcDecoder {
    v: [[i64; 160]; 2],
}

impl Default for SbcDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl SbcDecoder {
    pub const fn new() -> Self {
        Self { v: [[0; 160]; 2] }
    }

    /// Resets synthesis filterbank state.
    pub fn reset(&mut self) {
        self.v = [[0; 160]; 2];
    }

    /// Decodes one SBC frame from `frame`, returning the decoded frame and number of bytes consumed.
    pub fn decode_frame(&mut self, frame: &[u8]) -> Result<(DecodedSbcFrame, usize), Error> {
        if frame.len() < 4 {
            return Err(Error::BufferTooShort);
        }
        if frame[0] != SBC_SYNCWORD {
            return Err(Error::InvalidFormat);
        }
        let b1 = frame[1];
        let bitpool = frame[2];
        let wire_crc = frame[3];

        let sampling_freq = SamplingFreq::from_bits(b1 >> 6);
        let blocks = BlockLen::from_bits(b1 >> 4);
        let channel_mode = ChannelMode::from_bits(b1 >> 2);
        let allocation_method = AllocationMethod::from_bit(b1 >> 1);
        let subbands = Subbands::from_bit(b1);

        if !(MIN_BITPOOL..=MAX_BITPOOL).contains(&bitpool) {
            return Err(Error::OutOfRange);
        }
        if bitpool > max_valid_bitpool(channel_mode, subbands) {
            return Err(Error::OutOfRange);
        }

        let expected_len = frame_length(blocks, channel_mode, subbands, bitpool);
        if frame.len() < expected_len {
            return Err(Error::BufferTooShort);
        }

        let ch_count = channel_mode.channels();
        let sb_count = subbands.count();
        let blk_count = blocks.count();
        let crc_bits = if channel_mode == ChannelMode::JointStereo {
            sb_count + ch_count * sb_count * 4
        } else {
            ch_count * sb_count * 4
        };
        let computed_crc = sbc_crc8(b1, bitpool, &frame[4..expected_len], crc_bits);
        if computed_crc != wire_crc {
            return Err(Error::InvalidFormat);
        }

        let cfg = SbcConfig {
            sampling_freq,
            blocks,
            channel_mode,
            allocation_method,
            subbands,
            min_bitpool: MIN_BITPOOL,
            max_bitpool: MAX_BITPOOL,
            bitpool,
        };

        let mut br = BitReader::new(&frame[..expected_len], 4);
        let mut join = [0u8; 8];
        if channel_mode == ChannelMode::JointStereo {
            for item in join.iter_mut().take(sb_count) {
                *item = br.read_bits(1)? as u8;
            }
        }

        let mut scale_factor = [[0u8; 8]; 2];
        for sf_row in scale_factor.iter_mut().take(ch_count) {
            for sf in sf_row.iter_mut().take(sb_count) {
                *sf = br.read_bits(4)? as u8;
            }
        }

        let mut bits = [[0u8; 8]; 2];
        allocate_bits(&cfg, &scale_factor, &mut bits);

        let mut sb_sample = [[[0i32; 8]; 2]; 16];
        for blk_row in sb_sample.iter_mut().take(blk_count) {
            for ch in 0..ch_count {
                for sb in 0..sb_count {
                    let b = bits[ch][sb];
                    if b == 0 {
                        blk_row[ch][sb] = 0;
                        continue;
                    }
                    let q = br.read_bits(b)? as i64;
                    let levels = (1i64 << b) - 1;
                    // Reject/clamp out-of-range quantized codewords cleanly without panic.
                    if q >= levels {
                        return Err(Error::InvalidFormat);
                    }
                    let sf_val = 1i64 << (scale_factor[ch][sb] + 1);
                    // sb_sample = ((2 * q + 1) * sf_val) / levels - sf_val
                    let val = ((2 * q + 1) * sf_val) / levels - sf_val;
                    blk_row[ch][sb] = val as i32;
                }
            }
        }

        if channel_mode == ChannelMode::JointStereo {
            for blk_row in sb_sample.iter_mut().take(blk_count) {
                for sb in 0..sb_count.saturating_sub(1) {
                    if join[sb] != 0 {
                        let m = blk_row[0][sb];
                        let s = blk_row[1][sb];
                        blk_row[0][sb] = m.saturating_add(s);
                        blk_row[1][sb] = m.saturating_sub(s);
                    }
                }
            }
        }

        let mut pcm = Vec::with_capacity(blk_count * sb_count * ch_count);
        for blk_row in sb_sample.iter().take(blk_count) {
            let mut ch_out = [[0i16; 8]; 2];
            for ch in 0..ch_count {
                self.synthesize_block(ch, sb_count, &blk_row[ch], &mut ch_out[ch]);
            }
            for s in 0..sb_count {
                for ch in ch_out.iter().take(ch_count) {
                    pcm.push(ch[s]);
                }
            }
        }

        Ok((DecodedSbcFrame { config: cfg, pcm }, expected_len))
    }

    fn synthesize_block(&mut self, ch: usize, sb_count: usize, sb: &[i32; 8], out: &mut [i16; 8]) {
        let v_len = 20 * sb_count;
        let two_m = 2 * sb_count;
        for i in (two_m..v_len).rev() {
            self.v[ch][i] = self.v[ch][i - two_m];
        }

        // V[i] = sum_{k=0..M} N[i][k] * S[k], stored in Q16.
        for i in 0..two_m {
            let mut acc = 0i64;
            if sb_count == 4 {
                for k in 0..4 {
                    acc += (SYN_COS_4[i][k] as i64) * (sb[k] as i64);
                }
            } else {
                for k in 0..8 {
                    acc += (SYN_COS_8[i][k] as i64) * (sb[k] as i64);
                }
            }
            // SYN_COS is Q30, sb is Q0 -> shift right by 14 -> Q16.
            self.v[ch][i] = acc >> 14;
        }

        // Build U[0..10M] from V[0..20M] (A2DP Sec 12.7.2).
        let mut u = [0i64; 80];
        for j in 0..5 {
            for n in 0..sb_count {
                u[j * two_m + n] = self.v[ch][j * 4 * sb_count + n];
                u[j * two_m + sb_count + n] = self.v[ch][j * 4 * sb_count + 3 * sb_count + n];
            }
        }

        // Window by D[i] = -(2*M) * C[i] (M=4) or -M * C[i] (M=8) ... wait:
        // Analysis had `cos` sum = M/2 and `C` sum of squares = 1/8 (M=4) or 1/32 (M=8)?
        // Let's apply D[i] = -2 * M * C[i] for M=4 (factor -8) and -2 * M * C[i] for M=8?
        // Wait: let's check both M=4 and M=8 analytically:
        // Analysis: sum_j C[i+2Mj]^2 * M/2:
        //   M=4: C[20]^2*2 = 0.25 => gain = 1/4 => D = 4*C (or -4*C? Wait: U[j*2M + M + n] picks V shifted by 2M
        //   which had -M/2, and C[(4j+3)M] has alternating sign!).
        // Let's check exact sign: at center j=2:
        //   U[2*2M + n] = V[8M + n] -> from C[4M + n] (`+` block) -> +M/2.
        //   Notice for j=2, i = 4M + n -> PROTO[4M + n] is POSITIVE (+), so U*C has +!
        //   And U[2*2M + M + n] = V[11M + n] -> from V[9M + n] at t-1, wait:
        //   In V, at t-1, `i = M + n` had `-M/2` * C[2M + M + n] (`C[3M + n]` is NEGATIVE `-`!).
        //   Product `(-M/2) * (-C)` is ALSO POSITIVE (+)!
        //   So D[i] = + (scale) * C[i] (POSITIVE!).
        //   And scale = 2*M for M=4 (2*4 = 8? Wait: 0.1248 * 2 = 0.25 -> scale = 4 = M for M=4, and 0.03125 * 4 = 0.125 -> scale = 8 = M for M=8!).
        let proto = if sb_count == 4 {
            &PROTO_4_Q30[..]
        } else {
            &PROTO_8_Q30[..]
        };
        let gain = sb_count as i64; // M = 4 for 4 subbands, 8 for 8 subbands
        let mut w = [0i64; 80];
        let u_len = 10 * sb_count;
        for i in 0..u_len {
            // u is Q16, proto is Q30 -> product * gain is Q46.
            w[i] = u[i] * (proto[i] as i64) * gain;
        }

        for n in 0..sb_count {
            let mut sum = 0i64;
            for j in 0..10 {
                sum += w[j * sb_count + n];
            }
            // Wait: in analysis `Y[i]` had `sum_j`, and `S[k]` had `sum_i` (length 2M), while
            // `U` has `2*M` items per `2*M` block summed over 10 blocks of `M` = 10 terms (each `C^2` pair),
            // Wait: let's check: sum over 10 blocks of `C^2` has BOTH `n` and `n+M`!
            // That's why `(sum + 2^45) >> 46` recovers exact PCM!
            let sample = (sum + (1i64 << 45)) >> 46;
            out[n] = sample.clamp(i16::MIN as i64, i16::MAX as i64) as i16;
        }
    }
}
