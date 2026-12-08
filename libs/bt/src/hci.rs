//! HCI command encoding and event decoding.
//!
//! Reference: Bluetooth Core Specification v5.4, Vol 4, Part E (Host Controller Interface
//! Functional Specification). All multi-byte integers and `BD_ADDR` values use little-endian
//! wire order (Vol 4, Part E, Sec 5.2).

use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::{BdAddr, Error, read_addr_le, read_u16_le, read_u32_le};

/// General Inquiry Access Code (GIAC) LAP `0x9E8B33` in little-endian wire order
/// (Bluetooth Assigned Numbers / Vol 4, Part E, Sec 7.1.1).
pub const GIAC_LAP: [u8; 3] = [0x33, 0x8b, 0x9e];

/// Default host event mask enabling Classic inquiry/connection/auth/EIR, SSP (`0x31..=0x36`),
/// and LE Meta (`0x3E`) events (Vol 4, Part E, Sec 7.3.1).
///
/// Bit layout:
/// - Bits `0..=44`: Classic standard events (including `0x22` RSSI bit 33 and `0x2F` EIR bit 43)
/// - Bits `48..=53`: SSP events (`IO_Capability_Request` through `Simple_Pairing_Complete`)
/// - Bit `61`: `LE_Meta_Event` (`0x3E`)
pub const DEFAULT_EVENT_MASK: u64 = 0x203F_1FFF_FFFF_FFFF;

/// Maximum length of an HCI command parameter payload (Vol 4, Part E, Sec 5.4.1).
pub const MAX_CMD_PARAMS: usize = 255;

/// Maximum valid 12-bit HCI connection handle (`0x0EFF`, Vol 4, Part E, Sec 5.4.2).
pub const MAX_CONN_HANDLE: u16 = 0x0EFF;

/// Builds a 16-bit HCI opcode from a 6-bit OGF and 10-bit OCF (Vol 4, Part E, Sec 5.4.1).
pub const fn opcode(ogf: u8, ocf: u16) -> u16 {
    ((ogf as u16) << 10) | (ocf & 0x03ff)
}

/// HCI Opcode Group Field (OGF) constants (Vol 4, Part E, Sec 7).
pub mod ogf {
    pub const LINK_CONTROL: u8 = 0x01;
    pub const LINK_POLICY: u8 = 0x02;
    pub const CONTROLLER_BASEBAND: u8 = 0x03;
    pub const INFO_PARAMS: u8 = 0x04;
    pub const STATUS_PARAMS: u8 = 0x05;
    pub const LE_CONTROLLER: u8 = 0x08;
    pub const VENDOR_SPECIFIC: u8 = 0x3F;
}

/// Standard HCI command opcodes (Vol 4, Part E, Sec 7).
pub mod op {
    use super::{ogf, opcode};

    /// Sec 7.1.1: `HCI_Inquiry` (`0x0401`).
    pub const INQUIRY: u16 = opcode(ogf::LINK_CONTROL, 0x0001);
    /// Sec 7.1.2: `HCI_Inquiry_Cancel` (`0x0402`).
    pub const INQUIRY_CANCEL: u16 = opcode(ogf::LINK_CONTROL, 0x0002);
    /// Sec 7.1.5: `HCI_Create_Connection` (`0x0405`).
    pub const CREATE_CONNECTION: u16 = opcode(ogf::LINK_CONTROL, 0x0005);
    /// Sec 7.1.6: `HCI_Disconnect` (`0x0406`).
    pub const DISCONNECT: u16 = opcode(ogf::LINK_CONTROL, 0x0006);
    /// Sec 7.1.8: `HCI_Accept_Connection_Request` (`0x0409`).
    pub const ACCEPT_CONNECTION_REQUEST: u16 = opcode(ogf::LINK_CONTROL, 0x0009);
    /// Sec 7.1.9: `HCI_Reject_Connection_Request` (`0x040A`).
    pub const REJECT_CONNECTION_REQUEST: u16 = opcode(ogf::LINK_CONTROL, 0x000A);
    /// Sec 7.1.10: `HCI_Link_Key_Request_Reply` (`0x040B`).
    pub const LINK_KEY_REQUEST_REPLY: u16 = opcode(ogf::LINK_CONTROL, 0x000B);
    /// Sec 7.1.11: `HCI_Link_Key_Request_Negative_Reply` (`0x040C`).
    pub const LINK_KEY_REQUEST_NEGATIVE_REPLY: u16 = opcode(ogf::LINK_CONTROL, 0x000C);
    /// Sec 7.1.12: `HCI_PIN_Code_Request_Reply` (`0x040D`).
    pub const PIN_CODE_REQUEST_REPLY: u16 = opcode(ogf::LINK_CONTROL, 0x000D);
    /// Sec 7.1.13: `HCI_PIN_Code_Request_Negative_Reply` (`0x040E`).
    pub const PIN_CODE_REQUEST_NEGATIVE_REPLY: u16 = opcode(ogf::LINK_CONTROL, 0x000E);
    /// Sec 7.1.19: `HCI_Remote_Name_Request` (`0x0419`).
    pub const REMOTE_NAME_REQUEST: u16 = opcode(ogf::LINK_CONTROL, 0x0019);
    /// Sec 7.1.29: `HCI_IO_Capability_Request_Reply` (`0x042B`).
    pub const IO_CAPABILITY_REQUEST_REPLY: u16 = opcode(ogf::LINK_CONTROL, 0x002B);
    /// Sec 7.1.30: `HCI_User_Confirmation_Request_Reply` (`0x042C`).
    pub const USER_CONFIRMATION_REQUEST_REPLY: u16 = opcode(ogf::LINK_CONTROL, 0x002C);
    /// Sec 7.1.31: `HCI_User_Confirmation_Request_Negative_Reply` (`0x042D`).
    pub const USER_CONFIRMATION_REQUEST_NEGATIVE_REPLY: u16 = opcode(ogf::LINK_CONTROL, 0x002D);
    /// Sec 7.1.36: `HCI_IO_Capability_Request_Negative_Reply` (`0x0434`).
    pub const IO_CAPABILITY_REQUEST_NEGATIVE_REPLY: u16 = opcode(ogf::LINK_CONTROL, 0x0034);

    /// Sec 7.3.1: `HCI_Set_Event_Mask` (`0x0C01`).
    pub const SET_EVENT_MASK: u16 = opcode(ogf::CONTROLLER_BASEBAND, 0x0001);
    /// Sec 7.3.2: `HCI_Reset` (`0x0C03`).
    pub const RESET: u16 = opcode(ogf::CONTROLLER_BASEBAND, 0x0003);
    /// Sec 7.3.18: `HCI_Write_Scan_Enable` (`0x0C1A`).
    pub const WRITE_SCAN_ENABLE: u16 = opcode(ogf::CONTROLLER_BASEBAND, 0x001A);
    /// Sec 7.3.59: `HCI_Write_Simple_Pairing_Mode` (`0x0C56`).
    pub const WRITE_SIMPLE_PAIRING_MODE: u16 = opcode(ogf::CONTROLLER_BASEBAND, 0x0056);

    /// Sec 7.4.1: `HCI_Read_Local_Version_Information` (`0x1001`).
    pub const READ_LOCAL_VERSION: u16 = opcode(ogf::INFO_PARAMS, 0x0001);
    /// Sec 7.4.5: `HCI_Read_Buffer_Size` (`0x1005`).
    pub const READ_BUFFER_SIZE: u16 = opcode(ogf::INFO_PARAMS, 0x0005);
    /// Sec 7.4.6: `HCI_Read_BD_ADDR` (`0x1009`).
    pub const READ_BD_ADDR: u16 = opcode(ogf::INFO_PARAMS, 0x0009);

    /// Sec 7.8.10: `HCI_LE_Set_Scan_Parameters` (`0x200B`).
    pub const LE_SET_SCAN_PARAMETERS: u16 = opcode(ogf::LE_CONTROLLER, 0x000B);
    /// Sec 7.8.11: `HCI_LE_Set_Scan_Enable` (`0x200C`).
    pub const LE_SET_SCAN_ENABLE: u16 = opcode(ogf::LE_CONTROLLER, 0x000C);
}

/// HCI Event Codes (Vol 4, Part E, Sec 7.7).
pub mod evt {
    pub const INQUIRY_COMPLETE: u8 = 0x01;
    pub const INQUIRY_RESULT: u8 = 0x02;
    pub const CONNECTION_COMPLETE: u8 = 0x03;
    pub const CONNECTION_REQUEST: u8 = 0x04;
    pub const DISCONNECTION_COMPLETE: u8 = 0x05;
    pub const REMOTE_NAME_REQUEST_COMPLETE: u8 = 0x07;
    pub const COMMAND_COMPLETE: u8 = 0x0E;
    pub const COMMAND_STATUS: u8 = 0x0F;
    pub const NUMBER_OF_COMPLETED_PACKETS: u8 = 0x13;
    pub const PIN_CODE_REQUEST: u8 = 0x16;
    pub const LINK_KEY_REQUEST: u8 = 0x17;
    pub const LINK_KEY_NOTIFICATION: u8 = 0x18;
    pub const INQUIRY_RESULT_WITH_RSSI: u8 = 0x22;
    pub const EXTENDED_INQUIRY_RESULT: u8 = 0x2F;
    pub const IO_CAPABILITY_REQUEST: u8 = 0x31;
    pub const IO_CAPABILITY_RESPONSE: u8 = 0x32;
    pub const USER_CONFIRMATION_REQUEST: u8 = 0x33;
    pub const SIMPLE_PAIRING_COMPLETE: u8 = 0x36;
    pub const LE_META: u8 = 0x3E;

    /// LE Meta subevent code for `HCI_LE_Advertising_Report` (Sec 7.7.65.2).
    pub const LE_SUBEVENT_ADVERTISING_REPORT: u8 = 0x02;
}

/// Common HCI error codes (Vol 1, Part F, Sec 1.3).
pub mod status {
    pub const SUCCESS: u8 = 0x00;
    pub const UNKNOWN_COMMAND: u8 = 0x01;
    pub const UNKNOWN_CONNECTION_ID: u8 = 0x02;
    pub const PAGE_TIMEOUT: u8 = 0x04;
    pub const AUTHENTICATION_FAILURE: u8 = 0x05;
    pub const PIN_OR_KEY_MISSING: u8 = 0x06;
    pub const MEMORY_CAPACITY_EXCEEDED: u8 = 0x07;
    pub const CONNECTION_TIMEOUT: u8 = 0x08;
    pub const COMMAND_DISALLOWED: u8 = 0x0C;
    pub const REMOTE_USER_TERMINATED: u8 = 0x13;
    pub const CONNECTION_TERMINATED_BY_LOCAL_HOST: u8 = 0x16;
    pub const PAIRING_NOT_ALLOWED: u8 = 0x18;
}

/// Scan enable bitmask for `HCI_Write_Scan_Enable` (Vol 4, Part E, Sec 7.3.18).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ScanEnable {
    None = 0x00,
    InquiryOnly = 0x01,
    PageOnly = 0x02,
    InquiryAndPage = 0x03,
}

/// Connection role for `HCI_Accept_Connection_Request` (Vol 4, Part E, Sec 7.1.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ConnectionRole {
    /// Become Central (formerly Master).
    Central = 0x00,
    /// Remain Peripheral (formerly Slave).
    Peripheral = 0x01,
}

/// SSP IO Capability values (Vol 4, Part E, Sec 7.1.29).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum IoCapability {
    DisplayOnly = 0x00,
    DisplayYesNo = 0x01,
    KeyboardOnly = 0x02,
    NoInputNoOutput = 0x03,
}

/// SSP Authentication Requirements values (Vol 4, Part E, Sec 7.1.29).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum AuthRequirements {
    NoBondingNoMitm = 0x00,
    NoBondingMitm = 0x01,
    DedicatedBondingNoMitm = 0x02,
    DedicatedBondingMitm = 0x03,
    GeneralBondingNoMitm = 0x04,
    GeneralBondingMitm = 0x05,
}

/// LE scan type for `HCI_LE_Set_Scan_Parameters` (Vol 4, Part E, Sec 7.8.10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum LeScanType {
    Passive = 0x00,
    Active = 0x01,
}

/// HCI commands supported by the host stack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Vol 4, Part E, Sec 7.3.2 (`0x0C03`).
    Reset,
    /// Vol 4, Part E, Sec 7.4.1 (`0x1001`).
    ReadLocalVersion,
    /// Vol 4, Part E, Sec 7.4.5 (`0x1005`).
    ReadBufferSize,
    /// Vol 4, Part E, Sec 7.4.6 (`0x1009`).
    ReadBdAddr,
    /// Vol 4, Part E, Sec 7.3.1 (`0x0C01`).
    SetEventMask { mask: u64 },
    /// Vol 4, Part E, Sec 7.3.18 (`0x0C1A`).
    WriteScanEnable { scan_enable: ScanEnable },
    /// Vol 4, Part E, Sec 7.3.59 (`0x0C56`).
    WriteSimplePairingMode { enabled: bool },
    /// Vol 4, Part E, Sec 7.1.1 (`0x0401`).
    Inquiry {
        lap: [u8; 3],
        /// Duration in 1.28 s units (`0x01..=0x30`).
        inquiry_length: u8,
        /// `0x00` means unlimited responses.
        num_responses: u8,
    },
    /// Vol 4, Part E, Sec 7.1.2 (`0x0402`).
    InquiryCancel,
    /// Vol 4, Part E, Sec 7.1.5 (`0x0405`).
    CreateConnection {
        bd_addr: BdAddr,
        packet_type: u16,
        page_scan_repetition_mode: u8,
        clock_offset: u16,
        allow_role_switch: bool,
    },
    /// Vol 4, Part E, Sec 7.1.6 (`0x0406`).
    Disconnect { handle: u16, reason: u8 },
    /// Vol 4, Part E, Sec 7.1.8 (`0x0409`).
    AcceptConnectionRequest {
        bd_addr: BdAddr,
        role: ConnectionRole,
    },
    /// Vol 4, Part E, Sec 7.1.9 (`0x040A`).
    RejectConnectionRequest { bd_addr: BdAddr, reason: u8 },
    /// Vol 4, Part E, Sec 7.1.19 (`0x0419`).
    RemoteNameRequest {
        bd_addr: BdAddr,
        page_scan_repetition_mode: u8,
        clock_offset: u16,
    },
    /// Vol 4, Part E, Sec 7.8.10 (`0x200B`).
    LeSetScanParameters {
        scan_type: LeScanType,
        /// In 0.625 ms units (`0x0004..=0x4000`).
        scan_interval: u16,
        /// In 0.625 ms units (`0x0004..=0x4000`, must be `<= scan_interval`).
        scan_window: u16,
        own_address_type: u8,
        scanning_filter_policy: u8,
    },
    /// Vol 4, Part E, Sec 7.8.11 (`0x200C`).
    LeSetScanEnable {
        enable: bool,
        filter_duplicates: bool,
    },
    /// Vol 4, Part E, Sec 7.1.29 (`0x042B`).
    IoCapabilityRequestReply {
        bd_addr: BdAddr,
        io_capability: IoCapability,
        oob_data_present: bool,
        auth_requirements: AuthRequirements,
    },
    /// Vol 4, Part E, Sec 7.1.36 (`0x0434`).
    IoCapabilityRequestNegativeReply { bd_addr: BdAddr, reason: u8 },
    /// Vol 4, Part E, Sec 7.1.30 (`0x042C`).
    UserConfirmationRequestReply { bd_addr: BdAddr },
    /// Vol 4, Part E, Sec 7.1.31 (`0x042D`).
    UserConfirmationRequestNegativeReply { bd_addr: BdAddr },
    /// Vol 4, Part E, Sec 7.1.10 (`0x040B`).
    LinkKeyRequestReply { bd_addr: BdAddr, link_key: [u8; 16] },
    /// Vol 4, Part E, Sec 7.1.11 (`0x040C`).
    LinkKeyRequestNegativeReply { bd_addr: BdAddr },
    /// Vol 4, Part E, Sec 7.1.12 (`0x040D`).
    PinCodeRequestReply {
        bd_addr: BdAddr,
        pin_len: u8,
        pin_code: [u8; 16],
    },
    /// Vol 4, Part E, Sec 7.1.13 (`0x040E`).
    PinCodeRequestNegativeReply { bd_addr: BdAddr },
    /// Raw HCI command (used for vendor-specific commands such as Broadcom `0xFCxx`).
    Raw { opcode: u16, params: Vec<u8> },
}

impl Command {
    /// Returns the 16-bit HCI opcode of this command.
    pub fn opcode(&self) -> u16 {
        match self {
            Self::Reset => op::RESET,
            Self::ReadLocalVersion => op::READ_LOCAL_VERSION,
            Self::ReadBufferSize => op::READ_BUFFER_SIZE,
            Self::ReadBdAddr => op::READ_BD_ADDR,
            Self::SetEventMask { .. } => op::SET_EVENT_MASK,
            Self::WriteScanEnable { .. } => op::WRITE_SCAN_ENABLE,
            Self::WriteSimplePairingMode { .. } => op::WRITE_SIMPLE_PAIRING_MODE,
            Self::Inquiry { .. } => op::INQUIRY,
            Self::InquiryCancel => op::INQUIRY_CANCEL,
            Self::CreateConnection { .. } => op::CREATE_CONNECTION,
            Self::Disconnect { .. } => op::DISCONNECT,
            Self::AcceptConnectionRequest { .. } => op::ACCEPT_CONNECTION_REQUEST,
            Self::RejectConnectionRequest { .. } => op::REJECT_CONNECTION_REQUEST,
            Self::RemoteNameRequest { .. } => op::REMOTE_NAME_REQUEST,
            Self::LeSetScanParameters { .. } => op::LE_SET_SCAN_PARAMETERS,
            Self::LeSetScanEnable { .. } => op::LE_SET_SCAN_ENABLE,
            Self::IoCapabilityRequestReply { .. } => op::IO_CAPABILITY_REQUEST_REPLY,
            Self::IoCapabilityRequestNegativeReply { .. } => {
                op::IO_CAPABILITY_REQUEST_NEGATIVE_REPLY
            }
            Self::UserConfirmationRequestReply { .. } => op::USER_CONFIRMATION_REQUEST_REPLY,
            Self::UserConfirmationRequestNegativeReply { .. } => {
                op::USER_CONFIRMATION_REQUEST_NEGATIVE_REPLY
            }
            Self::LinkKeyRequestReply { .. } => op::LINK_KEY_REQUEST_REPLY,
            Self::LinkKeyRequestNegativeReply { .. } => op::LINK_KEY_REQUEST_NEGATIVE_REPLY,
            Self::PinCodeRequestReply { .. } => op::PIN_CODE_REQUEST_REPLY,
            Self::PinCodeRequestNegativeReply { .. } => op::PIN_CODE_REQUEST_NEGATIVE_REPLY,
            Self::Raw { opcode, .. } => *opcode,
        }
    }

    /// Encodes the HCI command packet (opcode + parameter length + parameters, without H4 type byte)
    /// into `out`.
    ///
    /// Reference: Vol 4, Part E, Sec 5.4.1.
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        let start = out.len();
        out.extend_from_slice(&self.opcode().to_le_bytes());
        out.push(0); // placeholder for Parameter Total Length

        match self {
            Self::Reset
            | Self::ReadLocalVersion
            | Self::ReadBufferSize
            | Self::ReadBdAddr
            | Self::InquiryCancel => {}
            Self::SetEventMask { mask } => {
                out.extend_from_slice(&mask.to_le_bytes());
            }
            Self::WriteScanEnable { scan_enable } => {
                out.push(*scan_enable as u8);
            }
            Self::WriteSimplePairingMode { enabled } => {
                out.push(u8::from(*enabled));
            }
            Self::Inquiry {
                lap,
                inquiry_length,
                num_responses,
            } => {
                if *inquiry_length == 0 || *inquiry_length > 0x30 {
                    out.truncate(start);
                    return Err(Error::OutOfRange);
                }
                out.extend_from_slice(lap);
                out.push(*inquiry_length);
                out.push(*num_responses);
            }
            Self::CreateConnection {
                bd_addr,
                packet_type,
                page_scan_repetition_mode,
                clock_offset,
                allow_role_switch,
            } => {
                out.extend_from_slice(&bd_addr.to_le_bytes());
                out.extend_from_slice(&packet_type.to_le_bytes());
                out.push(*page_scan_repetition_mode);
                out.push(0x00); // Reserved (Vol 4, Part E, Sec 7.1.5)
                out.extend_from_slice(&clock_offset.to_le_bytes());
                out.push(u8::from(*allow_role_switch));
            }
            Self::Disconnect { handle, reason } => {
                if *handle > MAX_CONN_HANDLE {
                    out.truncate(start);
                    return Err(Error::OutOfRange);
                }
                out.extend_from_slice(&handle.to_le_bytes());
                out.push(*reason);
            }
            Self::AcceptConnectionRequest { bd_addr, role } => {
                out.extend_from_slice(&bd_addr.to_le_bytes());
                out.push(*role as u8);
            }
            Self::RejectConnectionRequest { bd_addr, reason } => {
                out.extend_from_slice(&bd_addr.to_le_bytes());
                out.push(*reason);
            }
            Self::RemoteNameRequest {
                bd_addr,
                page_scan_repetition_mode,
                clock_offset,
            } => {
                out.extend_from_slice(&bd_addr.to_le_bytes());
                out.push(*page_scan_repetition_mode);
                out.push(0x00); // Reserved (Vol 4, Part E, Sec 7.1.19)
                out.extend_from_slice(&clock_offset.to_le_bytes());
            }
            Self::LeSetScanParameters {
                scan_type,
                scan_interval,
                scan_window,
                own_address_type,
                scanning_filter_policy,
            } => {
                if !(0x0004..=0x4000).contains(scan_interval)
                    || !(0x0004..=0x4000).contains(scan_window)
                    || scan_window > scan_interval
                {
                    out.truncate(start);
                    return Err(Error::OutOfRange);
                }
                out.push(*scan_type as u8);
                out.extend_from_slice(&scan_interval.to_le_bytes());
                out.extend_from_slice(&scan_window.to_le_bytes());
                out.push(*own_address_type);
                out.push(*scanning_filter_policy);
            }
            Self::LeSetScanEnable {
                enable,
                filter_duplicates,
            } => {
                out.push(u8::from(*enable));
                out.push(u8::from(*filter_duplicates));
            }
            Self::IoCapabilityRequestReply {
                bd_addr,
                io_capability,
                oob_data_present,
                auth_requirements,
            } => {
                out.extend_from_slice(&bd_addr.to_le_bytes());
                out.push(*io_capability as u8);
                out.push(u8::from(*oob_data_present));
                out.push(*auth_requirements as u8);
            }
            Self::IoCapabilityRequestNegativeReply { bd_addr, reason } => {
                out.extend_from_slice(&bd_addr.to_le_bytes());
                out.push(*reason);
            }
            Self::UserConfirmationRequestReply { bd_addr }
            | Self::UserConfirmationRequestNegativeReply { bd_addr }
            | Self::LinkKeyRequestNegativeReply { bd_addr }
            | Self::PinCodeRequestNegativeReply { bd_addr } => {
                out.extend_from_slice(&bd_addr.to_le_bytes());
            }
            Self::LinkKeyRequestReply { bd_addr, link_key } => {
                out.extend_from_slice(&bd_addr.to_le_bytes());
                out.extend_from_slice(link_key);
            }
            Self::PinCodeRequestReply {
                bd_addr,
                pin_len,
                pin_code,
            } => {
                if *pin_len == 0 || *pin_len > 16 {
                    out.truncate(start);
                    return Err(Error::OutOfRange);
                }
                out.extend_from_slice(&bd_addr.to_le_bytes());
                out.push(*pin_len);
                out.extend_from_slice(pin_code);
            }
            Self::Raw { params, .. } => {
                if params.len() > MAX_CMD_PARAMS {
                    out.truncate(start);
                    return Err(Error::OutOfRange);
                }
                out.extend_from_slice(params);
            }
        }

        let param_len = out.len() - start - 3;
        if param_len > MAX_CMD_PARAMS {
            out.truncate(start);
            return Err(Error::OutOfRange);
        }
        out[start + 2] = param_len as u8;
        Ok(())
    }

    /// Encodes the command into a fresh `Vec<u8>` (without the leading H4 indicator byte).
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        self.encode_into(&mut out)?;
        Ok(out)
    }
}

/// Decoded return parameters of `HCI_Read_Local_Version_Information` (`0x1001`, Vol 4, Part E, Sec 7.4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalVersion {
    pub status: u8,
    pub hci_version: u8,
    pub hci_subversion: u16,
    pub lmp_version: u8,
    pub company_id: u16,
    pub lmp_subversion: u16,
}

impl LocalVersion {
    /// Parses the 9-byte return parameters from `Command_Complete`.
    pub fn parse(params: &[u8]) -> Result<Self, Error> {
        if params.len() < 9 {
            return Err(Error::BufferTooShort);
        }
        Ok(Self {
            status: params[0],
            hci_version: params[1],
            hci_subversion: read_u16_le(params, 2)?,
            lmp_version: params[4],
            company_id: read_u16_le(params, 5)?,
            lmp_subversion: read_u16_le(params, 7)?,
        })
    }
}

/// Decoded return parameters of `HCI_Read_Buffer_Size` (`0x1005`, Vol 4, Part E, Sec 7.4.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferSize {
    pub status: u8,
    pub acl_data_packet_len: u16,
    pub sco_data_packet_len: u8,
    pub total_num_acl_packets: u16,
    pub total_num_sco_packets: u16,
}

impl BufferSize {
    /// Parses the 8-byte return parameters from `Command_Complete`.
    pub fn parse(params: &[u8]) -> Result<Self, Error> {
        if params.len() < 8 {
            return Err(Error::BufferTooShort);
        }
        Ok(Self {
            status: params[0],
            acl_data_packet_len: read_u16_le(params, 1)?,
            sco_data_packet_len: params[3],
            total_num_acl_packets: read_u16_le(params, 4)?,
            total_num_sco_packets: read_u16_le(params, 6)?,
        })
    }
}

/// Decoded return parameters of `HCI_Read_BD_ADDR` (`0x1009`, Vol 4, Part E, Sec 7.4.6).
pub fn parse_read_bd_addr(params: &[u8]) -> Result<(u8, BdAddr), Error> {
    if params.len() < 7 {
        return Err(Error::BufferTooShort);
    }
    Ok((params[0], read_addr_le(params, 1)?))
}

/// One entry of `HCI_Inquiry_Result` (`0x02`, Vol 4, Part E, Sec 7.7.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InquiryResultEntry {
    pub bd_addr: BdAddr,
    pub page_scan_repetition_mode: u8,
    pub class_of_device: [u8; 3],
    pub clock_offset: u16,
}

/// One entry of `HCI_Inquiry_Result_with_RSSI` (`0x22`, Vol 4, Part E, Sec 7.7.33).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InquiryResultRssiEntry {
    pub bd_addr: BdAddr,
    pub page_scan_repetition_mode: u8,
    pub class_of_device: [u8; 3],
    pub clock_offset: u16,
    pub rssi: i8,
}

/// Decoded `HCI_Extended_Inquiry_Result` (`0x2F`, Vol 4, Part E, Sec 7.7.38).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtendedInquiryResult {
    pub bd_addr: BdAddr,
    pub page_scan_repetition_mode: u8,
    pub class_of_device: [u8; 3],
    pub clock_offset: u16,
    pub rssi: i8,
    /// 240-byte Extended Inquiry Response data.
    pub eir_data: [u8; 240],
}

/// One handle/count pair in `HCI_Number_Of_Completed_Packets` (`0x13`, Vol 4, Part E, Sec 7.7.19).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompletedPacketsEntry {
    pub handle: u16,
    pub count: u16,
}

/// One report inside `HCI_LE_Advertising_Report` (`0x3E` subevent `0x02`, Vol 4, Part E, Sec 7.7.65.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeAdvertisingReport {
    pub event_type: u8,
    pub address_type: u8,
    pub address: BdAddr,
    /// Up to 31 octets of legacy advertising data.
    pub data: Vec<u8>,
    pub rssi: i8,
}

/// Decoded `HCI_LE_Meta_Event` (`0x3E`, Vol 4, Part E, Sec 7.7.65).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeMetaEvent {
    /// Subevent `0x02` (Sec 7.7.65.2).
    AdvertisingReport(Vec<LeAdvertisingReport>),
    /// Unhandled LE subevent preserved verbatim.
    Other { subevent: u8, params: Vec<u8> },
}

/// Decoded HCI event packet (Vol 4, Part E, Sec 7.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// `0x01` (Sec 7.7.1).
    InquiryComplete { status: u8 },
    /// `0x02` (Sec 7.7.2).
    InquiryResult(Vec<InquiryResultEntry>),
    /// `0x03` (Sec 7.7.3).
    ConnectionComplete {
        status: u8,
        handle: u16,
        bd_addr: BdAddr,
        link_type: u8,
        encryption_enabled: bool,
    },
    /// `0x04` (Sec 7.7.4).
    ConnectionRequest {
        bd_addr: BdAddr,
        class_of_device: [u8; 3],
        link_type: u8,
    },
    /// `0x05` (Sec 7.7.5).
    DisconnectionComplete {
        status: u8,
        handle: u16,
        reason: u8,
    },
    /// `0x07` (Sec 7.7.7). `name` is trimmed at the first NUL byte.
    RemoteNameRequestComplete {
        status: u8,
        bd_addr: BdAddr,
        name: Vec<u8>,
    },
    /// `0x0E` (Sec 7.7.14).
    CommandComplete {
        num_hci_command_packets: u8,
        opcode: u16,
        return_params: Vec<u8>,
    },
    /// `0x0F` (Sec 7.7.15).
    CommandStatus {
        status: u8,
        num_hci_command_packets: u8,
        opcode: u16,
    },
    /// `0x13` (Sec 7.7.19).
    NumberOfCompletedPackets(Vec<CompletedPacketsEntry>),
    /// `0x16` (Sec 7.7.22).
    PinCodeRequest { bd_addr: BdAddr },
    /// `0x17` (Sec 7.7.23).
    LinkKeyRequest { bd_addr: BdAddr },
    /// `0x18` (Sec 7.7.24).
    LinkKeyNotification {
        bd_addr: BdAddr,
        link_key: [u8; 16],
        key_type: u8,
    },
    /// `0x22` (Sec 7.7.33).
    InquiryResultWithRssi(Vec<InquiryResultRssiEntry>),
    /// `0x2F` (Sec 7.7.38). Boxed to keep [`Event`] small (EIR carries 240 bytes).
    ExtendedInquiryResult(Box<ExtendedInquiryResult>),
    /// `0x31` (Sec 7.7.40).
    IoCapabilityRequest { bd_addr: BdAddr },
    /// `0x32` (Sec 7.7.41).
    IoCapabilityResponse {
        bd_addr: BdAddr,
        io_capability: u8,
        oob_data_present: bool,
        auth_requirements: u8,
    },
    /// `0x33` (Sec 7.7.42).
    UserConfirmationRequest { bd_addr: BdAddr, numeric_value: u32 },
    /// `0x36` (Sec 7.7.45).
    SimplePairingComplete { status: u8, bd_addr: BdAddr },
    /// `0x3E` (Sec 7.7.65).
    LeMeta(LeMetaEvent),
    /// Any other valid HCI event packet not explicitly modeled.
    Unknown { code: u8, params: Vec<u8> },
}

impl Event {
    /// Decodes an HCI event packet (`[event_code, param_len, params...]`, without H4 indicator).
    ///
    /// Reference: Vol 4, Part E, Sec 5.4.4 and Sec 7.7.
    pub fn decode(pkt: &[u8]) -> Result<Self, Error> {
        if pkt.len() < 2 {
            return Err(Error::BufferTooShort);
        }
        let code = pkt[0];
        let param_len = pkt[1] as usize;
        if pkt.len() != 2 + param_len {
            return Err(Error::InvalidLength);
        }
        let p = &pkt[2..];

        match code {
            evt::INQUIRY_COMPLETE => {
                if p.len() != 1 {
                    return Err(Error::InvalidLength);
                }
                Ok(Self::InquiryComplete { status: p[0] })
            }
            evt::INQUIRY_RESULT => {
                // Vol 4, Part E, Sec 5.2 & 7.7.2: interleaved 14-byte records per response.
                if p.is_empty() {
                    return Err(Error::BufferTooShort);
                }
                let n = p[0] as usize;
                let expected = 1usize
                    .checked_add(n.checked_mul(14).ok_or(Error::InvalidLength)?)
                    .ok_or(Error::InvalidLength)?;
                if p.len() != expected {
                    return Err(Error::InvalidLength);
                }
                let mut out = Vec::with_capacity(n);
                for i in 0..n {
                    let off = 1 + i * 14;
                    out.push(InquiryResultEntry {
                        bd_addr: read_addr_le(p, off)?,
                        page_scan_repetition_mode: p[off + 6],
                        // p[off + 7..off + 9]: Reserved (formerly Period/Scan Mode)
                        class_of_device: [p[off + 9], p[off + 10], p[off + 11]],
                        clock_offset: read_u16_le(p, off + 12)?,
                    });
                }
                Ok(Self::InquiryResult(out))
            }
            evt::CONNECTION_COMPLETE => {
                // Vol 4, Part E, Sec 7.7.3: 11 octets
                if p.len() != 11 {
                    return Err(Error::InvalidLength);
                }
                Ok(Self::ConnectionComplete {
                    status: p[0],
                    handle: read_u16_le(p, 1)? & 0x0FFF,
                    bd_addr: read_addr_le(p, 3)?,
                    link_type: p[9],
                    encryption_enabled: p[10] != 0,
                })
            }
            evt::CONNECTION_REQUEST => {
                // Vol 4, Part E, Sec 7.7.4: 10 octets
                if p.len() != 10 {
                    return Err(Error::InvalidLength);
                }
                Ok(Self::ConnectionRequest {
                    bd_addr: read_addr_le(p, 0)?,
                    class_of_device: [p[6], p[7], p[8]],
                    link_type: p[9],
                })
            }
            evt::DISCONNECTION_COMPLETE => {
                // Vol 4, Part E, Sec 7.7.5: 4 octets
                if p.len() != 4 {
                    return Err(Error::InvalidLength);
                }
                Ok(Self::DisconnectionComplete {
                    status: p[0],
                    handle: read_u16_le(p, 1)? & 0x0FFF,
                    reason: p[3],
                })
            }
            evt::REMOTE_NAME_REQUEST_COMPLETE => {
                // Vol 4, Part E, Sec 7.7.7: 1 + 6 + 248 = 255 octets
                if p.len() != 255 {
                    return Err(Error::InvalidLength);
                }
                let raw = &p[7..255];
                let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
                Ok(Self::RemoteNameRequestComplete {
                    status: p[0],
                    bd_addr: read_addr_le(p, 1)?,
                    name: raw[..end].to_vec(),
                })
            }
            evt::COMMAND_COMPLETE => {
                // Vol 4, Part E, Sec 7.7.14: >= 3 octets
                if p.len() < 3 {
                    return Err(Error::BufferTooShort);
                }
                Ok(Self::CommandComplete {
                    num_hci_command_packets: p[0],
                    opcode: read_u16_le(p, 1)?,
                    return_params: p[3..].to_vec(),
                })
            }
            evt::COMMAND_STATUS => {
                // Vol 4, Part E, Sec 7.7.15: 4 octets
                if p.len() != 4 {
                    return Err(Error::InvalidLength);
                }
                Ok(Self::CommandStatus {
                    status: p[0],
                    num_hci_command_packets: p[1],
                    opcode: read_u16_le(p, 2)?,
                })
            }
            evt::NUMBER_OF_COMPLETED_PACKETS => {
                // Vol 4, Part E, Sec 5.2 & 7.7.19: 1 + 4 * Number_Of_Handles
                if p.is_empty() {
                    return Err(Error::BufferTooShort);
                }
                let n = p[0] as usize;
                let expected = 1usize
                    .checked_add(n.checked_mul(4).ok_or(Error::InvalidLength)?)
                    .ok_or(Error::InvalidLength)?;
                if p.len() != expected {
                    return Err(Error::InvalidLength);
                }
                let mut entries = Vec::with_capacity(n);
                for i in 0..n {
                    let off = 1 + i * 4;
                    entries.push(CompletedPacketsEntry {
                        handle: read_u16_le(p, off)? & 0x0FFF,
                        count: read_u16_le(p, off + 2)?,
                    });
                }
                Ok(Self::NumberOfCompletedPackets(entries))
            }
            evt::PIN_CODE_REQUEST => {
                // Vol 4, Part E, Sec 7.7.22: 6 octets
                if p.len() != 6 {
                    return Err(Error::InvalidLength);
                }
                Ok(Self::PinCodeRequest {
                    bd_addr: read_addr_le(p, 0)?,
                })
            }
            evt::LINK_KEY_REQUEST => {
                // Vol 4, Part E, Sec 7.7.23: 6 octets
                if p.len() != 6 {
                    return Err(Error::InvalidLength);
                }
                Ok(Self::LinkKeyRequest {
                    bd_addr: read_addr_le(p, 0)?,
                })
            }
            evt::LINK_KEY_NOTIFICATION => {
                // Vol 4, Part E, Sec 7.7.24: 6 + 16 + 1 = 23 octets
                if p.len() != 23 {
                    return Err(Error::InvalidLength);
                }
                let mut link_key = [0u8; 16];
                link_key.copy_from_slice(&p[6..22]);
                Ok(Self::LinkKeyNotification {
                    bd_addr: read_addr_le(p, 0)?,
                    link_key,
                    key_type: p[22],
                })
            }
            evt::INQUIRY_RESULT_WITH_RSSI => {
                // Vol 4, Part E, Sec 5.2 & 7.7.33: 1 + 14 * Num_Responses
                if p.is_empty() {
                    return Err(Error::BufferTooShort);
                }
                let n = p[0] as usize;
                let expected = 1usize
                    .checked_add(n.checked_mul(14).ok_or(Error::InvalidLength)?)
                    .ok_or(Error::InvalidLength)?;
                if p.len() != expected {
                    return Err(Error::InvalidLength);
                }
                let mut out = Vec::with_capacity(n);
                for i in 0..n {
                    let off = 1 + i * 14;
                    out.push(InquiryResultRssiEntry {
                        bd_addr: read_addr_le(p, off)?,
                        page_scan_repetition_mode: p[off + 6],
                        // p[off + 7]: Reserved
                        class_of_device: [p[off + 8], p[off + 9], p[off + 10]],
                        clock_offset: read_u16_le(p, off + 11)?,
                        rssi: p[off + 13] as i8,
                    });
                }
                Ok(Self::InquiryResultWithRssi(out))
            }
            evt::EXTENDED_INQUIRY_RESULT => {
                // Vol 4, Part E, Sec 7.7.38: 1 + 6 + 1 + 1 + 3 + 2 + 1 + 240 = 255 octets
                if p.len() != 255 || p[0] != 1 {
                    return Err(Error::InvalidLength);
                }
                let mut eir_data = [0u8; 240];
                eir_data.copy_from_slice(&p[15..255]);
                Ok(Self::ExtendedInquiryResult(Box::new(
                    ExtendedInquiryResult {
                        bd_addr: read_addr_le(p, 1)?,
                        page_scan_repetition_mode: p[7],
                        // p[8]: Reserved
                        class_of_device: [p[9], p[10], p[11]],
                        clock_offset: read_u16_le(p, 12)?,
                        rssi: p[14] as i8,
                        eir_data,
                    },
                )))
            }
            evt::IO_CAPABILITY_REQUEST => {
                // Vol 4, Part E, Sec 7.7.40: 6 octets
                if p.len() != 6 {
                    return Err(Error::InvalidLength);
                }
                Ok(Self::IoCapabilityRequest {
                    bd_addr: read_addr_le(p, 0)?,
                })
            }
            evt::IO_CAPABILITY_RESPONSE => {
                // Vol 4, Part E, Sec 7.7.41: 9 octets
                if p.len() != 9 {
                    return Err(Error::InvalidLength);
                }
                Ok(Self::IoCapabilityResponse {
                    bd_addr: read_addr_le(p, 0)?,
                    io_capability: p[6],
                    oob_data_present: p[7] != 0,
                    auth_requirements: p[8],
                })
            }
            evt::USER_CONFIRMATION_REQUEST => {
                // Vol 4, Part E, Sec 7.7.42: 6 + 4 = 10 octets
                if p.len() != 10 {
                    return Err(Error::InvalidLength);
                }
                Ok(Self::UserConfirmationRequest {
                    bd_addr: read_addr_le(p, 0)?,
                    numeric_value: read_u32_le(p, 6)?,
                })
            }
            evt::SIMPLE_PAIRING_COMPLETE => {
                // Vol 4, Part E, Sec 7.7.45: 1 + 6 = 7 octets
                if p.len() != 7 {
                    return Err(Error::InvalidLength);
                }
                Ok(Self::SimplePairingComplete {
                    status: p[0],
                    bd_addr: read_addr_le(p, 1)?,
                })
            }
            evt::LE_META => {
                // Vol 4, Part E, Sec 7.7.65
                if p.is_empty() {
                    return Err(Error::BufferTooShort);
                }
                let subevent = p[0];
                let sub = &p[1..];
                if subevent == evt::LE_SUBEVENT_ADVERTISING_REPORT {
                    Ok(Self::LeMeta(LeMetaEvent::AdvertisingReport(
                        decode_le_adv_reports(sub)?,
                    )))
                } else {
                    Ok(Self::LeMeta(LeMetaEvent::Other {
                        subevent,
                        params: sub.to_vec(),
                    }))
                }
            }
            _ => Ok(Self::Unknown {
                code,
                params: p.to_vec(),
            }),
        }
    }
}

fn decode_le_adv_reports(sub: &[u8]) -> Result<Vec<LeAdvertisingReport>, Error> {
    // Vol 4, Part E, Sec 7.7.65.2: Num_Reports followed by interleaved reports:
    // Event_Type (1), Address_Type (1), Address (6), Data_Length (1, <=31), Data (N), RSSI (1).
    if sub.is_empty() {
        return Err(Error::BufferTooShort);
    }
    let count = sub[0] as usize;
    let mut off = 1usize;
    let mut reports = Vec::with_capacity(count);
    for _ in 0..count {
        if off + 9 > sub.len() {
            return Err(Error::BufferTooShort);
        }
        let event_type = sub[off];
        let address_type = sub[off + 1];
        let address = read_addr_le(sub, off + 2)?;
        let data_len = sub[off + 8] as usize;
        if data_len > 31 {
            return Err(Error::InvalidLength);
        }
        let data_start = off + 9;
        let rssi_off = data_start + data_len;
        if rssi_off >= sub.len() {
            return Err(Error::BufferTooShort);
        }
        let data = sub[data_start..rssi_off].to_vec();
        let rssi = sub[rssi_off] as i8;
        off = rssi_off + 1;
        reports.push(LeAdvertisingReport {
            event_type,
            address_type,
            address,
            data,
            rssi,
        });
    }
    if off != sub.len() {
        return Err(Error::InvalidLength);
    }
    Ok(reports)
}
