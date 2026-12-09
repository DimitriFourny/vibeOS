//! Bluetooth Service Discovery Protocol (SDP) over L2CAP PSM `0x0001`.
//!
//! Reference:
//! - Bluetooth Core Specification v5.4, Vol 3, Part B:
//!   - Sec 2.5 (UUIDs and Bluetooth Base UUID)
//!   - Sec 3.1–3.4 (Data Element representation, type & size descriptors)
//!   - Sec 4.2–4.7 (SDP PDU formats, continuation state, ServiceSearch / ServiceAttribute /
//!     ServiceSearchAttribute transactions)
//!   - Sec 5.1 (Universal Attribute Definitions)
//! - Bluetooth A2DP Specification v1.3/v1.4, Sec 5.3 (SDP Interoperability Requirements,
//!   Audio Source `0x110A`, Audio Sink `0x110B`, Supported Features `0x0311`).
//!
//! All multi-byte integers in SDP are big-endian (Vol 3, Part B, Sec 3.1 / 4.2).

use alloc::vec::Vec;

use crate::Error;

/// Maximum nesting depth permitted when decoding a [`DataElement`].
pub const MAX_DATA_ELEMENT_DEPTH: usize = 16;

/// Maximum payload length (in bytes) permitted for a single decoded [`DataElement`] or
/// reassembled SDP attribute-list buffer.
pub const MAX_SDP_PAYLOAD_LEN: usize = 4096;

/// Maximum items inside a single decoded Sequence or Alternative [`DataElement`].
pub const MAX_SEQUENCE_ITEMS: usize = 128;

/// Maximum length of an SDP Continuation State in bytes (Vol 3, Part B, Sec 4.3).
pub const MAX_CONTINUATION_LEN: usize = 16;

/// Maximum continuation rounds permitted by [`SdpClient`] before aborting.
pub const MAX_CONTINUATION_ROUNDS: usize = 32;

/// Minimum `MaximumAttributeByteCount` mandated by Vol 3, Part B, Sec 4.6.1 / 4.7.1.
pub const MIN_MAX_ATTR_BYTE_COUNT: u16 = 7;

/// Bluetooth Base UUID (`00000000-0000-1000-8000-00805F9B34FB`, Vol 3, Part B, Sec 2.5.1).
pub const BLUETOOTH_BASE_UUID: [u8; 16] = [
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0x80, 0x5F, 0x9B, 0x34, 0xFB,
];

/// SDP PDU Identifiers (Vol 3, Part B, Sec 4.2).
pub mod pdu_id {
    pub const ERROR_RSP: u8 = 0x01;
    pub const SERVICE_SEARCH_REQ: u8 = 0x02;
    pub const SERVICE_SEARCH_RSP: u8 = 0x03;
    pub const SERVICE_ATTR_REQ: u8 = 0x04;
    pub const SERVICE_ATTR_RSP: u8 = 0x05;
    pub const SERVICE_SEARCH_ATTR_REQ: u8 = 0x06;
    pub const SERVICE_SEARCH_ATTR_RSP: u8 = 0x07;
}

/// SDP Error Codes (Vol 3, Part B, Sec 4.4.1).
pub mod sdp_error {
    pub const INVALID_SDP_VERSION: u16 = 0x0001;
    pub const INVALID_SERVICE_RECORD_HANDLE: u16 = 0x0002;
    pub const INVALID_REQUEST_SYNTAX: u16 = 0x0003;
    pub const INVALID_PDU_SIZE: u16 = 0x0004;
    pub const INVALID_CONTINUATION_STATE: u16 = 0x0005;
    pub const INSUFFICIENT_RESOURCES: u16 = 0x0006;
}

/// Standard Service Class, Protocol, and Browse Group 16-bit UUIDs (Bluetooth Assigned Numbers).
pub mod uuid16 {
    /// L2CAP Protocol UUID (`0x0100`).
    pub const L2CAP: u16 = 0x0100;
    /// AVDTP Protocol UUID (`0x0019`).
    pub const AVDTP: u16 = 0x0019;
    /// Public Browse Root (`0x1002`).
    pub const PUBLIC_BROWSE_ROOT: u16 = 0x1002;
    /// Audio Source Service Class (`0x110A`, A2DP Sec 5.3).
    pub const AUDIO_SOURCE: u16 = 0x110A;
    /// Audio Sink Service Class (`0x110B`, A2DP Sec 5.3).
    pub const AUDIO_SINK: u16 = 0x110B;
    /// Advanced Audio Distribution Profile (`0x110D`, A2DP Sec 5.3).
    pub const ADVANCED_AUDIO_DISTRIBUTION: u16 = 0x110D;
}

/// Standard SDP Attribute IDs (Vol 3, Part B, Sec 5.1 & A2DP Sec 5.3).
pub mod attr_id {
    pub const SERVICE_RECORD_HANDLE: u16 = 0x0000;
    pub const SERVICE_CLASS_ID_LIST: u16 = 0x0001;
    pub const PROTOCOL_DESCRIPTOR_LIST: u16 = 0x0004;
    pub const BROWSE_GROUP_LIST: u16 = 0x0005;
    pub const BLUETOOTH_PROFILE_DESCRIPTOR_LIST: u16 = 0x0009;
    /// Primary Language Base Offset (`0x0100`) + ServiceName offset (`0x0000`).
    pub const SERVICE_NAME: u16 = 0x0100;
    /// A2DP Supported Features attribute (`0x0311`, A2DP Sec 5.3).
    pub const SUPPORTED_FEATURES: u16 = 0x0311;
}

/// A2DP Supported Features bitflags (A2DP Spec v1.3/v1.4, Table 5.1 & Table 5.2).
pub mod a2dp_features {
    // Audio Source features (Table 5.1)
    pub const SRC_PLAYER: u16 = 0x0001;
    pub const SRC_MICROPHONE: u16 = 0x0002;
    pub const SRC_TUNER: u16 = 0x0004;
    pub const SRC_MIXER: u16 = 0x0008;

    // Audio Sink features (Table 5.2)
    pub const SNK_HEADPHONE: u16 = 0x0001;
    pub const SNK_SPEAKER: u16 = 0x0002;
    pub const SNK_RECORDER: u16 = 0x0004;
    pub const SNK_AMPLIFIER: u16 = 0x0008;
}

/// SDP UUID representation (16-bit, 32-bit, or 128-bit big-endian).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SdpUuid {
    Uuid16(u16),
    Uuid32(u32),
    Uuid128([u8; 16]),
}

impl SdpUuid {
    /// Expands this UUID to its canonical 128-bit form using [`BLUETOOTH_BASE_UUID`]
    /// (Vol 3, Part B, Sec 2.5.1).
    pub const fn to_uuid128(self) -> [u8; 16] {
        match self {
            Self::Uuid16(v) => {
                let mut b = BLUETOOTH_BASE_UUID;
                let be = (v as u32).to_be_bytes();
                b[0] = be[0];
                b[1] = be[1];
                b[2] = be[2];
                b[3] = be[3];
                b
            }
            Self::Uuid32(v) => {
                let mut b = BLUETOOTH_BASE_UUID;
                let be = v.to_be_bytes();
                b[0] = be[0];
                b[1] = be[1];
                b[2] = be[2];
                b[3] = be[3];
                b
            }
            Self::Uuid128(b) => b,
        }
    }

    /// Returns `true` if both UUIDs represent the same 128-bit UUID.
    pub fn matches(self, other: Self) -> bool {
        self.to_uuid128() == other.to_uuid128()
    }

    /// Attempts to extract a 16-bit Bluetooth SIG UUID if this UUID matches the Bluetooth Base.
    pub fn as_u16(self) -> Option<u16> {
        match self {
            Self::Uuid16(v) => Some(v),
            Self::Uuid32(v) if v <= u16::MAX as u32 => Some(v as u16),
            Self::Uuid128(b) if b[4..] == BLUETOOTH_BASE_UUID[4..] && b[0] == 0 && b[1] == 0 => {
                Some(u16::from_be_bytes([b[2], b[3]]))
            }
            _ => None,
        }
    }
}

/// SDP Data Element (Vol 3, Part B, Sec 3.1–3.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataElement {
    /// Type `0`: Nil (zero bytes).
    Nil,
    /// Type `1`, size `0`: 8-bit unsigned integer.
    U8(u8),
    /// Type `1`, size `1`: 16-bit unsigned integer.
    U16(u16),
    /// Type `1`, size `2`: 32-bit unsigned integer.
    U32(u32),
    /// Type `1`, size `3`: 64-bit unsigned integer.
    U64(u64),
    /// Type `1`, size `4`: 128-bit unsigned integer.
    U128(u128),
    /// Type `2`, size `0`: 8-bit signed integer.
    I8(i8),
    /// Type `2`, size `1`: 16-bit signed integer.
    I16(i16),
    /// Type `2`, size `2`: 32-bit signed integer.
    I32(i32),
    /// Type `2`, size `3`: 64-bit signed integer.
    I64(i64),
    /// Type `2`, size `4`: 128-bit signed integer.
    I128(i128),
    /// Type `3`: UUID (2, 4, or 16 bytes).
    Uuid(SdpUuid),
    /// Type `4`: Text string.
    Text(Vec<u8>),
    /// Type `5`: Boolean.
    Bool(bool),
    /// Type `6`: Data Element Sequence.
    Sequence(Vec<DataElement>),
    /// Type `7`: Data Element Alternative.
    Alternative(Vec<DataElement>),
    /// Type `8`: URL.
    Url(Vec<u8>),
}

impl DataElement {
    /// Encodes this Data Element into `out` (big-endian, Vol 3, Part B, Sec 3.1–3.3).
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        self.encode_with_depth(out, 0)
    }

    /// Encodes this Data Element into a fresh `Vec<u8>`.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        self.encode_into(&mut out)?;
        Ok(out)
    }

    fn encode_with_depth(&self, out: &mut Vec<u8>, depth: usize) -> Result<(), Error> {
        if depth >= MAX_DATA_ELEMENT_DEPTH {
            return Err(Error::OutOfRange);
        }
        match self {
            Self::Nil => out.push(0x00),
            Self::U8(v) => {
                out.push(1 << 3);
                out.push(*v);
            }
            Self::U16(v) => {
                out.push((1 << 3) | 1);
                out.extend_from_slice(&v.to_be_bytes());
            }
            Self::U32(v) => {
                out.push((1 << 3) | 2);
                out.extend_from_slice(&v.to_be_bytes());
            }
            Self::U64(v) => {
                out.push((1 << 3) | 3);
                out.extend_from_slice(&v.to_be_bytes());
            }
            Self::U128(v) => {
                out.push((1 << 3) | 4);
                out.extend_from_slice(&v.to_be_bytes());
            }
            Self::I8(v) => {
                out.push(2 << 3);
                out.push(*v as u8);
            }
            Self::I16(v) => {
                out.push((2 << 3) | 1);
                out.extend_from_slice(&v.to_be_bytes());
            }
            Self::I32(v) => {
                out.push((2 << 3) | 2);
                out.extend_from_slice(&v.to_be_bytes());
            }
            Self::I64(v) => {
                out.push((2 << 3) | 3);
                out.extend_from_slice(&v.to_be_bytes());
            }
            Self::I128(v) => {
                out.push((2 << 3) | 4);
                out.extend_from_slice(&v.to_be_bytes());
            }
            Self::Uuid(uuid) => match uuid {
                SdpUuid::Uuid16(v) => {
                    out.push((3 << 3) | 1);
                    out.extend_from_slice(&v.to_be_bytes());
                }
                SdpUuid::Uuid32(v) => {
                    out.push((3 << 3) | 2);
                    out.extend_from_slice(&v.to_be_bytes());
                }
                SdpUuid::Uuid128(b) => {
                    out.push((3 << 3) | 4);
                    out.extend_from_slice(b);
                }
            },
            Self::Text(bytes) => {
                encode_var_len_header(4, bytes.len(), out)?;
                out.extend_from_slice(bytes);
            }
            Self::Bool(b) => {
                out.push(5 << 3);
                out.push(u8::from(*b));
            }
            Self::Sequence(items) => {
                let mut body = Vec::new();
                for item in items {
                    item.encode_with_depth(&mut body, depth + 1)?;
                }
                encode_var_len_header(6, body.len(), out)?;
                out.extend_from_slice(&body);
            }
            Self::Alternative(items) => {
                let mut body = Vec::new();
                for item in items {
                    item.encode_with_depth(&mut body, depth + 1)?;
                }
                encode_var_len_header(7, body.len(), out)?;
                out.extend_from_slice(&body);
            }
            Self::Url(bytes) => {
                encode_var_len_header(8, bytes.len(), out)?;
                out.extend_from_slice(bytes);
            }
        }
        Ok(())
    }

    /// Decodes a single [`DataElement`] from the start of `buf`, returning `(element, consumed)`.
    pub fn decode(buf: &[u8]) -> Result<(Self, usize), Error> {
        Self::decode_with_depth(buf, 0)
    }

    /// Decodes a single [`DataElement`] that must consume the entire slice `buf`.
    pub fn decode_exact(buf: &[u8]) -> Result<Self, Error> {
        let (de, used) = Self::decode(buf)?;
        if used != buf.len() {
            return Err(Error::InvalidLength);
        }
        Ok(de)
    }

    fn decode_with_depth(buf: &[u8], depth: usize) -> Result<(Self, usize), Error> {
        if depth >= MAX_DATA_ELEMENT_DEPTH {
            return Err(Error::OutOfRange);
        }
        let header = *buf.first().ok_or(Error::BufferTooShort)?;
        let type_desc = header >> 3;
        let size_desc = header & 0x07;

        let (hdr_len, data_len) = match (type_desc, size_desc) {
            (0, 0) => (1usize, 0usize),
            (0, _) => return Err(Error::InvalidFormat),
            (1 | 2, 0) => (1, 1),
            (1 | 2, 1) => (1, 2),
            (1 | 2, 2) => (1, 4),
            (1 | 2, 3) => (1, 8),
            (1 | 2, 4) => (1, 16),
            (1 | 2, _) => return Err(Error::InvalidFormat),
            (3, 1) => (1, 2),
            (3, 2) => (1, 4),
            (3, 4) => (1, 16),
            (3, _) => return Err(Error::InvalidFormat),
            (5, 0) => (1, 1),
            (5, _) => return Err(Error::InvalidFormat),
            (4 | 6 | 7 | 8, 5) => {
                let len = *buf.get(1).ok_or(Error::BufferTooShort)? as usize;
                (2, len)
            }
            (4 | 6 | 7 | 8, 6) => {
                let b = buf.get(1..3).ok_or(Error::BufferTooShort)?;
                (3, u16::from_be_bytes([b[0], b[1]]) as usize)
            }
            (4 | 6 | 7 | 8, 7) => {
                let b = buf.get(1..5).ok_or(Error::BufferTooShort)?;
                (5, u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize)
            }
            (4 | 6 | 7 | 8, _) => return Err(Error::InvalidFormat),
            _ => return Err(Error::InvalidFormat),
        };

        if data_len > MAX_SDP_PAYLOAD_LEN {
            return Err(Error::OutOfRange);
        }
        let end = hdr_len.checked_add(data_len).ok_or(Error::InvalidLength)?;
        let payload = buf.get(hdr_len..end).ok_or(Error::BufferTooShort)?;

        let de = match type_desc {
            0 => Self::Nil,
            1 => match data_len {
                1 => Self::U8(payload[0]),
                2 => Self::U16(u16::from_be_bytes([payload[0], payload[1]])),
                4 => Self::U32(u32::from_be_bytes([
                    payload[0], payload[1], payload[2], payload[3],
                ])),
                8 => Self::U64(u64::from_be_bytes([
                    payload[0], payload[1], payload[2], payload[3], payload[4], payload[5],
                    payload[6], payload[7],
                ])),
                16 => {
                    let mut arr = [0u8; 16];
                    arr.copy_from_slice(payload);
                    Self::U128(u128::from_be_bytes(arr))
                }
                _ => return Err(Error::InvalidFormat),
            },
            2 => match data_len {
                1 => Self::I8(payload[0] as i8),
                2 => Self::I16(i16::from_be_bytes([payload[0], payload[1]])),
                4 => Self::I32(i32::from_be_bytes([
                    payload[0], payload[1], payload[2], payload[3],
                ])),
                8 => Self::I64(i64::from_be_bytes([
                    payload[0], payload[1], payload[2], payload[3], payload[4], payload[5],
                    payload[6], payload[7],
                ])),
                16 => {
                    let mut arr = [0u8; 16];
                    arr.copy_from_slice(payload);
                    Self::I128(i128::from_be_bytes(arr))
                }
                _ => return Err(Error::InvalidFormat),
            },
            3 => match data_len {
                2 => Self::Uuid(SdpUuid::Uuid16(u16::from_be_bytes([
                    payload[0], payload[1],
                ]))),
                4 => Self::Uuid(SdpUuid::Uuid32(u32::from_be_bytes([
                    payload[0], payload[1], payload[2], payload[3],
                ]))),
                16 => {
                    let mut arr = [0u8; 16];
                    arr.copy_from_slice(payload);
                    Self::Uuid(SdpUuid::Uuid128(arr))
                }
                _ => return Err(Error::InvalidFormat),
            },
            4 => Self::Text(payload.to_vec()),
            5 => Self::Bool(payload[0] != 0),
            6 => Self::Sequence(decode_container(payload, depth + 1)?),
            7 => Self::Alternative(decode_container(payload, depth + 1)?),
            8 => Self::Url(payload.to_vec()),
            _ => return Err(Error::InvalidFormat),
        };
        Ok((de, end))
    }

    /// Extracts an unsigned integer value up to `u64` if this is `U8`/`U16`/`U32`/`U64`.
    pub fn as_u64(&self) -> Option<u64> {
        match *self {
            Self::U8(v) => Some(v as u64),
            Self::U16(v) => Some(v as u64),
            Self::U32(v) => Some(v as u64),
            Self::U64(v) => Some(v),
            _ => None,
        }
    }

    /// Extracts a `u16` if this is `U8` or `U16` (or `U32` fitting in `u16`).
    pub fn as_u16(&self) -> Option<u16> {
        match *self {
            Self::U8(v) => Some(v as u16),
            Self::U16(v) => Some(v),
            Self::U32(v) if v <= u16::MAX as u32 => Some(v as u16),
            _ => None,
        }
    }
}

fn encode_var_len_header(type_desc: u8, len: usize, out: &mut Vec<u8>) -> Result<(), Error> {
    if len <= u8::MAX as usize {
        out.push((type_desc << 3) | 5);
        out.push(len as u8);
    } else if len <= u16::MAX as usize {
        out.push((type_desc << 3) | 6);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else if len <= u32::MAX as usize {
        out.push((type_desc << 3) | 7);
        out.extend_from_slice(&(len as u32).to_be_bytes());
    } else {
        return Err(Error::OutOfRange);
    }
    Ok(())
}

fn decode_container(mut buf: &[u8], depth: usize) -> Result<Vec<DataElement>, Error> {
    let mut items = Vec::new();
    while !buf.is_empty() {
        if items.len() >= MAX_SEQUENCE_ITEMS {
            return Err(Error::CapacityExceeded);
        }
        let (de, used) = DataElement::decode_with_depth(buf, depth)?;
        items.push(de);
        buf = &buf[used..];
    }
    Ok(items)
}

/// Decoded SDP PDU (Vol 3, Part B, Sec 4.2–4.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SdpPdu {
    /// `0x01`: `SDP_ERROR_RSP`.
    ErrorResponse {
        transaction_id: u16,
        error_code: u16,
    },
    /// `0x02`: `SDP_SERVICE_SEARCH_REQ`.
    ServiceSearchRequest {
        transaction_id: u16,
        service_search_pattern: Vec<SdpUuid>,
        max_service_record_count: u16,
        continuation_state: Vec<u8>,
    },
    /// `0x03`: `SDP_SERVICE_SEARCH_RSP`.
    ServiceSearchResponse {
        transaction_id: u16,
        total_service_record_count: u16,
        service_record_handles: Vec<u32>,
        continuation_state: Vec<u8>,
    },
    /// `0x04`: `SDP_SERVICE_ATTR_REQ`.
    ServiceAttributeRequest {
        transaction_id: u16,
        service_record_handle: u32,
        max_attr_byte_count: u16,
        attr_id_list: Vec<AttrIdFilter>,
        continuation_state: Vec<u8>,
    },
    /// `0x05`: `SDP_SERVICE_ATTR_RSP`.
    ServiceAttributeResponse {
        transaction_id: u16,
        attr_list_bytes: Vec<u8>,
        continuation_state: Vec<u8>,
    },
    /// `0x06`: `SDP_SERVICE_SEARCH_ATTR_REQ`.
    ServiceSearchAttributeRequest {
        transaction_id: u16,
        service_search_pattern: Vec<SdpUuid>,
        max_attr_byte_count: u16,
        attr_id_list: Vec<AttrIdFilter>,
        continuation_state: Vec<u8>,
    },
    /// `0x07`: `SDP_SERVICE_SEARCH_ATTR_RSP`.
    ServiceSearchAttributeResponse {
        transaction_id: u16,
        attr_lists_bytes: Vec<u8>,
        continuation_state: Vec<u8>,
    },
}

/// Attribute ID filter element inside `AttributeIDList` (Vol 3, Part B, Sec 4.6.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttrIdFilter {
    Single(u16),
    Range { start: u16, end: u16 },
}

impl AttrIdFilter {
    /// Returns `true` if `id` matches this single ID or inclusive range.
    pub const fn matches(self, id: u16) -> bool {
        match self {
            Self::Single(x) => id == x,
            Self::Range { start, end } => id >= start && id <= end,
        }
    }

    fn to_data_element(self) -> DataElement {
        match self {
            Self::Single(id) => DataElement::U16(id),
            Self::Range { start, end } => {
                DataElement::U32(((start as u32) << 16) | (end as u32))
            }
        }
    }
}

fn encode_cont_state(cont: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
    if cont.len() > MAX_CONTINUATION_LEN {
        return Err(Error::OutOfRange);
    }
    out.push(cont.len() as u8);
    out.extend_from_slice(cont);
    Ok(())
}

fn decode_cont_state(buf: &[u8]) -> Result<(Vec<u8>, usize), Error> {
    let count = *buf.first().ok_or(Error::BufferTooShort)? as usize;
    if count > MAX_CONTINUATION_LEN {
        return Err(Error::InvalidLength);
    }
    let end = 1 + count;
    let bytes = buf.get(1..end).ok_or(Error::BufferTooShort)?;
    Ok((bytes.to_vec(), end))
}

fn parse_uuid_seq(de: &DataElement) -> Result<Vec<SdpUuid>, Error> {
    let DataElement::Sequence(items) = de else {
        return Err(Error::InvalidFormat);
    };
    if items.is_empty() || items.len() > 12 {
        return Err(Error::InvalidLength);
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let DataElement::Uuid(u) = item else {
            return Err(Error::InvalidFormat);
        };
        out.push(*u);
    }
    Ok(out)
}

fn parse_attr_id_list(de: &DataElement) -> Result<Vec<AttrIdFilter>, Error> {
    let DataElement::Sequence(items) = de else {
        return Err(Error::InvalidFormat);
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match *item {
            DataElement::U16(id) => out.push(AttrIdFilter::Single(id)),
            DataElement::U32(r) => {
                let start = (r >> 16) as u16;
                let end = (r & 0xFFFF) as u16;
                if start > end {
                    return Err(Error::InvalidFormat);
                }
                out.push(AttrIdFilter::Range { start, end });
            }
            _ => return Err(Error::InvalidFormat),
        }
    }
    Ok(out)
}

impl SdpPdu {
    /// Encodes this SDP PDU (5-byte header + parameters) into a byte vector.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut params = Vec::new();
        let (id, tx_id) = match self {
            Self::ErrorResponse {
                transaction_id,
                error_code,
            } => {
                params.extend_from_slice(&error_code.to_be_bytes());
                (pdu_id::ERROR_RSP, *transaction_id)
            }
            Self::ServiceSearchRequest {
                transaction_id,
                service_search_pattern,
                max_service_record_count,
                continuation_state,
            } => {
                let seq = DataElement::Sequence(
                    service_search_pattern
                        .iter()
                        .copied()
                        .map(DataElement::Uuid)
                        .collect(),
                );
                seq.encode_into(&mut params)?;
                params.extend_from_slice(&max_service_record_count.to_be_bytes());
                encode_cont_state(continuation_state, &mut params)?;
                (pdu_id::SERVICE_SEARCH_REQ, *transaction_id)
            }
            Self::ServiceSearchResponse {
                transaction_id,
                total_service_record_count,
                service_record_handles,
                continuation_state,
            } => {
                if service_record_handles.len() > u16::MAX as usize {
                    return Err(Error::OutOfRange);
                }
                params.extend_from_slice(&total_service_record_count.to_be_bytes());
                params.extend_from_slice(&(service_record_handles.len() as u16).to_be_bytes());
                for h in service_record_handles {
                    params.extend_from_slice(&h.to_be_bytes());
                }
                encode_cont_state(continuation_state, &mut params)?;
                (pdu_id::SERVICE_SEARCH_RSP, *transaction_id)
            }
            Self::ServiceAttributeRequest {
                transaction_id,
                service_record_handle,
                max_attr_byte_count,
                attr_id_list,
                continuation_state,
            } => {
                params.extend_from_slice(&service_record_handle.to_be_bytes());
                params.extend_from_slice(&max_attr_byte_count.to_be_bytes());
                let seq = DataElement::Sequence(
                    attr_id_list.iter().map(|a| a.to_data_element()).collect(),
                );
                seq.encode_into(&mut params)?;
                encode_cont_state(continuation_state, &mut params)?;
                (pdu_id::SERVICE_ATTR_REQ, *transaction_id)
            }
            Self::ServiceAttributeResponse {
                transaction_id,
                attr_list_bytes,
                continuation_state,
            } => {
                if attr_list_bytes.len() > u16::MAX as usize {
                    return Err(Error::OutOfRange);
                }
                params.extend_from_slice(&(attr_list_bytes.len() as u16).to_be_bytes());
                params.extend_from_slice(attr_list_bytes);
                encode_cont_state(continuation_state, &mut params)?;
                (pdu_id::SERVICE_ATTR_RSP, *transaction_id)
            }
            Self::ServiceSearchAttributeRequest {
                transaction_id,
                service_search_pattern,
                max_attr_byte_count,
                attr_id_list,
                continuation_state,
            } => {
                let pat = DataElement::Sequence(
                    service_search_pattern
                        .iter()
                        .copied()
                        .map(DataElement::Uuid)
                        .collect(),
                );
                pat.encode_into(&mut params)?;
                params.extend_from_slice(&max_attr_byte_count.to_be_bytes());
                let attrs = DataElement::Sequence(
                    attr_id_list.iter().map(|a| a.to_data_element()).collect(),
                );
                attrs.encode_into(&mut params)?;
                encode_cont_state(continuation_state, &mut params)?;
                (pdu_id::SERVICE_SEARCH_ATTR_REQ, *transaction_id)
            }
            Self::ServiceSearchAttributeResponse {
                transaction_id,
                attr_lists_bytes,
                continuation_state,
            } => {
                if attr_lists_bytes.len() > u16::MAX as usize {
                    return Err(Error::OutOfRange);
                }
                params.extend_from_slice(&(attr_lists_bytes.len() as u16).to_be_bytes());
                params.extend_from_slice(attr_lists_bytes);
                encode_cont_state(continuation_state, &mut params)?;
                (pdu_id::SERVICE_SEARCH_ATTR_RSP, *transaction_id)
            }
        };

        if params.len() > u16::MAX as usize {
            return Err(Error::InvalidLength);
        }
        let mut out = Vec::with_capacity(5 + params.len());
        out.push(id);
        out.extend_from_slice(&tx_id.to_be_bytes());
        out.extend_from_slice(&(params.len() as u16).to_be_bytes());
        out.extend_from_slice(&params);
        Ok(out)
    }

    /// Decodes a complete SDP PDU from `buf`.
    pub fn decode(buf: &[u8]) -> Result<Self, Error> {
        if buf.len() < 5 {
            return Err(Error::BufferTooShort);
        }
        let id = buf[0];
        let transaction_id = u16::from_be_bytes([buf[1], buf[2]]);
        let param_len = u16::from_be_bytes([buf[3], buf[4]]) as usize;
        if buf.len() != 5 + param_len {
            return Err(Error::InvalidLength);
        }
        let params = &buf[5..];

        match id {
            pdu_id::ERROR_RSP => {
                if params.len() < 2 {
                    return Err(Error::InvalidLength);
                }
                Ok(Self::ErrorResponse {
                    transaction_id,
                    error_code: u16::from_be_bytes([params[0], params[1]]),
                })
            }
            pdu_id::SERVICE_SEARCH_REQ => {
                let (pat_de, used) = DataElement::decode(params)?;
                let service_search_pattern = parse_uuid_seq(&pat_de)?;
                let rest = params.get(used..).ok_or(Error::BufferTooShort)?;
                if rest.len() < 3 {
                    return Err(Error::BufferTooShort);
                }
                let max_service_record_count = u16::from_be_bytes([rest[0], rest[1]]);
                let (continuation_state, cont_used) = decode_cont_state(&rest[2..])?;
                if 2 + cont_used != rest.len() {
                    return Err(Error::InvalidLength);
                }
                Ok(Self::ServiceSearchRequest {
                    transaction_id,
                    service_search_pattern,
                    max_service_record_count,
                    continuation_state,
                })
            }
            pdu_id::SERVICE_SEARCH_RSP => {
                if params.len() < 5 {
                    return Err(Error::BufferTooShort);
                }
                let total_service_record_count = u16::from_be_bytes([params[0], params[1]]);
                let cur_count = u16::from_be_bytes([params[2], params[3]]) as usize;
                let handles_end = 4 + cur_count.checked_mul(4).ok_or(Error::InvalidLength)?;
                let handles_bytes = params.get(4..handles_end).ok_or(Error::BufferTooShort)?;
                let mut handles = Vec::with_capacity(cur_count);
                for chunk in handles_bytes.as_chunks::<4>().0 {
                    handles.push(u32::from_be_bytes(*chunk));
                }
                let (continuation_state, cont_used) = decode_cont_state(&params[handles_end..])?;
                if handles_end + cont_used != params.len() {
                    return Err(Error::InvalidLength);
                }
                Ok(Self::ServiceSearchResponse {
                    transaction_id,
                    total_service_record_count,
                    service_record_handles: handles,
                    continuation_state,
                })
            }
            pdu_id::SERVICE_ATTR_REQ => {
                if params.len() < 6 {
                    return Err(Error::BufferTooShort);
                }
                let service_record_handle =
                    u32::from_be_bytes([params[0], params[1], params[2], params[3]]);
                let max_attr_byte_count = u16::from_be_bytes([params[4], params[5]]);
                let (attrs_de, used) = DataElement::decode(&params[6..])?;
                let attr_id_list = parse_attr_id_list(&attrs_de)?;
                let (continuation_state, cont_used) = decode_cont_state(&params[6 + used..])?;
                if 6 + used + cont_used != params.len() {
                    return Err(Error::InvalidLength);
                }
                Ok(Self::ServiceAttributeRequest {
                    transaction_id,
                    service_record_handle,
                    max_attr_byte_count,
                    attr_id_list,
                    continuation_state,
                })
            }
            pdu_id::SERVICE_ATTR_RSP => {
                if params.len() < 3 {
                    return Err(Error::BufferTooShort);
                }
                let count = u16::from_be_bytes([params[0], params[1]]) as usize;
                let end = 2 + count;
                let bytes = params.get(2..end).ok_or(Error::BufferTooShort)?;
                let (continuation_state, cont_used) = decode_cont_state(&params[end..])?;
                if end + cont_used != params.len() {
                    return Err(Error::InvalidLength);
                }
                Ok(Self::ServiceAttributeResponse {
                    transaction_id,
                    attr_list_bytes: bytes.to_vec(),
                    continuation_state,
                })
            }
            pdu_id::SERVICE_SEARCH_ATTR_REQ => {
                let (pat_de, used1) = DataElement::decode(params)?;
                let service_search_pattern = parse_uuid_seq(&pat_de)?;
                let rest = params.get(used1..).ok_or(Error::BufferTooShort)?;
                if rest.len() < 3 {
                    return Err(Error::BufferTooShort);
                }
                let max_attr_byte_count = u16::from_be_bytes([rest[0], rest[1]]);
                let (attrs_de, used2) = DataElement::decode(&rest[2..])?;
                let attr_id_list = parse_attr_id_list(&attrs_de)?;
                let (continuation_state, cont_used) = decode_cont_state(&rest[2 + used2..])?;
                if 2 + used2 + cont_used != rest.len() {
                    return Err(Error::InvalidLength);
                }
                Ok(Self::ServiceSearchAttributeRequest {
                    transaction_id,
                    service_search_pattern,
                    max_attr_byte_count,
                    attr_id_list,
                    continuation_state,
                })
            }
            pdu_id::SERVICE_SEARCH_ATTR_RSP => {
                if params.len() < 3 {
                    return Err(Error::BufferTooShort);
                }
                let count = u16::from_be_bytes([params[0], params[1]]) as usize;
                let end = 2 + count;
                let bytes = params.get(2..end).ok_or(Error::BufferTooShort)?;
                let (continuation_state, cont_used) = decode_cont_state(&params[end..])?;
                if end + cont_used != params.len() {
                    return Err(Error::InvalidLength);
                }
                Ok(Self::ServiceSearchAttributeResponse {
                    transaction_id,
                    attr_lists_bytes: bytes.to_vec(),
                    continuation_state,
                })
            }
            _ => Err(Error::InvalidFormat),
        }
    }
}

/// Parsed A2DP Audio Sink SDP record (A2DP Spec v1.3/v1.4, Sec 5.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSinkRecord {
    pub service_record_handle: Option<u32>,
    /// L2CAP PSM for AVDTP signalling (typically `0x0019`).
    pub avdtp_psm: u16,
    /// AVDTP version (BCD, e.g., `0x0103` = v1.3, `0x0102` = v1.2).
    pub avdtp_version: u16,
    /// A2DP profile version (BCD, e.g., `0x0103` = v1.3), if advertised.
    pub a2dp_version: Option<u16>,
    /// A2DP Audio Sink Supported Features bitmask (`0x0311`, Table 5.2).
    pub supported_features: Option<u16>,
    /// Optional human-readable service name bytes (`0x0100`).
    pub service_name: Option<Vec<u8>>,
}

/// Parses one attribute list (`Sequence([attr_id, value, ...])`) into an [`AudioSinkRecord`],
/// returning `Ok(None)` if the record does not advertise AVDTP or Audio Sink.
pub fn parse_audio_sink_attributes(attrs: &[DataElement]) -> Result<Option<AudioSinkRecord>, Error> {
    if !attrs.len().is_multiple_of(2) {
        return Err(Error::InvalidFormat);
    }
    let mut handle: Option<u32> = None;
    let mut is_sink: Option<bool> = None;
    let mut avdtp_psm: Option<u16> = None;
    let mut avdtp_version: Option<u16> = None;
    let mut a2dp_version: Option<u16> = None;
    let mut supported_features: Option<u16> = None;
    let mut service_name: Option<Vec<u8>> = None;

    for pair in attrs.as_chunks::<2>().0 {
        let Some(id) = pair[0].as_u16() else {
            return Err(Error::InvalidFormat);
        };
        let val = &pair[1];
        match id {
            attr_id::SERVICE_RECORD_HANDLE => {
                if let Some(h) = val.as_u64() {
                    handle = u32::try_from(h).ok();
                }
            }
            attr_id::SERVICE_CLASS_ID_LIST => {
                if let DataElement::Sequence(classes) = val {
                    let found = classes.iter().any(|c| {
                        matches!(c, DataElement::Uuid(u) if u.matches(SdpUuid::Uuid16(uuid16::AUDIO_SINK)))
                    });
                    is_sink = Some(found);
                }
            }
            attr_id::PROTOCOL_DESCRIPTOR_LIST => {
                if let DataElement::Sequence(protos) = val {
                    for proto in protos {
                        let DataElement::Sequence(elems) = proto else {
                            continue;
                        };
                        let Some(DataElement::Uuid(u)) = elems.first() else {
                            continue;
                        };
                        if u.matches(SdpUuid::Uuid16(uuid16::L2CAP))
                            && let Some(psm) = elems.get(1).and_then(DataElement::as_u16)
                        {
                            avdtp_psm = Some(psm);
                        } else if u.matches(SdpUuid::Uuid16(uuid16::AVDTP))
                            && let Some(ver) = elems.get(1).and_then(DataElement::as_u16)
                        {
                            avdtp_version = Some(ver);
                        }
                    }
                }
            }
            attr_id::BLUETOOTH_PROFILE_DESCRIPTOR_LIST => {
                if let DataElement::Sequence(profiles) = val {
                    for prof in profiles {
                        let DataElement::Sequence(elems) = prof else {
                            continue;
                        };
                        if let Some(DataElement::Uuid(u)) = elems.first()
                            && u.matches(SdpUuid::Uuid16(uuid16::ADVANCED_AUDIO_DISTRIBUTION))
                        {
                            a2dp_version = elems.get(1).and_then(DataElement::as_u16);
                        }
                    }
                }
            }
            attr_id::SUPPORTED_FEATURES => {
                supported_features = val.as_u16();
            }
            attr_id::SERVICE_NAME => {
                if let DataElement::Text(t) = val {
                    service_name = Some(t.clone());
                }
            }
            _ => {}
        }
    }

    if is_sink == Some(false) {
        return Ok(None);
    }
    let Some(avdtp_version) = avdtp_version else {
        return Ok(None);
    };
    Ok(Some(AudioSinkRecord {
        service_record_handle: handle,
        avdtp_psm: avdtp_psm.unwrap_or(crate::l2cap::psm::AVDTP),
        avdtp_version,
        a2dp_version,
        supported_features,
        service_name,
    }))
}

/// Parses a reassembled `AttributeLists` Data Element Sequence from a
/// `ServiceSearchAttributeResponse` into all matching [`AudioSinkRecord`]s.
pub fn parse_audio_sink_records(attr_lists_bytes: &[u8]) -> Result<Vec<AudioSinkRecord>, Error> {
    let outer = DataElement::decode_exact(attr_lists_bytes)?;
    let DataElement::Sequence(records) = outer else {
        return Err(Error::InvalidFormat);
    };
    let mut out = Vec::new();
    for rec in records {
        let DataElement::Sequence(attrs) = rec else {
            return Err(Error::InvalidFormat);
        };
        if let Some(parsed) = parse_audio_sink_attributes(&attrs)? {
            out.push(parsed);
        }
    }
    Ok(out)
}

/// Outcome of feeding a response PDU into [`SdpClient`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SdpClientAction {
    /// Continuation state was non-empty; send the next request PDU to continue fetching.
    SendRequest(Vec<u8>),
    /// Query finished and returned parsed Audio Sink records.
    Complete(Vec<AudioSinkRecord>),
}

/// Stateful SDP client executing `ServiceSearchAttributeRequest` for Audio Sink (`0x110B`)
/// with automatic continuation-state reassembly (Vol 3, Part B, Sec 4.3 & 4.7).
#[derive(Debug, Clone)]
pub struct SdpClient {
    next_tx_id: u16,
    pending_tx_id: Option<u16>,
    max_attr_byte_count: u16,
    search_uuid: u16,
    accumulated: Vec<u8>,
    rounds: usize,
}

impl Default for SdpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl SdpClient {
    /// Creates an idle [`SdpClient`].
    pub const fn new() -> Self {
        Self {
            next_tx_id: 1,
            pending_tx_id: None,
            max_attr_byte_count: 512,
            search_uuid: uuid16::AUDIO_SINK,
            accumulated: Vec::new(),
            rounds: 0,
        }
    }

    /// Starts a `ServiceSearchAttributeRequest` for Audio Sink (`0x110B`), requesting all
    /// attributes (`0x0000..=0xFFFF`).
    pub fn start_audio_sink_search(&mut self, max_attr_byte_count: u16) -> Result<Vec<u8>, Error> {
        self.start_search(uuid16::AUDIO_SINK, max_attr_byte_count)
    }

    /// Starts a `ServiceSearchAttributeRequest` for `service_uuid`.
    pub fn start_search(
        &mut self,
        service_uuid: u16,
        max_attr_byte_count: u16,
    ) -> Result<Vec<u8>, Error> {
        if max_attr_byte_count < MIN_MAX_ATTR_BYTE_COUNT {
            return Err(Error::OutOfRange);
        }
        self.accumulated.clear();
        self.rounds = 0;
        self.search_uuid = service_uuid;
        self.max_attr_byte_count = max_attr_byte_count;
        self.build_request(&[])
    }

    fn build_request(&mut self, continuation_state: &[u8]) -> Result<Vec<u8>, Error> {
        let tx_id = self.next_tx_id;
        self.next_tx_id = self.next_tx_id.wrapping_add(1).max(1);
        self.pending_tx_id = Some(tx_id);
        SdpPdu::ServiceSearchAttributeRequest {
            transaction_id: tx_id,
            service_search_pattern: alloc::vec![SdpUuid::Uuid16(self.search_uuid)],
            max_attr_byte_count: self.max_attr_byte_count,
            attr_id_list: alloc::vec![AttrIdFilter::Range {
                start: 0x0000,
                end: 0xFFFF,
            }],
            continuation_state: continuation_state.to_vec(),
        }
        .encode()
    }

    /// Processes an incoming SDP response PDU from the peer.
    pub fn on_response(&mut self, pdu_bytes: &[u8]) -> Result<SdpClientAction, Error> {
        let expected_tx = self.pending_tx_id.ok_or(Error::InvalidState)?;
        let pdu = SdpPdu::decode(pdu_bytes)?;
        match pdu {
            SdpPdu::ErrorResponse { transaction_id, .. } => {
                if transaction_id != expected_tx {
                    return Err(Error::InvalidFormat);
                }
                self.pending_tx_id = None;
                self.accumulated.clear();
                Err(Error::InvalidState)
            }
            SdpPdu::ServiceSearchAttributeResponse {
                transaction_id,
                attr_lists_bytes,
                continuation_state,
            } => {
                if transaction_id != expected_tx {
                    return Err(Error::InvalidFormat);
                }
                if self
                    .accumulated
                    .len()
                    .checked_add(attr_lists_bytes.len())
                    .is_none_or(|n| n > MAX_SDP_PAYLOAD_LEN)
                {
                    self.pending_tx_id = None;
                    self.accumulated.clear();
                    return Err(Error::OutOfRange);
                }
                self.accumulated.extend_from_slice(&attr_lists_bytes);

                if !continuation_state.is_empty() {
                    self.rounds += 1;
                    if self.rounds >= MAX_CONTINUATION_ROUNDS {
                        self.pending_tx_id = None;
                        self.accumulated.clear();
                        return Err(Error::OutOfRange);
                    }
                    let next = self.build_request(&continuation_state)?;
                    return Ok(SdpClientAction::SendRequest(next));
                }

                self.pending_tx_id = None;
                let records = parse_audio_sink_records(&self.accumulated)?;
                self.accumulated.clear();
                Ok(SdpClientAction::Complete(records))
            }
            _ => Err(Error::InvalidFormat),
        }
    }
}

/// One SDP service record hosted by [`SdpServer`].
#[derive(Debug, Clone)]
pub struct ServiceRecord {
    pub handle: u32,
    pub service_classes: Vec<SdpUuid>,
    /// Ordered `(attribute_id, value)` pairs (sorted by `attribute_id` per Vol 3, Part B, Sec 5).
    pub attributes: Vec<(u16, DataElement)>,
}

impl ServiceRecord {
    /// Builds the standard A2DP Audio Source (`0x110A`) SDP record (A2DP Spec v1.3/v1.4, Sec 5.3).
    pub fn audio_source(handle: u32, avdtp_psm: u16, avdtp_version: u16, a2dp_version: u16) -> Self {
        let attributes = alloc::vec![
            (attr_id::SERVICE_RECORD_HANDLE, DataElement::U32(handle)),
            (
                attr_id::SERVICE_CLASS_ID_LIST,
                DataElement::Sequence(alloc::vec![DataElement::Uuid(SdpUuid::Uuid16(
                    uuid16::AUDIO_SOURCE
                ))]),
            ),
            (
                attr_id::PROTOCOL_DESCRIPTOR_LIST,
                DataElement::Sequence(alloc::vec![
                    DataElement::Sequence(alloc::vec![
                        DataElement::Uuid(SdpUuid::Uuid16(uuid16::L2CAP)),
                        DataElement::U16(avdtp_psm),
                    ]),
                    DataElement::Sequence(alloc::vec![
                        DataElement::Uuid(SdpUuid::Uuid16(uuid16::AVDTP)),
                        DataElement::U16(avdtp_version),
                    ]),
                ]),
            ),
            (
                attr_id::BROWSE_GROUP_LIST,
                DataElement::Sequence(alloc::vec![DataElement::Uuid(SdpUuid::Uuid16(
                    uuid16::PUBLIC_BROWSE_ROOT
                ))]),
            ),
            (
                attr_id::BLUETOOTH_PROFILE_DESCRIPTOR_LIST,
                DataElement::Sequence(alloc::vec![DataElement::Sequence(alloc::vec![
                    DataElement::Uuid(SdpUuid::Uuid16(uuid16::ADVANCED_AUDIO_DISTRIBUTION)),
                    DataElement::U16(a2dp_version),
                ])]),
            ),
            (
                attr_id::SERVICE_NAME,
                DataElement::Text(b"vibeOS Audio Source".to_vec()),
            ),
            (
                attr_id::SUPPORTED_FEATURES,
                DataElement::U16(a2dp_features::SRC_PLAYER),
            ),
        ];
        Self {
            handle,
            service_classes: alloc::vec![
                SdpUuid::Uuid16(uuid16::AUDIO_SOURCE),
                SdpUuid::Uuid16(uuid16::ADVANCED_AUDIO_DISTRIBUTION),
                SdpUuid::Uuid16(uuid16::PUBLIC_BROWSE_ROOT),
                SdpUuid::Uuid16(uuid16::L2CAP),
                SdpUuid::Uuid16(uuid16::AVDTP),
            ],
            attributes,
        }
    }

    fn matches_pattern(&self, pattern: &[SdpUuid]) -> bool {
        pattern
            .iter()
            .all(|want| self.service_classes.iter().any(|have| have.matches(*want)))
    }

    fn encode_filtered_attrs(&self, filters: &[AttrIdFilter]) -> Result<DataElement, Error> {
        let mut items = Vec::new();
        for (id, val) in &self.attributes {
            if filters.iter().any(|f| f.matches(*id)) {
                items.push(DataElement::U16(*id));
                items.push(val.clone());
            }
        }
        Ok(DataElement::Sequence(items))
    }
}

/// Minimal SDP server answering Audio Source (`0x110A`) queries from remote headphones.
#[derive(Debug, Clone)]
pub struct SdpServer {
    records: Vec<ServiceRecord>,
}

impl Default for SdpServer {
    fn default() -> Self {
        Self::with_audio_source()
    }
}

impl SdpServer {
    /// Creates an SDP server pre-populated with the standard Audio Source (`0x110A`) record
    /// advertising AVDTP v1.3 (`0x0103`) on PSM `0x0019` and A2DP v1.3 (`0x0103`).
    pub fn with_audio_source() -> Self {
        Self {
            records: alloc::vec![ServiceRecord::audio_source(
                0x0001_0001,
                crate::l2cap::psm::AVDTP,
                0x0103,
                0x0103,
            )],
        }
    }

    /// Answers an incoming SDP request PDU with an encoded SDP response PDU.
    pub fn handle_request(&self, pdu_bytes: &[u8]) -> Result<Vec<u8>, Error> {
        let pdu = match SdpPdu::decode(pdu_bytes) {
            Ok(p) => p,
            Err(_) => {
                // If header is at least 3 bytes, echo the transaction ID in ErrorResponse.
                let tx_id = if pdu_bytes.len() >= 3 {
                    u16::from_be_bytes([pdu_bytes[1], pdu_bytes[2]])
                } else {
                    0
                };
                return SdpPdu::ErrorResponse {
                    transaction_id: tx_id,
                    error_code: sdp_error::INVALID_REQUEST_SYNTAX,
                }
                .encode();
            }
        };

        match pdu {
            SdpPdu::ServiceSearchRequest {
                transaction_id,
                service_search_pattern,
                max_service_record_count,
                continuation_state,
            } => {
                if !continuation_state.is_empty() {
                    return SdpPdu::ErrorResponse {
                        transaction_id,
                        error_code: sdp_error::INVALID_CONTINUATION_STATE,
                    }
                    .encode();
                }
                let mut handles: Vec<u32> = self
                    .records
                    .iter()
                    .filter(|r| r.matches_pattern(&service_search_pattern))
                    .map(|r| r.handle)
                    .collect();
                let total = handles.len() as u16;
                handles.truncate(max_service_record_count as usize);
                SdpPdu::ServiceSearchResponse {
                    transaction_id,
                    total_service_record_count: total,
                    service_record_handles: handles,
                    continuation_state: Vec::new(),
                }
                .encode()
            }
            SdpPdu::ServiceAttributeRequest {
                transaction_id,
                service_record_handle,
                max_attr_byte_count,
                attr_id_list,
                continuation_state,
            } => {
                if max_attr_byte_count < MIN_MAX_ATTR_BYTE_COUNT {
                    return SdpPdu::ErrorResponse {
                        transaction_id,
                        error_code: sdp_error::INVALID_REQUEST_SYNTAX,
                    }
                    .encode();
                }
                let Some(rec) = self
                    .records
                    .iter()
                    .find(|r| r.handle == service_record_handle)
                else {
                    return SdpPdu::ErrorResponse {
                        transaction_id,
                        error_code: sdp_error::INVALID_SERVICE_RECORD_HANDLE,
                    }
                    .encode();
                };
                let full = rec.encode_filtered_attrs(&attr_id_list)?.encode()?;
                let Some((slice, next_cont)) =
                    slice_with_continuation(&full, max_attr_byte_count as usize, &continuation_state)
                else {
                    return SdpPdu::ErrorResponse {
                        transaction_id,
                        error_code: sdp_error::INVALID_CONTINUATION_STATE,
                    }
                    .encode();
                };
                SdpPdu::ServiceAttributeResponse {
                    transaction_id,
                    attr_list_bytes: slice,
                    continuation_state: next_cont,
                }
                .encode()
            }
            SdpPdu::ServiceSearchAttributeRequest {
                transaction_id,
                service_search_pattern,
                max_attr_byte_count,
                attr_id_list,
                continuation_state,
            } => {
                if max_attr_byte_count < MIN_MAX_ATTR_BYTE_COUNT {
                    return SdpPdu::ErrorResponse {
                        transaction_id,
                        error_code: sdp_error::INVALID_REQUEST_SYNTAX,
                    }
                    .encode();
                }
                let mut seq = Vec::new();
                for rec in self
                    .records
                    .iter()
                    .filter(|r| r.matches_pattern(&service_search_pattern))
                {
                    let list = rec.encode_filtered_attrs(&attr_id_list)?;
                    if let DataElement::Sequence(ref items) = list
                        && !items.is_empty()
                    {
                        seq.push(list);
                    }
                }
                let full = DataElement::Sequence(seq).encode()?;
                let Some((slice, next_cont)) =
                    slice_with_continuation(&full, max_attr_byte_count as usize, &continuation_state)
                else {
                    return SdpPdu::ErrorResponse {
                        transaction_id,
                        error_code: sdp_error::INVALID_CONTINUATION_STATE,
                    }
                    .encode();
                };
                SdpPdu::ServiceSearchAttributeResponse {
                    transaction_id,
                    attr_lists_bytes: slice,
                    continuation_state: next_cont,
                }
                .encode()
            }
            _ => SdpPdu::ErrorResponse {
                transaction_id: 0,
                error_code: sdp_error::INVALID_REQUEST_SYNTAX,
            }
            .encode(),
        }
    }
}

fn slice_with_continuation(
    full: &[u8],
    max_bytes: usize,
    cont: &[u8],
) -> Option<(Vec<u8>, Vec<u8>)> {
    let offset = if cont.is_empty() {
        0usize
    } else if cont.len() == 4 {
        let off = u32::from_be_bytes([cont[0], cont[1], cont[2], cont[3]]) as usize;
        if off == 0 || off >= full.len() {
            return None;
        }
        off
    } else {
        return None;
    };

    let end = offset.saturating_add(max_bytes).min(full.len());
    let slice = full[offset..end].to_vec();
    let next_cont = if end < full.len() {
        (end as u32).to_be_bytes().to_vec()
    } else {
        Vec::new()
    };
    Some((slice, next_cont))
}
