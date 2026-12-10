//! L2CAP Basic Mode, bounded ACL fragmentation/reassembly, and signaling channel.
//!
//! Reference: Bluetooth Core Specification v5.4:
//! - Vol 3, Part A, Sec 2.1 (Channel Identifiers)
//! - Vol 3, Part A, Sec 3.1 (Basic L2CAP Mode)
//! - Vol 3, Part A, Sec 4.1–4.11 (Signaling Packet Formats)
//! - Vol 3, Part A, Sec 5.1 (MTU Configuration Option)
//! - Vol 4, Part E, Sec 5.4.2 (HCI ACL Data Packets: PB/BC flags)

use alloc::vec::Vec;

use crate::host::AclPacket;
use crate::{Error, read_u16_le};

/// Fixed L2CAP Channel Identifiers (Vol 3, Part A, Sec 2.1).
pub mod cid {
    /// BR/EDR L2CAP Signaling channel (`0x0001`).
    pub const SIGNALING: u16 = 0x0001;
    /// Connectionless reception channel (`0x0002`).
    pub const CONNECTIONLESS: u16 = 0x0002;
    /// First dynamically allocated CID (`0x0040`).
    pub const DYNAMIC_START: u16 = 0x0040;
}

/// Well-known Protocol/Service Multiplexers (Bluetooth Assigned Numbers / Vol 3, Part A, Sec 4.2).
pub mod psm {
    /// Service Discovery Protocol (`0x0001`).
    pub const SDP: u16 = 0x0001;
    /// Classic HID Control channel (`0x0011`, 17).
    pub const HID_CONTROL: u16 = 0x0011;
    /// Classic HID Interrupt channel (`0x0013`, 19).
    pub const HID_INTERRUPT: u16 = 0x0013;
    /// Audio/Video Distribution Transport Protocol (`0x0019`, 25).
    pub const AVDTP: u16 = 0x0019;
}

/// HCI ACL Packet Boundary (PB) flags (Vol 4, Part E, Sec 5.4.2).
pub mod pb {
    /// First non-automatically-flushable packet of a higher-layer message (Host -> Controller).
    pub const FIRST_NON_FLUSH: u8 = 0b00;
    /// Continuing fragment of a higher-layer message.
    pub const CONTINUING: u8 = 0b01;
    /// First automatically-flushable packet of a higher-layer message.
    pub const FIRST_AUTO_FLUSH: u8 = 0b10;
}

/// L2CAP Signaling Command Codes (Vol 3, Part A, Sec 4).
pub mod sig_code {
    pub const COMMAND_REJECT: u8 = 0x01;
    pub const CONNECTION_REQUEST: u8 = 0x02;
    pub const CONNECTION_RESPONSE: u8 = 0x03;
    pub const CONFIGURATION_REQUEST: u8 = 0x04;
    pub const CONFIGURATION_RESPONSE: u8 = 0x05;
    pub const DISCONNECTION_REQUEST: u8 = 0x06;
    pub const DISCONNECTION_RESPONSE: u8 = 0x07;
    pub const ECHO_REQUEST: u8 = 0x08;
    pub const ECHO_RESPONSE: u8 = 0x09;
    pub const INFORMATION_REQUEST: u8 = 0x0A;
    pub const INFORMATION_RESPONSE: u8 = 0x0B;
}

/// L2CAP Connection Response result codes (Vol 3, Part A, Sec 4.3).
pub mod conn_result {
    pub const SUCCESS: u16 = 0x0000;
    pub const PENDING: u16 = 0x0001;
    pub const PSM_NOT_SUPPORTED: u16 = 0x0002;
    pub const SECURITY_BLOCK: u16 = 0x0003;
    pub const NO_RESOURCES: u16 = 0x0004;
}

/// L2CAP Configuration Response result codes (Vol 3, Part A, Sec 4.5).
pub mod cfg_result {
    pub const SUCCESS: u16 = 0x0000;
    pub const UNACCEPTABLE_PARAMETERS: u16 = 0x0001;
    pub const REJECTED: u16 = 0x0002;
    pub const UNKNOWN_OPTIONS: u16 = 0x0003;
}

/// L2CAP Information Request / Response types (Vol 3, Part A, Sec 4.10–4.11).
pub mod info_type {
    pub const CONNECTIONLESS_MTU: u16 = 0x0001;
    pub const EXTENDED_FEATURES: u16 = 0x0002;
    pub const FIXED_CHANNELS: u16 = 0x0003;
}

/// L2CAP Information Response result codes (Vol 3, Part A, Sec 4.11).
pub mod info_result {
    pub const SUCCESS: u16 = 0x0000;
    pub const NOT_SUPPORTED: u16 = 0x0001;
}

/// Default BR/EDR L2CAP MTU (Vol 3, Part A, Sec 5.1).
pub const DEFAULT_MTU: u16 = 672;

/// Minimum BR/EDR L2CAP MTU (Vol 3, Part A, Sec 5.1).
pub const MIN_MTU: u16 = 48;

/// Default maximum L2CAP SDU payload accepted by [`AclReassembler`].
pub const DEFAULT_MAX_SDU_LEN: usize = 2048;

/// Hard ceiling for L2CAP SDU reassembly buffers.
pub const HARD_MAX_SDU_LEN: usize = 4096;

/// Maximum simultaneous partial reassembly streams (one per ACL connection handle).
pub const MAX_REASSEMBLY_STREAMS: usize = 16;

/// Maximum simultaneous dynamic L2CAP channels tracked by [`L2capManager`].
pub const MAX_CHANNELS: usize = 32;

/// L2CAP Basic Mode PDU (`length + cid + payload`, Vol 3, Part A, Sec 3.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct L2capPdu {
    pub handle: u16,
    pub cid: u16,
    pub payload: Vec<u8>,
}

/// Fragments an L2CAP Basic Mode PDU into one or more HCI ACL packets of at most `max_acl_len`
/// bytes each (Vol 3, Part A, Sec 3.1 & Vol 4, Part E, Sec 5.4.2).
pub fn fragment_pdu(
    handle: u16,
    cid: u16,
    payload: &[u8],
    max_acl_len: usize,
) -> Result<Vec<AclPacket>, Error> {
    if max_acl_len < 4 {
        return Err(Error::OutOfRange);
    }
    if payload.len() > u16::MAX as usize {
        return Err(Error::InvalidLength);
    }
    let mut full = Vec::with_capacity(4 + payload.len());
    full.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    full.extend_from_slice(&cid.to_le_bytes());
    full.extend_from_slice(payload);

    let mut out = Vec::with_capacity(full.len().div_ceil(max_acl_len));
    for (idx, chunk) in full.chunks(max_acl_len).enumerate() {
        out.push(AclPacket {
            handle,
            pb_flag: if idx == 0 {
                pb::FIRST_NON_FLUSH
            } else {
                pb::CONTINUING
            },
            bc_flag: 0,
            data: chunk.to_vec(),
        });
    }
    Ok(out)
}

#[derive(Debug)]
struct PartialPdu {
    handle: u16,
    cid: u16,
    expected_len: usize,
    buf: Vec<u8>,
}

/// Bounded per-handle ACL-to-L2CAP reassembler.
///
/// Enforces strict length checks on first and continuing fragments and discards corrupted
/// assemblies immediately without allocating past `max_sdu_len`.
#[derive(Debug)]
pub struct AclReassembler {
    max_sdu_len: usize,
    streams: Vec<PartialPdu>,
}

impl Default for AclReassembler {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_SDU_LEN)
    }
}

impl AclReassembler {
    /// Creates a reassembler rejecting L2CAP PDUs larger than `max_sdu_len` (clamped to [`HARD_MAX_SDU_LEN`]).
    pub fn new(max_sdu_len: usize) -> Self {
        Self {
            max_sdu_len: max_sdu_len.min(HARD_MAX_SDU_LEN),
            streams: Vec::new(),
        }
    }

    /// Drops any in-progress reassembly buffer for `handle` (e.g., on disconnection).
    pub fn remove_handle(&mut self, handle: u16) {
        self.streams.retain(|s| s.handle != handle);
    }

    /// Feeds one HCI ACL packet and returns `Ok(Some(pdu))` once a full L2CAP PDU is reassembled.
    pub fn push(&mut self, pkt: &AclPacket) -> Result<Option<L2capPdu>, Error> {
        match pkt.pb_flag {
            pb::FIRST_AUTO_FLUSH | pb::FIRST_NON_FLUSH => {
                // Starting a new PDU always drops any stale incomplete assembly for this handle.
                self.remove_handle(pkt.handle);
                if pkt.data.len() < 4 {
                    return Err(Error::BufferTooShort);
                }
                let expected_len = read_u16_le(&pkt.data, 0)? as usize;
                let cid = read_u16_le(&pkt.data, 2)?;
                if expected_len > self.max_sdu_len {
                    return Err(Error::InvalidLength);
                }
                let frag = &pkt.data[4..];
                if frag.len() > expected_len {
                    return Err(Error::InvalidLength);
                }
                if frag.len() == expected_len {
                    return Ok(Some(L2capPdu {
                        handle: pkt.handle,
                        cid,
                        payload: frag.to_vec(),
                    }));
                }
                if self.streams.len() >= MAX_REASSEMBLY_STREAMS {
                    return Err(Error::CapacityExceeded);
                }
                let mut buf = Vec::with_capacity(expected_len);
                buf.extend_from_slice(frag);
                self.streams.push(PartialPdu {
                    handle: pkt.handle,
                    cid,
                    expected_len,
                    buf,
                });
                Ok(None)
            }
            pb::CONTINUING => {
                let Some(pos) = self.streams.iter().position(|s| s.handle == pkt.handle) else {
                    return Err(Error::UnexpectedContinuation);
                };
                let new_len = self.streams[pos]
                    .buf
                    .len()
                    .checked_add(pkt.data.len())
                    .ok_or(Error::InvalidLength)?;
                if new_len > self.streams[pos].expected_len {
                    self.streams.swap_remove(pos);
                    return Err(Error::InvalidLength);
                }
                self.streams[pos].buf.extend_from_slice(&pkt.data);
                if self.streams[pos].buf.len() == self.streams[pos].expected_len {
                    let done = self.streams.swap_remove(pos);
                    Ok(Some(L2capPdu {
                        handle: done.handle,
                        cid: done.cid,
                        payload: done.buf,
                    }))
                } else {
                    Ok(None)
                }
            }
            _ => Err(Error::InvalidFormat),
        }
    }
}

/// Decoded L2CAP Configuration Option (Vol 3, Part A, Sec 5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigOption {
    /// Option `0x01`: Maximum Transmission Unit (Sec 5.1, 2 octets LE).
    Mtu(u16),
    /// Any other configuration option (`opt_type` preserves the hint bit `0x80`).
    Other { opt_type: u8, data: Vec<u8> },
}

impl ConfigOption {
    fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        match self {
            Self::Mtu(mtu) => {
                out.push(0x01);
                out.push(2);
                out.extend_from_slice(&mtu.to_le_bytes());
            }
            Self::Other { opt_type, data } => {
                if data.len() > 255 {
                    return Err(Error::OutOfRange);
                }
                out.push(*opt_type);
                out.push(data.len() as u8);
                out.extend_from_slice(data);
            }
        }
        Ok(())
    }

    fn decode_all(mut buf: &[u8]) -> Result<Vec<Self>, Error> {
        let mut opts = Vec::new();
        while !buf.is_empty() {
            if buf.len() < 2 {
                return Err(Error::BufferTooShort);
            }
            let opt_type = buf[0];
            let opt_len = buf[1] as usize;
            if buf.len() < 2 + opt_len {
                return Err(Error::InvalidLength);
            }
            let val = &buf[2..2 + opt_len];
            if (opt_type & 0x7F) == 0x01 {
                if opt_len != 2 {
                    return Err(Error::InvalidLength);
                }
                opts.push(Self::Mtu(read_u16_le(val, 0)?));
            } else {
                opts.push(Self::Other {
                    opt_type,
                    data: val.to_vec(),
                });
            }
            buf = &buf[2 + opt_len..];
        }
        Ok(opts)
    }
}

/// L2CAP Signaling Command (CID `0x0001`, Vol 3, Part A, Sec 4.1–4.11).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignalCommand {
    /// `0x01` (Sec 4.1).
    CommandReject {
        identifier: u8,
        reason: u16,
        data: Vec<u8>,
    },
    /// `0x02` (Sec 4.2).
    ConnectionRequest {
        identifier: u8,
        psm: u16,
        source_cid: u16,
    },
    /// `0x03` (Sec 4.3).
    ConnectionResponse {
        identifier: u8,
        dest_cid: u16,
        source_cid: u16,
        result: u16,
        status: u16,
    },
    /// `0x04` (Sec 4.4).
    ConfigurationRequest {
        identifier: u8,
        dest_cid: u16,
        flags: u16,
        options: Vec<ConfigOption>,
    },
    /// `0x05` (Sec 4.5).
    ConfigurationResponse {
        identifier: u8,
        source_cid: u16,
        flags: u16,
        result: u16,
        options: Vec<ConfigOption>,
    },
    /// `0x06` (Sec 4.6).
    DisconnectionRequest {
        identifier: u8,
        dest_cid: u16,
        source_cid: u16,
    },
    /// `0x07` (Sec 4.7).
    DisconnectionResponse {
        identifier: u8,
        dest_cid: u16,
        source_cid: u16,
    },
    /// `0x08` (Sec 4.8).
    EchoRequest { identifier: u8, data: Vec<u8> },
    /// `0x09` (Sec 4.9).
    EchoResponse { identifier: u8, data: Vec<u8> },
    /// `0x0A` (Sec 4.10).
    InformationRequest { identifier: u8, info_type: u16 },
    /// `0x0B` (Sec 4.11).
    InformationResponse {
        identifier: u8,
        info_type: u16,
        result: u16,
        data: Vec<u8>,
    },
}

impl SignalCommand {
    /// Encodes this signaling command (`code`, `identifier`, `length`, `data`) into `out`.
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        let start = out.len();
        let (code, id) = match self {
            Self::CommandReject { identifier, .. } => (sig_code::COMMAND_REJECT, *identifier),
            Self::ConnectionRequest { identifier, .. } => {
                (sig_code::CONNECTION_REQUEST, *identifier)
            }
            Self::ConnectionResponse { identifier, .. } => {
                (sig_code::CONNECTION_RESPONSE, *identifier)
            }
            Self::ConfigurationRequest { identifier, .. } => {
                (sig_code::CONFIGURATION_REQUEST, *identifier)
            }
            Self::ConfigurationResponse { identifier, .. } => {
                (sig_code::CONFIGURATION_RESPONSE, *identifier)
            }
            Self::DisconnectionRequest { identifier, .. } => {
                (sig_code::DISCONNECTION_REQUEST, *identifier)
            }
            Self::DisconnectionResponse { identifier, .. } => {
                (sig_code::DISCONNECTION_RESPONSE, *identifier)
            }
            Self::EchoRequest { identifier, .. } => (sig_code::ECHO_REQUEST, *identifier),
            Self::EchoResponse { identifier, .. } => (sig_code::ECHO_RESPONSE, *identifier),
            Self::InformationRequest { identifier, .. } => {
                (sig_code::INFORMATION_REQUEST, *identifier)
            }
            Self::InformationResponse { identifier, .. } => {
                (sig_code::INFORMATION_RESPONSE, *identifier)
            }
        };
        out.push(code);
        out.push(id);
        out.extend_from_slice(&0u16.to_le_bytes()); // length placeholder

        match self {
            Self::CommandReject { reason, data, .. } => {
                out.extend_from_slice(&reason.to_le_bytes());
                out.extend_from_slice(data);
            }
            Self::ConnectionRequest {
                psm, source_cid, ..
            } => {
                out.extend_from_slice(&psm.to_le_bytes());
                out.extend_from_slice(&source_cid.to_le_bytes());
            }
            Self::ConnectionResponse {
                dest_cid,
                source_cid,
                result,
                status,
                ..
            } => {
                out.extend_from_slice(&dest_cid.to_le_bytes());
                out.extend_from_slice(&source_cid.to_le_bytes());
                out.extend_from_slice(&result.to_le_bytes());
                out.extend_from_slice(&status.to_le_bytes());
            }
            Self::ConfigurationRequest {
                dest_cid,
                flags,
                options,
                ..
            } => {
                out.extend_from_slice(&dest_cid.to_le_bytes());
                out.extend_from_slice(&flags.to_le_bytes());
                for opt in options {
                    opt.encode_into(out)?;
                }
            }
            Self::ConfigurationResponse {
                source_cid,
                flags,
                result,
                options,
                ..
            } => {
                out.extend_from_slice(&source_cid.to_le_bytes());
                out.extend_from_slice(&flags.to_le_bytes());
                out.extend_from_slice(&result.to_le_bytes());
                for opt in options {
                    opt.encode_into(out)?;
                }
            }
            Self::DisconnectionRequest {
                dest_cid,
                source_cid,
                ..
            }
            | Self::DisconnectionResponse {
                dest_cid,
                source_cid,
                ..
            } => {
                out.extend_from_slice(&dest_cid.to_le_bytes());
                out.extend_from_slice(&source_cid.to_le_bytes());
            }
            Self::EchoRequest { data, .. } | Self::EchoResponse { data, .. } => {
                out.extend_from_slice(data);
            }
            Self::InformationRequest { info_type, .. } => {
                out.extend_from_slice(&info_type.to_le_bytes());
            }
            Self::InformationResponse {
                info_type,
                result,
                data,
                ..
            } => {
                out.extend_from_slice(&info_type.to_le_bytes());
                out.extend_from_slice(&result.to_le_bytes());
                out.extend_from_slice(data);
            }
        }

        let body_len = out.len() - start - 4;
        if body_len > u16::MAX as usize {
            out.truncate(start);
            return Err(Error::InvalidLength);
        }
        out[start + 2..start + 4].copy_from_slice(&(body_len as u16).to_le_bytes());
        Ok(())
    }

    /// Encodes this signaling command into a fresh `Vec<u8>`.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        self.encode_into(&mut out)?;
        Ok(out)
    }

    /// Decodes one or more concatenated signaling commands from a CID `0x0001` PDU payload
    /// (Vol 3, Part A, Sec 4).
    pub fn decode_all(mut buf: &[u8]) -> Result<Vec<Self>, Error> {
        if buf.is_empty() {
            return Err(Error::BufferTooShort);
        }
        let mut cmds = Vec::new();
        while !buf.is_empty() {
            if buf.len() < 4 {
                return Err(Error::BufferTooShort);
            }
            let code = buf[0];
            let identifier = buf[1];
            let len = read_u16_le(buf, 2)? as usize;
            if buf.len() < 4 + len {
                return Err(Error::InvalidLength);
            }
            let data = &buf[4..4 + len];
            buf = &buf[4 + len..];

            let cmd = match code {
                sig_code::COMMAND_REJECT => {
                    if data.len() < 2 {
                        return Err(Error::InvalidLength);
                    }
                    Self::CommandReject {
                        identifier,
                        reason: read_u16_le(data, 0)?,
                        data: data[2..].to_vec(),
                    }
                }
                sig_code::CONNECTION_REQUEST => {
                    if data.len() != 4 {
                        return Err(Error::InvalidLength);
                    }
                    Self::ConnectionRequest {
                        identifier,
                        psm: read_u16_le(data, 0)?,
                        source_cid: read_u16_le(data, 2)?,
                    }
                }
                sig_code::CONNECTION_RESPONSE => {
                    if data.len() != 8 {
                        return Err(Error::InvalidLength);
                    }
                    Self::ConnectionResponse {
                        identifier,
                        dest_cid: read_u16_le(data, 0)?,
                        source_cid: read_u16_le(data, 2)?,
                        result: read_u16_le(data, 4)?,
                        status: read_u16_le(data, 6)?,
                    }
                }
                sig_code::CONFIGURATION_REQUEST => {
                    if data.len() < 4 {
                        return Err(Error::InvalidLength);
                    }
                    Self::ConfigurationRequest {
                        identifier,
                        dest_cid: read_u16_le(data, 0)?,
                        flags: read_u16_le(data, 2)?,
                        options: ConfigOption::decode_all(&data[4..])?,
                    }
                }
                sig_code::CONFIGURATION_RESPONSE => {
                    if data.len() < 6 {
                        return Err(Error::InvalidLength);
                    }
                    Self::ConfigurationResponse {
                        identifier,
                        source_cid: read_u16_le(data, 0)?,
                        flags: read_u16_le(data, 2)?,
                        result: read_u16_le(data, 4)?,
                        options: ConfigOption::decode_all(&data[6..])?,
                    }
                }
                sig_code::DISCONNECTION_REQUEST => {
                    if data.len() != 4 {
                        return Err(Error::InvalidLength);
                    }
                    Self::DisconnectionRequest {
                        identifier,
                        dest_cid: read_u16_le(data, 0)?,
                        source_cid: read_u16_le(data, 2)?,
                    }
                }
                sig_code::DISCONNECTION_RESPONSE => {
                    if data.len() != 4 {
                        return Err(Error::InvalidLength);
                    }
                    Self::DisconnectionResponse {
                        identifier,
                        dest_cid: read_u16_le(data, 0)?,
                        source_cid: read_u16_le(data, 2)?,
                    }
                }
                sig_code::ECHO_REQUEST => Self::EchoRequest {
                    identifier,
                    data: data.to_vec(),
                },
                sig_code::ECHO_RESPONSE => Self::EchoResponse {
                    identifier,
                    data: data.to_vec(),
                },
                sig_code::INFORMATION_REQUEST => {
                    if data.len() != 2 {
                        return Err(Error::InvalidLength);
                    }
                    Self::InformationRequest {
                        identifier,
                        info_type: read_u16_le(data, 0)?,
                    }
                }
                sig_code::INFORMATION_RESPONSE => {
                    if data.len() < 4 {
                        return Err(Error::InvalidLength);
                    }
                    Self::InformationResponse {
                        identifier,
                        info_type: read_u16_le(data, 0)?,
                        result: read_u16_le(data, 2)?,
                        data: data[4..].to_vec(),
                    }
                }
                _ => return Err(Error::InvalidFormat),
            };
            cmds.push(cmd);
        }
        Ok(cmds)
    }
}

/// Lifecycle state of an L2CAP Basic Mode dynamic channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelState {
    WaitConnectRsp,
    Configuring { local_done: bool, remote_done: bool },
    Open,
    WaitDisconnectRsp,
}

/// Active L2CAP dynamic channel descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Channel {
    pub handle: u16,
    pub psm: u16,
    pub local_cid: u16,
    pub remote_cid: u16,
    pub local_mtu: u16,
    pub remote_mtu: u16,
    pub state: ChannelState,
}

/// High-level events produced by [`L2capManager`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum L2capEvent {
    /// A dynamic channel completed connection and bidirectional MTU configuration.
    ChannelOpened(Channel),
    /// A dynamic channel closed (or a connection attempt was refused).
    ChannelClosed {
        handle: u16,
        local_cid: u16,
        psm: u16,
    },
    /// Reassembled Basic Mode data payload received on an open dynamic channel.
    Data {
        handle: u16,
        local_cid: u16,
        psm: u16,
        payload: Vec<u8>,
    },
    /// Echo Response received for an earlier Echo Request.
    EchoResponse { handle: u16, data: Vec<u8> },
    /// Information Response received for an earlier Information Request.
    InformationResponse {
        handle: u16,
        info_type: u16,
        result: u16,
        data: Vec<u8>,
    },
    /// Peer rejected a signaling command.
    CommandRejected {
        handle: u16,
        identifier: u8,
        reason: u16,
    },
}

/// L2CAP Basic Mode channel and signaling manager.
#[derive(Debug)]
pub struct L2capManager {
    reassembler: AclReassembler,
    channels: Vec<Channel>,
    allowed_psms: Vec<u16>,
    next_cid: u16,
    next_sig_id: u8,
    default_mtu: u16,
}

impl Default for L2capManager {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_SDU_LEN, DEFAULT_MTU)
    }
}

impl L2capManager {
    /// Creates an L2CAP manager accepting SDP, HID Control, and HID Interrupt PSMs by default.
    pub fn new(max_sdu_len: usize, default_mtu: u16) -> Self {
        Self {
            reassembler: AclReassembler::new(max_sdu_len),
            channels: Vec::new(),
            allowed_psms: alloc::vec![psm::SDP, psm::HID_CONTROL, psm::HID_INTERRUPT],
            next_cid: cid::DYNAMIC_START,
            next_sig_id: 1,
            default_mtu: default_mtu.max(MIN_MTU),
        }
    }

    /// Registers an additional PSM accepted on incoming `Connection_Request`s.
    pub fn allow_psm(&mut self, psm: u16) {
        if !self.allowed_psms.contains(&psm) {
            self.allowed_psms.push(psm);
        }
    }

    /// Active channels slice.
    pub fn channels(&self) -> &[Channel] {
        &self.channels
    }

    /// Looks up a channel by local CID.
    pub fn channel(&self, local_cid: u16) -> Option<&Channel> {
        self.channels.iter().find(|c| c.local_cid == local_cid)
    }

    /// Cleans up reassembly buffers and channels when an ACL handle disconnects.
    pub fn on_acl_disconnect(&mut self, handle: u16) {
        self.reassembler.remove_handle(handle);
        self.channels.retain(|c| c.handle != handle);
    }

    /// Initiates a new L2CAP Basic Mode channel to `psm` over ACL `handle`.
    ///
    /// Returns `(local_cid, acl_packets_to_send)`.
    pub fn open_channel(
        &mut self,
        handle: u16,
        psm: u16,
        acl_mtu: usize,
    ) -> Result<(u16, Vec<AclPacket>), Error> {
        if self.channels.len() >= MAX_CHANNELS {
            return Err(Error::CapacityExceeded);
        }
        let local_cid = self.alloc_cid()?;
        let id = self.alloc_sig_id();
        self.channels.push(Channel {
            handle,
            psm,
            local_cid,
            remote_cid: 0,
            local_mtu: self.default_mtu,
            remote_mtu: DEFAULT_MTU,
            state: ChannelState::WaitConnectRsp,
        });
        let req = SignalCommand::ConnectionRequest {
            identifier: id,
            psm,
            source_cid: local_cid,
        };
        let pkts = fragment_pdu(handle, cid::SIGNALING, &req.encode()?, acl_mtu)?;
        Ok((local_cid, pkts))
    }

    /// Initiates disconnection of an existing local channel.
    pub fn close_channel(&mut self, local_cid: u16, acl_mtu: usize) -> Result<Vec<AclPacket>, Error> {
        let id = self.alloc_sig_id();
        let ch = self
            .channels
            .iter_mut()
            .find(|c| c.local_cid == local_cid)
            .ok_or(Error::NotFound)?;
        ch.state = ChannelState::WaitDisconnectRsp;
        let req = SignalCommand::DisconnectionRequest {
            identifier: id,
            dest_cid: ch.remote_cid,
            source_cid: ch.local_cid,
        };
        fragment_pdu(ch.handle, cid::SIGNALING, &req.encode()?, acl_mtu)
    }

    /// Builds an L2CAP Signaling `Echo_Request` packet.
    pub fn send_echo_request(
        &mut self,
        handle: u16,
        data: &[u8],
        acl_mtu: usize,
    ) -> Result<Vec<AclPacket>, Error> {
        let req = SignalCommand::EchoRequest {
            identifier: self.alloc_sig_id(),
            data: data.to_vec(),
        };
        fragment_pdu(handle, cid::SIGNALING, &req.encode()?, acl_mtu)
    }

    /// Builds an L2CAP Signaling `Information_Request` packet.
    pub fn send_info_request(
        &mut self,
        handle: u16,
        info_type: u16,
        acl_mtu: usize,
    ) -> Result<Vec<AclPacket>, Error> {
        let req = SignalCommand::InformationRequest {
            identifier: self.alloc_sig_id(),
            info_type,
        };
        fragment_pdu(handle, cid::SIGNALING, &req.encode()?, acl_mtu)
    }

    /// Fragments an outgoing payload on an open dynamic channel.
    pub fn send_data(
        &self,
        local_cid: u16,
        payload: &[u8],
        acl_mtu: usize,
    ) -> Result<Vec<AclPacket>, Error> {
        let ch = self.channel(local_cid).ok_or(Error::NotFound)?;
        if ch.state != ChannelState::Open {
            return Err(Error::InvalidState);
        }
        if payload.len() > ch.remote_mtu as usize {
            return Err(Error::OutOfRange);
        }
        fragment_pdu(ch.handle, ch.remote_cid, payload, acl_mtu)
    }

    /// Processes an incoming ACL packet, returning any emitted [`L2capEvent`]s and automatic
    /// signaling response [`AclPacket`]s to transmit.
    pub fn on_acl_packet(
        &mut self,
        pkt: &AclPacket,
        acl_mtu: usize,
    ) -> Result<(Vec<L2capEvent>, Vec<AclPacket>), Error> {
        let Some(pdu) = self.reassembler.push(pkt)? else {
            return Ok((Vec::new(), Vec::new()));
        };

        let mut events = Vec::new();
        let mut tx = Vec::new();

        if pdu.cid == cid::SIGNALING {
            let cmds = SignalCommand::decode_all(&pdu.payload)?;
            for cmd in cmds {
                self.handle_signal(pdu.handle, cmd, acl_mtu, &mut events, &mut tx)?;
            }
        } else if let Some(ch) = self
            .channels
            .iter()
            .find(|c| c.handle == pdu.handle && c.local_cid == pdu.cid)
            && ch.state == ChannelState::Open
        {
            events.push(L2capEvent::Data {
                handle: pdu.handle,
                local_cid: ch.local_cid,
                psm: ch.psm,
                payload: pdu.payload,
            });
        }

        Ok((events, tx))
    }

    fn handle_signal(
        &mut self,
        handle: u16,
        cmd: SignalCommand,
        acl_mtu: usize,
        events: &mut Vec<L2capEvent>,
        tx: &mut Vec<AclPacket>,
    ) -> Result<(), Error> {
        match cmd {
            SignalCommand::ConnectionRequest {
                identifier,
                psm,
                source_cid,
            } => {
                if !self.allowed_psms.contains(&psm) {
                    let rsp = SignalCommand::ConnectionResponse {
                        identifier,
                        dest_cid: 0,
                        source_cid,
                        result: conn_result::PSM_NOT_SUPPORTED,
                        status: 0,
                    };
                    tx.extend(fragment_pdu(handle, cid::SIGNALING, &rsp.encode()?, acl_mtu)?);
                    return Ok(());
                }
                if self.channels.len() >= MAX_CHANNELS {
                    let rsp = SignalCommand::ConnectionResponse {
                        identifier,
                        dest_cid: 0,
                        source_cid,
                        result: conn_result::NO_RESOURCES,
                        status: 0,
                    };
                    tx.extend(fragment_pdu(handle, cid::SIGNALING, &rsp.encode()?, acl_mtu)?);
                    return Ok(());
                }
                let local_cid = self.alloc_cid()?;
                self.channels.push(Channel {
                    handle,
                    psm,
                    local_cid,
                    remote_cid: source_cid,
                    local_mtu: self.default_mtu,
                    remote_mtu: DEFAULT_MTU,
                    state: ChannelState::Configuring {
                        local_done: false,
                        remote_done: false,
                    },
                });
                let rsp = SignalCommand::ConnectionResponse {
                    identifier,
                    dest_cid: local_cid,
                    source_cid,
                    result: conn_result::SUCCESS,
                    status: 0,
                };
                tx.extend(fragment_pdu(handle, cid::SIGNALING, &rsp.encode()?, acl_mtu)?);
                // Immediately send our Configuration Request with our receive MTU.
                let cfg_req = SignalCommand::ConfigurationRequest {
                    identifier: self.alloc_sig_id(),
                    dest_cid: source_cid,
                    flags: 0,
                    options: alloc::vec![ConfigOption::Mtu(self.default_mtu)],
                };
                tx.extend(fragment_pdu(
                    handle,
                    cid::SIGNALING,
                    &cfg_req.encode()?,
                    acl_mtu,
                )?);
            }
            SignalCommand::ConnectionResponse {
                dest_cid,
                source_cid,
                result,
                ..
            } => {
                let Some(pos) = self
                    .channels
                    .iter()
                    .position(|c| c.handle == handle && c.local_cid == source_cid)
                else {
                    return Ok(());
                };
                if result == conn_result::PENDING {
                    self.channels[pos].remote_cid = dest_cid;
                } else if result == conn_result::SUCCESS {
                    let local_mtu = self.channels[pos].local_mtu;
                    self.channels[pos].remote_cid = dest_cid;
                    self.channels[pos].state = ChannelState::Configuring {
                        local_done: false,
                        remote_done: false,
                    };
                    let cfg_req = SignalCommand::ConfigurationRequest {
                        identifier: self.alloc_sig_id(),
                        dest_cid,
                        flags: 0,
                        options: alloc::vec![ConfigOption::Mtu(local_mtu)],
                    };
                    tx.extend(fragment_pdu(
                        handle,
                        cid::SIGNALING,
                        &cfg_req.encode()?,
                        acl_mtu,
                    )?);
                } else {
                    let removed = self.channels.swap_remove(pos);
                    events.push(L2capEvent::ChannelClosed {
                        handle,
                        local_cid: removed.local_cid,
                        psm: removed.psm,
                    });
                }
            }
            SignalCommand::ConfigurationRequest {
                identifier,
                dest_cid,
                flags,
                options,
            } => {
                let Some(pos) = self
                    .channels
                    .iter()
                    .position(|c| c.handle == handle && c.local_cid == dest_cid)
                else {
                    let rej = SignalCommand::CommandReject {
                        identifier,
                        reason: 0x0002, // Invalid CID (Vol 3, Part A, Sec 4.1)
                        data: [dest_cid.to_le_bytes(), 0u16.to_le_bytes()].concat(),
                    };
                    tx.extend(fragment_pdu(handle, cid::SIGNALING, &rej.encode()?, acl_mtu)?);
                    return Ok(());
                };

                let mut unknown_mandatory = Vec::new();
                let mut accepted_mtu = self.channels[pos].remote_mtu;
                for opt in &options {
                    match opt {
                        ConfigOption::Mtu(m) => {
                            accepted_mtu = (*m).max(MIN_MTU);
                        }
                        ConfigOption::Other { opt_type, .. } => {
                            // Bit 7 clear = mandatory option (Vol 3, Part A, Sec 5).
                            if opt_type & 0x80 == 0 {
                                unknown_mandatory.push(opt.clone());
                            }
                        }
                    }
                }

                let remote_cid = self.channels[pos].remote_cid;
                if !unknown_mandatory.is_empty() {
                    let rsp = SignalCommand::ConfigurationResponse {
                        identifier,
                        source_cid: remote_cid,
                        flags: 0,
                        result: cfg_result::UNKNOWN_OPTIONS,
                        options: unknown_mandatory,
                    };
                    tx.extend(fragment_pdu(handle, cid::SIGNALING, &rsp.encode()?, acl_mtu)?);
                    return Ok(());
                }

                self.channels[pos].remote_mtu = accepted_mtu;
                let rsp = SignalCommand::ConfigurationResponse {
                    identifier,
                    source_cid: remote_cid,
                    flags: flags & 0x0001,
                    result: cfg_result::SUCCESS,
                    options: alloc::vec![ConfigOption::Mtu(accepted_mtu)],
                };
                tx.extend(fragment_pdu(handle, cid::SIGNALING, &rsp.encode()?, acl_mtu)?);

                // Complete peer's configuration when continuation flag (bit 0) is clear.
                if flags & 0x0001 == 0
                    && let ChannelState::Configuring {
                        local_done,
                        ref mut remote_done,
                    } = self.channels[pos].state
                {
                    *remote_done = true;
                    if local_done {
                        self.channels[pos].state = ChannelState::Open;
                        events.push(L2capEvent::ChannelOpened(self.channels[pos]));
                    }
                }
            }
            SignalCommand::ConfigurationResponse {
                source_cid,
                flags,
                result,
                ..
            } => {
                let Some(pos) = self
                    .channels
                    .iter()
                    .position(|c| c.handle == handle && c.local_cid == source_cid)
                else {
                    return Ok(());
                };
                if result == cfg_result::SUCCESS
                    && (flags & 0x0001) == 0
                    && let ChannelState::Configuring {
                        ref mut local_done,
                        remote_done,
                    } = self.channels[pos].state
                {
                    *local_done = true;
                    if remote_done {
                        self.channels[pos].state = ChannelState::Open;
                        events.push(L2capEvent::ChannelOpened(self.channels[pos]));
                    }
                }
            }
            SignalCommand::DisconnectionRequest {
                identifier,
                dest_cid,
                source_cid,
            } => {
                let rsp = SignalCommand::DisconnectionResponse {
                    identifier,
                    dest_cid,
                    source_cid,
                };
                tx.extend(fragment_pdu(handle, cid::SIGNALING, &rsp.encode()?, acl_mtu)?);
                if let Some(pos) = self
                    .channels
                    .iter()
                    .position(|c| c.handle == handle && c.local_cid == dest_cid)
                {
                    let removed = self.channels.swap_remove(pos);
                    events.push(L2capEvent::ChannelClosed {
                        handle,
                        local_cid: removed.local_cid,
                        psm: removed.psm,
                    });
                }
            }
            SignalCommand::DisconnectionResponse { source_cid, .. } => {
                if let Some(pos) = self
                    .channels
                    .iter()
                    .position(|c| c.handle == handle && c.local_cid == source_cid)
                {
                    let removed = self.channels.swap_remove(pos);
                    events.push(L2capEvent::ChannelClosed {
                        handle,
                        local_cid: removed.local_cid,
                        psm: removed.psm,
                    });
                }
            }
            SignalCommand::EchoRequest { identifier, data } => {
                let rsp = SignalCommand::EchoResponse { identifier, data };
                tx.extend(fragment_pdu(handle, cid::SIGNALING, &rsp.encode()?, acl_mtu)?);
            }
            SignalCommand::EchoResponse { data, .. } => {
                events.push(L2capEvent::EchoResponse { handle, data });
            }
            SignalCommand::InformationRequest {
                identifier,
                info_type: itype,
            } => {
                // Vol 3, Part A, Sec 4.10–4.11: advertise Fixed Channels (signaling only)
                // and Extended Features (0 = Basic Mode only).
                let (result, data) = match itype {
                    info_type::EXTENDED_FEATURES => {
                        (info_result::SUCCESS, 0u32.to_le_bytes().to_vec())
                    }
                    info_type::FIXED_CHANNELS => {
                        let mask: u64 = 1u64 << cid::SIGNALING;
                        (info_result::SUCCESS, mask.to_le_bytes().to_vec())
                    }
                    _ => (info_result::NOT_SUPPORTED, Vec::new()),
                };
                let rsp = SignalCommand::InformationResponse {
                    identifier,
                    info_type: itype,
                    result,
                    data,
                };
                tx.extend(fragment_pdu(handle, cid::SIGNALING, &rsp.encode()?, acl_mtu)?);
            }
            SignalCommand::InformationResponse {
                info_type: itype,
                result,
                data,
                ..
            } => {
                events.push(L2capEvent::InformationResponse {
                    handle,
                    info_type: itype,
                    result,
                    data,
                });
            }
            SignalCommand::CommandReject {
                identifier, reason, ..
            } => {
                events.push(L2capEvent::CommandRejected {
                    handle,
                    identifier,
                    reason,
                });
            }
        }
        Ok(())
    }

    fn alloc_cid(&mut self) -> Result<u16, Error> {
        for _ in 0..1024 {
            let candidate = self.next_cid;
            self.next_cid = if self.next_cid == u16::MAX {
                cid::DYNAMIC_START
            } else {
                self.next_cid + 1
            };
            if !self.channels.iter().any(|c| c.local_cid == candidate) {
                return Ok(candidate);
            }
        }
        Err(Error::CapacityExceeded)
    }

    fn alloc_sig_id(&mut self) -> u8 {
        let id = self.next_sig_id;
        self.next_sig_id = if self.next_sig_id == u8::MAX {
            1
        } else {
            self.next_sig_id + 1
        };
        id
    }
}
