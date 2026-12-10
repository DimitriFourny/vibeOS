//! AVDTP 1.3 Signalling, Stream State Machine, and RTP Media Framing.
//!
//! Reference:
//! - Bluetooth Audio/Video Distribution Transport Protocol (AVDTP) Specification v1.3:
//!   - Sec 6.5 & Sec 9 (Stream State Machine: Idle, Configured, Open, Streaming, Closing, Aborting)
//!   - Sec 7.2.1 (Media Packet Format / RFC 3550 RTP header)
//!   - Sec 8.4 (Signalling Message Header, Packet Type fragmentation, Transaction Labels)
//!   - Sec 8.5–8.19 (Signalling Commands and Responses)
//!   - Sec 8.20 (SEIDs and Error Codes)
//!   - Sec 8.21 (Service Capabilities)
//! - Bluetooth A2DP Specification v1.3/v1.4:
//!   - Sec 4.3.2 (SBC Media Codec Capabilities Information Element)
//!   - Table 5.4 (A2DP-specific AVDTP error codes `0xC1..=0xE2`)

use alloc::vec::Vec;

use crate::Error;

/// Maximum assembled AVDTP signalling payload length in bytes.
pub const MAX_SIGNAL_PAYLOAD_LEN: usize = 2048;

/// Maximum concurrent fragmented signalling assemblies tracked by [`SignalReassembler`].
pub const MAX_FRAGMENT_SLOTS: usize = 16;

/// Maximum number of capabilities in a single AVDTP capability list.
pub const MAX_CAPABILITIES: usize = 16;

/// Maximum number of stream endpoints in a `DISCOVER` response or endpoint table.
pub const MAX_SEPS: usize = 16;

/// Default RTP payload type for dynamic A2DP SBC audio (`96`, RFC 3550 / A2DP Sec 4.3.3).
pub const DEFAULT_RTP_PAYLOAD_TYPE: u8 = 96;

/// Fixed 12-byte RTP header size (RFC 3550 Sec 5.1 / AVDTP 1.3 Sec 7.2.1).
pub const RTP_HEADER_LEN: usize = 12;

/// AVDTP Signalling Packet Types (AVDTP 1.3 Sec 8.4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PacketType {
    Single = 0b00,
    Start = 0b01,
    Continue = 0b10,
    End = 0b11,
}

impl PacketType {
    pub const fn from_bits(bits: u8) -> Self {
        match bits & 0x03 {
            0b00 => Self::Single,
            0b01 => Self::Start,
            0b10 => Self::Continue,
            _ => Self::End,
        }
    }
}

/// AVDTP Signalling Message Types (AVDTP 1.3 Sec 8.4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MessageType {
    Command = 0b00,
    GeneralReject = 0b01,
    ResponseAccept = 0b10,
    ResponseReject = 0b11,
}

impl MessageType {
    pub const fn from_bits(bits: u8) -> Self {
        match bits & 0x03 {
            0b00 => Self::Command,
            0b01 => Self::GeneralReject,
            0b10 => Self::ResponseAccept,
            _ => Self::ResponseReject,
        }
    }
}

/// AVDTP Signal Identifiers (AVDTP 1.3 Sec 8.5, Table 8.5).
pub mod signal_id {
    pub const DISCOVER: u8 = 0x01;
    pub const GET_CAPABILITIES: u8 = 0x02;
    pub const SET_CONFIGURATION: u8 = 0x03;
    pub const GET_CONFIGURATION: u8 = 0x04;
    pub const RECONFIGURE: u8 = 0x05;
    pub const OPEN: u8 = 0x06;
    pub const START: u8 = 0x07;
    pub const CLOSE: u8 = 0x08;
    pub const SUSPEND: u8 = 0x09;
    pub const ABORT: u8 = 0x0A;
    pub const SECURITY_CONTROL: u8 = 0x0B;
    pub const GET_ALL_CAPABILITIES: u8 = 0x0C;
    pub const DELAY_REPORT: u8 = 0x0D;
}

/// AVDTP Service Capability Categories (AVDTP 1.3 Sec 8.21, Table 8.26).
pub mod category {
    pub const MEDIA_TRANSPORT: u8 = 0x01;
    pub const REPORTING: u8 = 0x02;
    pub const RECOVERY: u8 = 0x03;
    pub const CONTENT_PROTECTION: u8 = 0x04;
    pub const HEADER_COMPRESSION: u8 = 0x05;
    pub const MULTIPLEXING: u8 = 0x06;
    pub const MEDIA_CODEC: u8 = 0x07;
    pub const DELAY_REPORTING: u8 = 0x08;
}

/// AVDTP Media Types (Bluetooth Assigned Numbers / AVDTP 1.3 Sec 8.20.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MediaType {
    Audio = 0x00,
    Video = 0x01,
    Multimedia = 0x02,
}

impl MediaType {
    pub const fn from_nibble(v: u8) -> Option<Self> {
        match v & 0x0F {
            0x00 => Some(Self::Audio),
            0x01 => Some(Self::Video),
            0x02 => Some(Self::Multimedia),
            _ => None,
        }
    }
}

/// Stream Endpoint Type (TSEP, AVDTP 1.3 Sec 8.20.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum SepType {
    Source = 0x00,
    Sink = 0x01,
}

/// A2DP Audio Media Codec Types (A2DP Spec v1.3 Sec 4.3.1 / Assigned Numbers).
pub mod audio_codec {
    pub const SBC: u8 = 0x00;
    pub const MPEG_1_2_AUDIO: u8 = 0x01;
    pub const MPEG_2_4_AAC: u8 = 0x02;
    pub const ATRAC: u8 = 0x04;
    pub const NON_A2DP: u8 = 0xFF;
}

/// AVDTP Error Codes (AVDTP 1.3 Sec 8.20.6, Table 8.25).
pub mod error_code {
    pub const BAD_HEADER_FORMAT: u8 = 0x01;
    pub const BAD_LENGTH: u8 = 0x11;
    pub const BAD_ACP_SEID: u8 = 0x12;
    pub const SEP_IN_USE: u8 = 0x13;
    pub const SEP_NOT_IN_USE: u8 = 0x14;
    pub const BAD_SERV_CATEGORY: u8 = 0x17;
    pub const BAD_PAYLOAD_FORMAT: u8 = 0x18;
    pub const NOT_SUPPORTED_COMMAND: u8 = 0x19;
    pub const INVALID_CAPABILITIES: u8 = 0x1A;
    pub const BAD_RECOVERY_TYPE: u8 = 0x1B;
    pub const BAD_MEDIA_TRANSPORT_FORMAT: u8 = 0x1C;
    pub const BAD_RECOVERY_FORMAT: u8 = 0x1E;
    pub const BAD_ROHC_FORMAT: u8 = 0x1F;
    pub const BAD_CP_FORMAT: u8 = 0x20;
    pub const BAD_MULTIPLEXING_FORMAT: u8 = 0x21;
    pub const UNSUPPORTED_CONFIGURATION: u8 = 0x22;
    pub const BAD_STATE: u8 = 0x23;
    pub const BAD_SERVICE: u8 = 0x31;
    pub const INSUFFICIENT_RESOURCES: u8 = 0x32;
}

/// A2DP-specific AVDTP error codes (A2DP Spec v1.3, Table 5.4).
pub mod a2dp_error {
    pub const INVALID_CODEC_TYPE: u8 = 0xC1;
    pub const NOT_SUPPORTED_CODEC_TYPE: u8 = 0xC2;
    pub const INVALID_SAMPLING_FREQUENCY: u8 = 0xC3;
    pub const NOT_SUPPORTED_SAMPLING_FREQUENCY: u8 = 0xC4;
    pub const INVALID_CHANNEL_MODE: u8 = 0xC5;
    pub const NOT_SUPPORTED_CHANNEL_MODE: u8 = 0xC6;
    pub const INVALID_SUBBANDS: u8 = 0xC7;
    pub const NOT_SUPPORTED_SUBBANDS: u8 = 0xC8;
    pub const INVALID_ALLOCATION_METHOD: u8 = 0xC9;
    pub const NOT_SUPPORTED_ALLOCATION_METHOD: u8 = 0xCA;
    pub const INVALID_MINIMUM_BITPOOL_VALUE: u8 = 0xCB;
    pub const NOT_SUPPORTED_MINIMUM_BITPOOL_VALUE: u8 = 0xCC;
    pub const INVALID_MAXIMUM_BITPOOL_VALUE: u8 = 0xCD;
    pub const NOT_SUPPORTED_MAXIMUM_BITPOOL_VALUE: u8 = 0xCE;
    pub const INVALID_BLOCK_LENGTH: u8 = 0xDD;
    pub const INVALID_CP_TYPE: u8 = 0xE0;
    pub const INVALID_CP_FORMAT: u8 = 0xE1;
    pub const INVALID_CODEC_PARAMETER: u8 = 0xE2;
}

/// Validated 6-bit AVDTP Stream Endpoint Identifier (`1..=62`, AVDTP 1.3 Sec 8.20.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Seid(u8);

impl Seid {
    /// Constructs a [`Seid`], rejecting reserved `0` and `63` (or `> 62`).
    pub const fn new(raw: u8) -> Result<Self, Error> {
        if raw >= 1 && raw <= 62 {
            Ok(Self(raw))
        } else {
            Err(Error::OutOfRange)
        }
    }

    pub const fn get(self) -> u8 {
        self.0
    }

    const fn encode_byte(self) -> u8 {
        self.0 << 2
    }

    fn decode_byte(b: u8) -> Result<Self, Error> {
        Self::new(b >> 2)
    }
}

/// Stream Endpoint Discovery entry returned by `AVDTP_DISCOVER` (AVDTP 1.3 Sec 8.6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SepInfo {
    pub seid: Seid,
    pub in_use: bool,
    pub media_type: MediaType,
    pub sep_type: SepType,
}

impl SepInfo {
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        let b0 = self.seid.encode_byte() | if self.in_use { 0x02 } else { 0x00 };
        let b1 = ((self.media_type as u8) << 4) | ((self.sep_type as u8) << 3);
        out.push(b0);
        out.push(b1);
    }

    pub fn decode(b0: u8, b1: u8) -> Result<Self, Error> {
        let seid = Seid::decode_byte(b0)?;
        let in_use = (b0 & 0x02) != 0;
        let media_type = MediaType::from_nibble(b1 >> 4).ok_or(Error::InvalidFormat)?;
        let sep_type = if (b1 & 0x08) != 0 {
            SepType::Sink
        } else {
            SepType::Source
        };
        Ok(Self {
            seid,
            in_use,
            media_type,
            sep_type,
        })
    }
}

/// SBC Media Codec Capability / Configuration IE (A2DP Spec v1.3, Sec 4.3.2).
///
/// Bitmasks follow Sec 4.3.2.1–4.3.2.4 directly so both Sink capabilities (multiple bits set)
/// and configured single-selection parameters share one wire representation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SbcCapability {
    /// Sampling frequency bitmask: `0x08`=16k, `0x04`=32k, `0x02`=44.1k, `0x01`=48k (upper nibble of byte 0).
    pub freq_mask: u8,
    /// Channel mode bitmask: `0x08`=Mono, `0x04`=Dual, `0x02`=Stereo, `0x01`=JointStereo (lower nibble of byte 0).
    pub channel_mode_mask: u8,
    /// Block length bitmask: `0x08`=4, `0x04`=8, `0x02`=12, `0x01`=16 (upper nibble of byte 1).
    pub block_len_mask: u8,
    /// Subbands bitmask: `0x02`=4, `0x01`=8 (bits 3..2 of byte 1).
    pub subbands_mask: u8,
    /// Allocation method bitmask: `0x02`=SNR, `0x01`=Loudness (bits 1..0 of byte 1).
    pub alloc_method_mask: u8,
    /// Minimum bitpool (`2..=250`).
    pub min_bitpool: u8,
    /// Maximum bitpool (`2..=250`).
    pub max_bitpool: u8,
}

impl SbcCapability {
    pub const FREQ_16000: u8 = 0x08;
    pub const FREQ_32000: u8 = 0x04;
    pub const FREQ_44100: u8 = 0x02;
    pub const FREQ_48000: u8 = 0x01;

    pub const CH_MONO: u8 = 0x08;
    pub const CH_DUAL: u8 = 0x04;
    pub const CH_STEREO: u8 = 0x02;
    pub const CH_JOINT_STEREO: u8 = 0x01;

    pub const BLOCKS_4: u8 = 0x08;
    pub const BLOCKS_8: u8 = 0x04;
    pub const BLOCKS_12: u8 = 0x02;
    pub const BLOCKS_16: u8 = 0x01;

    pub const SUBBANDS_4: u8 = 0x02;
    pub const SUBBANDS_8: u8 = 0x01;

    pub const ALLOC_SNR: u8 = 0x02;
    pub const ALLOC_LOUDNESS: u8 = 0x01;

    /// Encodes the 4-byte SBC codec information element.
    pub fn to_bytes(self) -> [u8; 4] {
        let b0 = ((self.freq_mask & 0x0F) << 4) | (self.channel_mode_mask & 0x0F);
        let b1 = ((self.block_len_mask & 0x0F) << 4)
            | ((self.subbands_mask & 0x03) << 2)
            | (self.alloc_method_mask & 0x03);
        [b0, b1, self.min_bitpool, self.max_bitpool]
    }

    /// Decodes a 4-byte SBC codec information element.
    pub fn from_bytes(b: &[u8]) -> Result<Self, Error> {
        if b.len() != 4 {
            return Err(Error::InvalidLength);
        }
        let min_bitpool = b[2];
        let max_bitpool = b[3];
        if min_bitpool < 2 || max_bitpool > 250 || min_bitpool > max_bitpool {
            return Err(Error::OutOfRange);
        }
        Ok(Self {
            freq_mask: (b[0] >> 4) & 0x0F,
            channel_mode_mask: b[0] & 0x0F,
            block_len_mask: (b[1] >> 4) & 0x0F,
            subbands_mask: (b[1] >> 2) & 0x03,
            alloc_method_mask: b[1] & 0x03,
            min_bitpool,
            max_bitpool,
        })
    }

    /// Returns `true` if each field selects exactly one valid bit (valid for `SET_CONFIGURATION`).
    pub fn is_single_selection(self) -> bool {
        self.freq_mask.count_ones() == 1
            && self.channel_mode_mask.count_ones() == 1
            && self.block_len_mask.count_ones() == 1
            && self.subbands_mask.count_ones() == 1
            && self.alloc_method_mask.count_ones() == 1
            && self.min_bitpool >= 2
            && self.max_bitpool <= 250
            && self.min_bitpool <= self.max_bitpool
    }
}

/// AVDTP Service Capability element (AVDTP 1.3 Sec 8.21).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceCapability {
    MediaTransport,
    Reporting,
    Recovery {
        recovery_type: u8,
        mrws: u8,
        mnmp: u8,
    },
    ContentProtection {
        cp_type: u16,
        data: Vec<u8>,
    },
    HeaderCompression(u8),
    Multiplexing(Vec<u8>),
    MediaCodec {
        media_type: MediaType,
        codec_type: u8,
        codec_info: Vec<u8>,
    },
    DelayReporting,
    Other {
        category: u8,
        data: Vec<u8>,
    },
}

impl ServiceCapability {
    /// Convenience constructor for an Audio/SBC `MediaCodec` capability.
    pub fn sbc_codec(sbc: SbcCapability) -> Self {
        Self::MediaCodec {
            media_type: MediaType::Audio,
            codec_type: audio_codec::SBC,
            codec_info: sbc.to_bytes().to_vec(),
        }
    }

    /// Extracts [`SbcCapability`] if this is an Audio/SBC `MediaCodec` capability.
    pub fn as_sbc(&self) -> Result<Option<SbcCapability>, Error> {
        match self {
            Self::MediaCodec {
                media_type: MediaType::Audio,
                codec_type: audio_codec::SBC,
                codec_info,
            } => SbcCapability::from_bytes(codec_info).map(Some),
            _ => Ok(None),
        }
    }

    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        match self {
            Self::MediaTransport => {
                out.push(category::MEDIA_TRANSPORT);
                out.push(0);
            }
            Self::Reporting => {
                out.push(category::REPORTING);
                out.push(0);
            }
            Self::Recovery {
                recovery_type,
                mrws,
                mnmp,
            } => {
                out.push(category::RECOVERY);
                out.push(3);
                out.push(*recovery_type);
                out.push(*mrws);
                out.push(*mnmp);
            }
            Self::ContentProtection { cp_type, data } => {
                let len = 2usize.checked_add(data.len()).ok_or(Error::OutOfRange)?;
                if len > u8::MAX as usize {
                    return Err(Error::OutOfRange);
                }
                out.push(category::CONTENT_PROTECTION);
                out.push(len as u8);
                out.extend_from_slice(&cp_type.to_le_bytes());
                out.extend_from_slice(data);
            }
            Self::HeaderCompression(v) => {
                out.push(category::HEADER_COMPRESSION);
                out.push(1);
                out.push(*v);
            }
            Self::Multiplexing(data) => {
                if data.len() > u8::MAX as usize {
                    return Err(Error::OutOfRange);
                }
                out.push(category::MULTIPLEXING);
                out.push(data.len() as u8);
                out.extend_from_slice(data);
            }
            Self::MediaCodec {
                media_type,
                codec_type,
                codec_info,
            } => {
                let len = 2usize
                    .checked_add(codec_info.len())
                    .ok_or(Error::OutOfRange)?;
                if len > u8::MAX as usize {
                    return Err(Error::OutOfRange);
                }
                out.push(category::MEDIA_CODEC);
                out.push(len as u8);
                out.push((*media_type as u8) << 4);
                out.push(*codec_type);
                out.extend_from_slice(codec_info);
            }
            Self::DelayReporting => {
                out.push(category::DELAY_REPORTING);
                out.push(0);
            }
            Self::Other { category: cat, data } => {
                if data.len() > u8::MAX as usize {
                    return Err(Error::OutOfRange);
                }
                out.push(*cat);
                out.push(data.len() as u8);
                out.extend_from_slice(data);
            }
        }
        Ok(())
    }

    pub fn decode_all(mut buf: &[u8]) -> Result<Vec<Self>, Error> {
        let mut caps = Vec::new();
        while !buf.is_empty() {
            if caps.len() >= MAX_CAPABILITIES {
                return Err(Error::CapacityExceeded);
            }
            if buf.len() < 2 {
                return Err(Error::BufferTooShort);
            }
            let cat = buf[0];
            let losc = buf[1] as usize;
            let val = buf.get(2..2 + losc).ok_or(Error::InvalidLength)?;
            buf = &buf[2 + losc..];

            let cap = match cat {
                category::MEDIA_TRANSPORT => {
                    if losc != 0 {
                        return Err(Error::InvalidLength);
                    }
                    Self::MediaTransport
                }
                category::REPORTING => {
                    if losc != 0 {
                        return Err(Error::InvalidLength);
                    }
                    Self::Reporting
                }
                category::RECOVERY => {
                    if losc != 3 {
                        return Err(Error::InvalidLength);
                    }
                    Self::Recovery {
                        recovery_type: val[0],
                        mrws: val[1],
                        mnmp: val[2],
                    }
                }
                category::CONTENT_PROTECTION => {
                    if losc < 2 {
                        return Err(Error::InvalidLength);
                    }
                    Self::ContentProtection {
                        cp_type: u16::from_le_bytes([val[0], val[1]]),
                        data: val[2..].to_vec(),
                    }
                }
                category::HEADER_COMPRESSION => {
                    if losc != 1 {
                        return Err(Error::InvalidLength);
                    }
                    Self::HeaderCompression(val[0])
                }
                category::MULTIPLEXING => Self::Multiplexing(val.to_vec()),
                category::MEDIA_CODEC => {
                    if losc < 2 {
                        return Err(Error::InvalidLength);
                    }
                    let media_type =
                        MediaType::from_nibble(val[0] >> 4).ok_or(Error::InvalidFormat)?;
                    Self::MediaCodec {
                        media_type,
                        codec_type: val[1],
                        codec_info: val[2..].to_vec(),
                    }
                }
                category::DELAY_REPORTING => {
                    if losc != 0 {
                        return Err(Error::InvalidLength);
                    }
                    Self::DelayReporting
                }
                _ => Self::Other {
                    category: cat,
                    data: val.to_vec(),
                },
            };
            caps.push(cap);
        }
        Ok(caps)
    }
}

/// Decoded AVDTP Signalling Command or Response (AVDTP 1.3 Sec 8.5–8.19).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignalMessage {
    DiscoverCmd,
    DiscoverRsp(Vec<SepInfo>),
    GetCapabilitiesCmd {
        acp_seid: Seid,
    },
    GetCapabilitiesRsp(Vec<ServiceCapability>),
    GetAllCapabilitiesCmd {
        acp_seid: Seid,
    },
    GetAllCapabilitiesRsp(Vec<ServiceCapability>),
    SetConfigurationCmd {
        acp_seid: Seid,
        int_seid: Seid,
        capabilities: Vec<ServiceCapability>,
    },
    SetConfigurationRsp,
    GetConfigurationCmd {
        acp_seid: Seid,
    },
    GetConfigurationRsp(Vec<ServiceCapability>),
    ReconfigureCmd {
        acp_seid: Seid,
        capabilities: Vec<ServiceCapability>,
    },
    ReconfigureRsp,
    OpenCmd {
        acp_seid: Seid,
    },
    OpenRsp,
    StartCmd {
        acp_seids: Vec<Seid>,
    },
    StartRsp,
    CloseCmd {
        acp_seid: Seid,
    },
    CloseRsp,
    SuspendCmd {
        acp_seids: Vec<Seid>,
    },
    SuspendRsp,
    AbortCmd {
        acp_seid: Seid,
    },
    AbortRsp,
    DelayReportCmd {
        acp_seid: Seid,
        /// Delay in 1/10 millisecond units (AVDTP 1.3 Sec 8.19.1).
        delay_tenth_ms: u16,
    },
    DelayReportRsp,
    /// Rejection response (`MessageType::ResponseReject`).
    Reject {
        signal_id: u8,
        /// Present for `SET_CONFIGURATION` / `RECONFIGURE` rejects.
        service_category: Option<u8>,
        /// Present for `START` / `SUSPEND` rejects (first failing ACP SEID).
        failed_seid: Option<Seid>,
        error_code: u8,
    },
    /// General Reject (`MessageType::GeneralReject`, AVDTP 1.3 Sec 8.4.3).
    GeneralReject {
        signal_id: u8,
    },
}

impl SignalMessage {
    /// Returns `(MessageType, signal_id, encoded_params)`.
    pub fn encode_parts(&self) -> Result<(MessageType, u8, Vec<u8>), Error> {
        let mut p = Vec::new();
        let (mt, sig) = match self {
            Self::DiscoverCmd => (MessageType::Command, signal_id::DISCOVER),
            Self::DiscoverRsp(seps) => {
                if seps.is_empty() || seps.len() > MAX_SEPS {
                    return Err(Error::OutOfRange);
                }
                for sep in seps {
                    sep.encode_into(&mut p);
                }
                (MessageType::ResponseAccept, signal_id::DISCOVER)
            }
            Self::GetCapabilitiesCmd { acp_seid } => {
                p.push(acp_seid.encode_byte());
                (MessageType::Command, signal_id::GET_CAPABILITIES)
            }
            Self::GetCapabilitiesRsp(caps) => {
                for c in caps {
                    c.encode_into(&mut p)?;
                }
                (MessageType::ResponseAccept, signal_id::GET_CAPABILITIES)
            }
            Self::GetAllCapabilitiesCmd { acp_seid } => {
                p.push(acp_seid.encode_byte());
                (MessageType::Command, signal_id::GET_ALL_CAPABILITIES)
            }
            Self::GetAllCapabilitiesRsp(caps) => {
                for c in caps {
                    c.encode_into(&mut p)?;
                }
                (MessageType::ResponseAccept, signal_id::GET_ALL_CAPABILITIES)
            }
            Self::SetConfigurationCmd {
                acp_seid,
                int_seid,
                capabilities,
            } => {
                p.push(acp_seid.encode_byte());
                p.push(int_seid.encode_byte());
                for c in capabilities {
                    c.encode_into(&mut p)?;
                }
                (MessageType::Command, signal_id::SET_CONFIGURATION)
            }
            Self::SetConfigurationRsp => {
                (MessageType::ResponseAccept, signal_id::SET_CONFIGURATION)
            }
            Self::GetConfigurationCmd { acp_seid } => {
                p.push(acp_seid.encode_byte());
                (MessageType::Command, signal_id::GET_CONFIGURATION)
            }
            Self::GetConfigurationRsp(caps) => {
                for c in caps {
                    c.encode_into(&mut p)?;
                }
                (MessageType::ResponseAccept, signal_id::GET_CONFIGURATION)
            }
            Self::ReconfigureCmd {
                acp_seid,
                capabilities,
            } => {
                p.push(acp_seid.encode_byte());
                for c in capabilities {
                    c.encode_into(&mut p)?;
                }
                (MessageType::Command, signal_id::RECONFIGURE)
            }
            Self::ReconfigureRsp => (MessageType::ResponseAccept, signal_id::RECONFIGURE),
            Self::OpenCmd { acp_seid } => {
                p.push(acp_seid.encode_byte());
                (MessageType::Command, signal_id::OPEN)
            }
            Self::OpenRsp => (MessageType::ResponseAccept, signal_id::OPEN),
            Self::StartCmd { acp_seids } => {
                if acp_seids.is_empty() || acp_seids.len() > MAX_SEPS {
                    return Err(Error::OutOfRange);
                }
                for s in acp_seids {
                    p.push(s.encode_byte());
                }
                (MessageType::Command, signal_id::START)
            }
            Self::StartRsp => (MessageType::ResponseAccept, signal_id::START),
            Self::CloseCmd { acp_seid } => {
                p.push(acp_seid.encode_byte());
                (MessageType::Command, signal_id::CLOSE)
            }
            Self::CloseRsp => (MessageType::ResponseAccept, signal_id::CLOSE),
            Self::SuspendCmd { acp_seids } => {
                if acp_seids.is_empty() || acp_seids.len() > MAX_SEPS {
                    return Err(Error::OutOfRange);
                }
                for s in acp_seids {
                    p.push(s.encode_byte());
                }
                (MessageType::Command, signal_id::SUSPEND)
            }
            Self::SuspendRsp => (MessageType::ResponseAccept, signal_id::SUSPEND),
            Self::AbortCmd { acp_seid } => {
                p.push(acp_seid.encode_byte());
                (MessageType::Command, signal_id::ABORT)
            }
            Self::AbortRsp => (MessageType::ResponseAccept, signal_id::ABORT),
            Self::DelayReportCmd {
                acp_seid,
                delay_tenth_ms,
            } => {
                p.push(acp_seid.encode_byte());
                p.extend_from_slice(&delay_tenth_ms.to_be_bytes());
                (MessageType::Command, signal_id::DELAY_REPORT)
            }
            Self::DelayReportRsp => (MessageType::ResponseAccept, signal_id::DELAY_REPORT),
            Self::Reject {
                signal_id: sig,
                service_category,
                failed_seid,
                error_code,
            } => {
                match *sig {
                    signal_id::SET_CONFIGURATION | signal_id::RECONFIGURE => {
                        p.push(service_category.unwrap_or(0));
                        p.push(*error_code);
                    }
                    signal_id::START | signal_id::SUSPEND => {
                        let s = failed_seid.map(Seid::encode_byte).unwrap_or(0);
                        p.push(s);
                        p.push(*error_code);
                    }
                    _ => {
                        p.push(*error_code);
                    }
                }
                (MessageType::ResponseReject, *sig)
            }
            Self::GeneralReject { signal_id: sig } => (MessageType::GeneralReject, *sig),
        };
        Ok((mt, sig, p))
    }

    /// Encodes this message into one or more L2CAP-MTU-sized AVDTP signalling packets
    /// (Single, or Start + Continue* + End; AVDTP 1.3 Sec 8.4).
    pub fn encode_packets(&self, tx_label: u8, l2cap_mtu: usize) -> Result<Vec<Vec<u8>>, Error> {
        if tx_label > 0x0F || l2cap_mtu < 4 {
            return Err(Error::OutOfRange);
        }
        let (mt, sig, params) = self.encode_parts()?;
        if mt == MessageType::GeneralReject {
            return Ok(alloc::vec![alloc::vec![
                (tx_label << 4) | ((PacketType::Single as u8) << 2) | (mt as u8),
                sig & 0x3F,
            ]]);
        }
        if 2 + params.len() <= l2cap_mtu {
            let mut pkt = Vec::with_capacity(2 + params.len());
            pkt.push((tx_label << 4) | ((PacketType::Single as u8) << 2) | (mt as u8));
            pkt.push(sig & 0x3F);
            pkt.extend_from_slice(&params);
            return Ok(alloc::vec![pkt]);
        }

        // Fragment across Start (3-byte header), Continue* (1-byte header), End (1-byte header).
        let start_cap = l2cap_mtu - 3;
        let cont_cap = l2cap_mtu - 1;
        let remaining = params.len() - start_cap;
        let cont_pkts = remaining.div_ceil(cont_cap);
        let total_pkts = 1 + cont_pkts;
        if total_pkts > u8::MAX as usize {
            return Err(Error::OutOfRange);
        }
        let nosp = total_pkts as u8;
        let mut out = Vec::with_capacity(total_pkts);

        let mut start = Vec::with_capacity(l2cap_mtu);
        start.push((tx_label << 4) | ((PacketType::Start as u8) << 2) | (mt as u8));
        start.push(nosp);
        start.push(sig & 0x3F);
        start.extend_from_slice(&params[..start_cap]);
        out.push(start);

        let rest = &params[start_cap..];
        let chunks: Vec<&[u8]> = rest.chunks(cont_cap).collect();
        for (idx, chunk) in chunks.iter().enumerate() {
            let ptype = if idx + 1 == chunks.len() {
                PacketType::End
            } else {
                PacketType::Continue
            };
            let mut pkt = Vec::with_capacity(1 + chunk.len());
            pkt.push((tx_label << 4) | ((ptype as u8) << 2) | (mt as u8));
            pkt.extend_from_slice(chunk);
            out.push(pkt);
        }
        Ok(out)
    }

    /// Decodes a reassembled AVDTP signal `(msg_type, signal_id, params)`.
    pub fn decode_parts(msg_type: MessageType, sig: u8, params: &[u8]) -> Result<Self, Error> {
        match msg_type {
            MessageType::GeneralReject => {
                if !params.is_empty() {
                    return Err(Error::InvalidLength);
                }
                Ok(Self::GeneralReject { signal_id: sig })
            }
            MessageType::ResponseReject => match sig {
                signal_id::SET_CONFIGURATION | signal_id::RECONFIGURE => {
                    if params.len() != 2 {
                        return Err(Error::InvalidLength);
                    }
                    Ok(Self::Reject {
                        signal_id: sig,
                        service_category: Some(params[0]),
                        failed_seid: None,
                        error_code: params[1],
                    })
                }
                signal_id::START | signal_id::SUSPEND => {
                    if params.len() != 2 {
                        return Err(Error::InvalidLength);
                    }
                    let failed_seid = if params[0] == 0 {
                        None
                    } else {
                        Some(Seid::decode_byte(params[0])?)
                    };
                    Ok(Self::Reject {
                        signal_id: sig,
                        service_category: None,
                        failed_seid,
                        error_code: params[1],
                    })
                }
                _ => {
                    if params.len() != 1 {
                        return Err(Error::InvalidLength);
                    }
                    Ok(Self::Reject {
                        signal_id: sig,
                        service_category: None,
                        failed_seid: None,
                        error_code: params[0],
                    })
                }
            },
            MessageType::Command => match sig {
                signal_id::DISCOVER => {
                    if !params.is_empty() {
                        return Err(Error::InvalidLength);
                    }
                    Ok(Self::DiscoverCmd)
                }
                signal_id::GET_CAPABILITIES => {
                    if params.len() != 1 {
                        return Err(Error::InvalidLength);
                    }
                    Ok(Self::GetCapabilitiesCmd {
                        acp_seid: Seid::decode_byte(params[0])?,
                    })
                }
                signal_id::GET_ALL_CAPABILITIES => {
                    if params.len() != 1 {
                        return Err(Error::InvalidLength);
                    }
                    Ok(Self::GetAllCapabilitiesCmd {
                        acp_seid: Seid::decode_byte(params[0])?,
                    })
                }
                signal_id::SET_CONFIGURATION => {
                    if params.len() < 2 {
                        return Err(Error::BufferTooShort);
                    }
                    Ok(Self::SetConfigurationCmd {
                        acp_seid: Seid::decode_byte(params[0])?,
                        int_seid: Seid::decode_byte(params[1])?,
                        capabilities: ServiceCapability::decode_all(&params[2..])?,
                    })
                }
                signal_id::GET_CONFIGURATION => {
                    if params.len() != 1 {
                        return Err(Error::InvalidLength);
                    }
                    Ok(Self::GetConfigurationCmd {
                        acp_seid: Seid::decode_byte(params[0])?,
                    })
                }
                signal_id::RECONFIGURE => {
                    if params.is_empty() {
                        return Err(Error::BufferTooShort);
                    }
                    Ok(Self::ReconfigureCmd {
                        acp_seid: Seid::decode_byte(params[0])?,
                        capabilities: ServiceCapability::decode_all(&params[1..])?,
                    })
                }
                signal_id::OPEN => {
                    if params.len() != 1 {
                        return Err(Error::InvalidLength);
                    }
                    Ok(Self::OpenCmd {
                        acp_seid: Seid::decode_byte(params[0])?,
                    })
                }
                signal_id::START => {
                    if params.is_empty() || params.len() > MAX_SEPS {
                        return Err(Error::InvalidLength);
                    }
                    let mut seids = Vec::with_capacity(params.len());
                    for &b in params {
                        seids.push(Seid::decode_byte(b)?);
                    }
                    Ok(Self::StartCmd { acp_seids: seids })
                }
                signal_id::CLOSE => {
                    if params.len() != 1 {
                        return Err(Error::InvalidLength);
                    }
                    Ok(Self::CloseCmd {
                        acp_seid: Seid::decode_byte(params[0])?,
                    })
                }
                signal_id::SUSPEND => {
                    if params.is_empty() || params.len() > MAX_SEPS {
                        return Err(Error::InvalidLength);
                    }
                    let mut seids = Vec::with_capacity(params.len());
                    for &b in params {
                        seids.push(Seid::decode_byte(b)?);
                    }
                    Ok(Self::SuspendCmd { acp_seids: seids })
                }
                signal_id::ABORT => {
                    if params.len() != 1 {
                        return Err(Error::InvalidLength);
                    }
                    Ok(Self::AbortCmd {
                        acp_seid: Seid::decode_byte(params[0])?,
                    })
                }
                signal_id::DELAY_REPORT => {
                    if params.len() != 3 {
                        return Err(Error::InvalidLength);
                    }
                    Ok(Self::DelayReportCmd {
                        acp_seid: Seid::decode_byte(params[0])?,
                        delay_tenth_ms: u16::from_be_bytes([params[1], params[2]]),
                    })
                }
                _ => Err(Error::InvalidFormat),
            },
            MessageType::ResponseAccept => match sig {
                signal_id::DISCOVER => {
                    if params.is_empty() || !params.len().is_multiple_of(2) {
                        return Err(Error::InvalidLength);
                    }
                    if params.len() / 2 > MAX_SEPS {
                        return Err(Error::CapacityExceeded);
                    }
                    let mut seps = Vec::with_capacity(params.len() / 2);
                    for pair in params.as_chunks::<2>().0 {
                        seps.push(SepInfo::decode(pair[0], pair[1])?);
                    }
                    Ok(Self::DiscoverRsp(seps))
                }
                signal_id::GET_CAPABILITIES => {
                    Ok(Self::GetCapabilitiesRsp(ServiceCapability::decode_all(params)?))
                }
                signal_id::GET_ALL_CAPABILITIES => Ok(Self::GetAllCapabilitiesRsp(
                    ServiceCapability::decode_all(params)?,
                )),
                signal_id::SET_CONFIGURATION => {
                    if !params.is_empty() {
                        return Err(Error::InvalidLength);
                    }
                    Ok(Self::SetConfigurationRsp)
                }
                signal_id::GET_CONFIGURATION => Ok(Self::GetConfigurationRsp(
                    ServiceCapability::decode_all(params)?,
                )),
                signal_id::RECONFIGURE => {
                    if !params.is_empty() {
                        return Err(Error::InvalidLength);
                    }
                    Ok(Self::ReconfigureRsp)
                }
                signal_id::OPEN => {
                    if !params.is_empty() {
                        return Err(Error::InvalidLength);
                    }
                    Ok(Self::OpenRsp)
                }
                signal_id::START => {
                    if !params.is_empty() {
                        return Err(Error::InvalidLength);
                    }
                    Ok(Self::StartRsp)
                }
                signal_id::CLOSE => {
                    if !params.is_empty() {
                        return Err(Error::InvalidLength);
                    }
                    Ok(Self::CloseRsp)
                }
                signal_id::SUSPEND => {
                    if !params.is_empty() {
                        return Err(Error::InvalidLength);
                    }
                    Ok(Self::SuspendRsp)
                }
                signal_id::ABORT => {
                    if !params.is_empty() {
                        return Err(Error::InvalidLength);
                    }
                    Ok(Self::AbortRsp)
                }
                signal_id::DELAY_REPORT => {
                    if !params.is_empty() {
                        return Err(Error::InvalidLength);
                    }
                    Ok(Self::DelayReportRsp)
                }
                _ => Err(Error::InvalidFormat),
            },
        }
    }
}

/// Complete reassembled AVDTP signalling packet with transaction label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReassembledSignal {
    pub tx_label: u8,
    pub message: SignalMessage,
}

#[derive(Debug, Clone)]
struct PartialSignal {
    tx_label: u8,
    msg_type: MessageType,
    signal_id: u8,
    expected_pkts: u8,
    received_pkts: u8,
    buf: Vec<u8>,
}

/// Bounded AVDTP signalling fragment reassembler (AVDTP 1.3 Sec 8.4).
#[derive(Debug, Default, Clone)]
pub struct SignalReassembler {
    slots: Vec<PartialSignal>,
}

impl SignalReassembler {
    pub const fn new() -> Self {
        Self { slots: Vec::new() }
    }

    /// Feeds one incoming L2CAP signalling payload on PSM `0x0019`.
    pub fn push(&mut self, pkt: &[u8]) -> Result<Option<ReassembledSignal>, Error> {
        let h0 = *pkt.first().ok_or(Error::BufferTooShort)?;
        let tx_label = (h0 >> 4) & 0x0F;
        let pkt_type = PacketType::from_bits((h0 >> 2) & 0x03);
        let msg_type = MessageType::from_bits(h0 & 0x03);

        match pkt_type {
            PacketType::Single => {
                // Drop any stale partial assembly with the same tx_label.
                self.slots.retain(|s| s.tx_label != tx_label);
                let h1 = *pkt.get(1).ok_or(Error::BufferTooShort)?;
                let sig = h1 & 0x3F;
                let message = SignalMessage::decode_parts(msg_type, sig, &pkt[2..])?;
                Ok(Some(ReassembledSignal { tx_label, message }))
            }
            PacketType::Start => {
                self.slots.retain(|s| s.tx_label != tx_label);
                if pkt.len() < 3 {
                    return Err(Error::BufferTooShort);
                }
                let nosp = pkt[1];
                if nosp < 2 {
                    return Err(Error::InvalidFormat);
                }
                let sig = pkt[2] & 0x3F;
                let frag = &pkt[3..];
                if frag.len() > MAX_SIGNAL_PAYLOAD_LEN {
                    return Err(Error::OutOfRange);
                }
                if self.slots.len() >= MAX_FRAGMENT_SLOTS {
                    return Err(Error::CapacityExceeded);
                }
                self.slots.push(PartialSignal {
                    tx_label,
                    msg_type,
                    signal_id: sig,
                    expected_pkts: nosp,
                    received_pkts: 1,
                    buf: frag.to_vec(),
                });
                Ok(None)
            }
            PacketType::Continue => {
                let Some(pos) = self.slots.iter().position(|s| s.tx_label == tx_label) else {
                    return Err(Error::UnexpectedContinuation);
                };
                if self.slots[pos].msg_type != msg_type {
                    self.slots.swap_remove(pos);
                    return Err(Error::InvalidFormat);
                }
                let frag = &pkt[1..];
                if self.slots[pos]
                    .buf
                    .len()
                    .checked_add(frag.len())
                    .is_none_or(|n| n > MAX_SIGNAL_PAYLOAD_LEN)
                {
                    self.slots.swap_remove(pos);
                    return Err(Error::OutOfRange);
                }
                self.slots[pos].buf.extend_from_slice(frag);
                self.slots[pos].received_pkts = self.slots[pos].received_pkts.saturating_add(1);
                if self.slots[pos].received_pkts >= self.slots[pos].expected_pkts {
                    self.slots.swap_remove(pos);
                    return Err(Error::InvalidLength);
                }
                Ok(None)
            }
            PacketType::End => {
                let Some(pos) = self.slots.iter().position(|s| s.tx_label == tx_label) else {
                    return Err(Error::UnexpectedContinuation);
                };
                let mut slot = self.slots.swap_remove(pos);
                if slot.msg_type != msg_type {
                    return Err(Error::InvalidFormat);
                }
                let frag = &pkt[1..];
                if slot
                    .buf
                    .len()
                    .checked_add(frag.len())
                    .is_none_or(|n| n > MAX_SIGNAL_PAYLOAD_LEN)
                {
                    return Err(Error::OutOfRange);
                }
                slot.buf.extend_from_slice(frag);
                slot.received_pkts = slot.received_pkts.saturating_add(1);
                if slot.received_pkts != slot.expected_pkts {
                    return Err(Error::InvalidLength);
                }
                let message = SignalMessage::decode_parts(slot.msg_type, slot.signal_id, &slot.buf)?;
                Ok(Some(ReassembledSignal { tx_label, message }))
            }
        }
    }
}

/// AVDTP Stream Endpoint State Machine states (AVDTP 1.3 Sec 6.5 & Sec 9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamState {
    Idle,
    Configured,
    Open,
    Streaming,
    Closing,
    Aborting,
}

/// State tracker for a single local AVDTP Stream Endpoint.
#[derive(Debug, Clone)]
pub struct StreamEndpoint {
    pub local_seid: Seid,
    pub remote_seid: Option<Seid>,
    pub state: StreamState,
    pub capabilities: Vec<ServiceCapability>,
    pub delay_reporting_enabled: bool,
    /// Last delay reported by the sink in 1/10 millisecond units.
    pub delay_tenth_ms: Option<u16>,
}

impl StreamEndpoint {
    pub const fn new(local_seid: Seid) -> Self {
        Self {
            local_seid,
            remote_seid: None,
            state: StreamState::Idle,
            capabilities: Vec::new(),
            delay_reporting_enabled: false,
            delay_tenth_ms: None,
        }
    }

    /// Transitions `Idle` -> `Configured` on accepted `SET_CONFIGURATION`.
    pub fn on_configured(
        &mut self,
        remote_seid: Seid,
        capabilities: Vec<ServiceCapability>,
    ) -> Result<(), Error> {
        if self.state != StreamState::Idle {
            return Err(Error::InvalidState);
        }
        self.delay_reporting_enabled = capabilities
            .iter()
            .any(|c| matches!(c, ServiceCapability::DelayReporting));
        self.remote_seid = Some(remote_seid);
        self.capabilities = capabilities;
        self.delay_tenth_ms = None;
        self.state = StreamState::Configured;
        Ok(())
    }

    /// Transitions `Configured` -> `Open` on accepted `OPEN`.
    pub fn on_open(&mut self) -> Result<(), Error> {
        if self.state != StreamState::Configured {
            return Err(Error::InvalidState);
        }
        self.state = StreamState::Open;
        Ok(())
    }

    /// Transitions `Open` -> `Streaming` on accepted `START`.
    pub fn on_start(&mut self) -> Result<(), Error> {
        if self.state != StreamState::Open {
            return Err(Error::InvalidState);
        }
        self.state = StreamState::Streaming;
        Ok(())
    }

    /// Transitions `Streaming` -> `Open` on accepted `SUSPEND`.
    pub fn on_suspend(&mut self) -> Result<(), Error> {
        if self.state != StreamState::Streaming {
            return Err(Error::InvalidState);
        }
        self.state = StreamState::Open;
        Ok(())
    }

    /// Transitions `Open | Streaming` -> `Closing` when sending `CLOSE`.
    pub fn begin_close(&mut self) -> Result<(), Error> {
        if !matches!(self.state, StreamState::Open | StreamState::Streaming) {
            return Err(Error::InvalidState);
        }
        self.state = StreamState::Closing;
        Ok(())
    }

    /// Completes `Closing` (or peer-initiated `CLOSE` from `Open | Streaming`) -> `Idle`.
    pub fn on_closed(&mut self) -> Result<(), Error> {
        if !matches!(
            self.state,
            StreamState::Open | StreamState::Streaming | StreamState::Closing
        ) {
            return Err(Error::InvalidState);
        }
        self.reset_to_idle();
        Ok(())
    }

    /// Transitions any active state -> `Aborting` when sending `ABORT`.
    pub fn begin_abort(&mut self) -> Result<(), Error> {
        if self.state == StreamState::Idle {
            return Err(Error::InvalidState);
        }
        self.state = StreamState::Aborting;
        Ok(())
    }

    /// Completes `Aborting` (or peer-initiated `ABORT`) -> `Idle`.
    pub fn on_aborted(&mut self) {
        self.reset_to_idle();
    }

    /// Records a `DELAY_REPORT` from the sink (`delay_tenth_ms` in 0.1 ms units).
    pub fn on_delay_report(&mut self, delay_tenth_ms: u16) -> Result<(), Error> {
        if !matches!(
            self.state,
            StreamState::Configured | StreamState::Open | StreamState::Streaming
        ) {
            return Err(Error::InvalidState);
        }
        self.delay_tenth_ms = Some(delay_tenth_ms);
        Ok(())
    }

    fn reset_to_idle(&mut self) {
        self.state = StreamState::Idle;
        self.remote_seid = None;
        self.capabilities.clear();
        self.delay_reporting_enabled = false;
        self.delay_tenth_ms = None;
    }
}

/// RTP Header (RFC 3550 Sec 5.1 / AVDTP 1.3 Sec 7.2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpHeader {
    pub version: u8,
    pub padding: bool,
    pub extension: bool,
    pub csrc_count: u8,
    pub marker: bool,
    pub payload_type: u8,
    pub sequence_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
}

impl RtpHeader {
    /// Encodes this 12-byte RTP header in big-endian byte order.
    pub fn encode(&self) -> Result<[u8; RTP_HEADER_LEN], Error> {
        if self.version != 2 || self.csrc_count != 0 || self.payload_type > 0x7F {
            return Err(Error::OutOfRange);
        }
        let b0 = (self.version << 6)
            | (u8::from(self.padding) << 5)
            | (u8::from(self.extension) << 4)
            | (self.csrc_count & 0x0F);
        let b1 = (u8::from(self.marker) << 7) | (self.payload_type & 0x7F);
        let seq = self.sequence_number.to_be_bytes();
        let ts = self.timestamp.to_be_bytes();
        let ssrc = self.ssrc.to_be_bytes();
        Ok([
            b0, b1, seq[0], seq[1], ts[0], ts[1], ts[2], ts[3], ssrc[0], ssrc[1], ssrc[2], ssrc[3],
        ])
    }

    /// Decodes a 12-byte RTP header (validates version == 2).
    pub fn decode(buf: &[u8]) -> Result<Self, Error> {
        if buf.len() < RTP_HEADER_LEN {
            return Err(Error::BufferTooShort);
        }
        let version = buf[0] >> 6;
        if version != 2 {
            return Err(Error::InvalidFormat);
        }
        Ok(Self {
            version,
            padding: (buf[0] & 0x20) != 0,
            extension: (buf[0] & 0x10) != 0,
            csrc_count: buf[0] & 0x0F,
            marker: (buf[1] & 0x80) != 0,
            payload_type: buf[1] & 0x7F,
            sequence_number: u16::from_be_bytes([buf[2], buf[3]]),
            timestamp: u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
            ssrc: u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]),
        })
    }
}

/// Stateful RTP media packet builder maintaining sequence number and sample-clock timestamp continuity.
#[derive(Debug, Clone)]
pub struct RtpMediaWriter {
    payload_type: u8,
    sequence_number: u16,
    timestamp: u32,
    ssrc: u32,
}

impl Default for RtpMediaWriter {
    fn default() -> Self {
        Self::new(DEFAULT_RTP_PAYLOAD_TYPE, 0x0000_0001)
    }
}

impl RtpMediaWriter {
    pub const fn new(payload_type: u8, ssrc: u32) -> Self {
        Self {
            payload_type: payload_type & 0x7F,
            sequence_number: 0,
            timestamp: 0,
            ssrc,
        }
    }

    pub const fn sequence_number(&self) -> u16 {
        self.sequence_number
    }

    pub const fn timestamp(&self) -> u32 {
        self.timestamp
    }

    /// Wraps `media_payload` (e.g., A2DP media payload header + SBC frames) in an RTP packet
    /// and advances `sequence_number` by 1 and `timestamp` by `sample_count`.
    pub fn wrap_packet(&mut self, media_payload: &[u8], sample_count: u32) -> Result<Vec<u8>, Error> {
        let hdr = RtpHeader {
            version: 2,
            padding: false,
            extension: false,
            csrc_count: 0,
            marker: false,
            payload_type: self.payload_type,
            sequence_number: self.sequence_number,
            timestamp: self.timestamp,
            ssrc: self.ssrc,
        };
        let hdr_bytes = hdr.encode()?;
        let mut out = Vec::with_capacity(RTP_HEADER_LEN + media_payload.len());
        out.extend_from_slice(&hdr_bytes);
        out.extend_from_slice(media_payload);
        self.sequence_number = self.sequence_number.wrapping_add(1);
        self.timestamp = self.timestamp.wrapping_add(sample_count);
        Ok(out)
    }
}
