//! Broadcom PCIe `msgbuf` ring protocol encoders, decoders, and ring index arithmetic.
//!
//! Zero heap allocations and `#![forbid(unsafe_code)]`: all encoders and decoders operate
//! directly on caller-provided `&[u8]` and `&mut [u8]` slices.
//!
//! Protocol facts (from Linux `brcmfmac/msgbuf.c` and `pcie.c`, ISC):
//! - Every message begins with an 8-byte `msgbuf_common_hdr`.
//! - D2H completion messages carry a 4-byte `msgbuf_completion_hdr` at offset 8.
//! - Ring descriptors (`BRCMF_RING_MEM_SZ = 16`) store `max_items` at offset 4,
//!   `len_items` at offset 6, and `base_addr` (u64 LE) at offset 8.

use crate::{
    Error, read_u16_le, read_u32_le, read_u64_le, write_u16_le, write_u32_le, write_u64_le,
};

/// Message types in the Broadcom `msgbuf` protocol.
pub const MSGBUF_TYPE_GEN_STATUS: u8 = 0x01;
pub const MSGBUF_TYPE_RING_STATUS: u8 = 0x02;
pub const MSGBUF_TYPE_FLOW_RING_CREATE: u8 = 0x03;
pub const MSGBUF_TYPE_FLOW_RING_CREATE_CMPLT: u8 = 0x04;
pub const MSGBUF_TYPE_FLOW_RING_DELETE: u8 = 0x05;
pub const MSGBUF_TYPE_FLOW_RING_DELETE_CMPLT: u8 = 0x06;
pub const MSGBUF_TYPE_FLOW_RING_FLUSH: u8 = 0x07;
pub const MSGBUF_TYPE_FLOW_RING_FLUSH_CMPLT: u8 = 0x08;
pub const MSGBUF_TYPE_IOCTLPTR_REQ: u8 = 0x09;
pub const MSGBUF_TYPE_IOCTLPTR_REQ_ACK: u8 = 0x0A;
pub const MSGBUF_TYPE_IOCTL_RESP_BUF_POST: u8 = 0x0B;
pub const MSGBUF_TYPE_IOCTL_CMPLT: u8 = 0x0C;
pub const MSGBUF_TYPE_EVENT_BUF_POST: u8 = 0x0D;
pub const MSGBUF_TYPE_WL_EVENT: u8 = 0x0E;
pub const MSGBUF_TYPE_TX_POST: u8 = 0x0F;
pub const MSGBUF_TYPE_TX_STATUS: u8 = 0x10;
pub const MSGBUF_TYPE_RXBUF_POST: u8 = 0x11;
pub const MSGBUF_TYPE_RX_CMPLT: u8 = 0x12;

/// Standard item sizes (in bytes) for each common or flow ring.
pub const H2D_CTRL_SUBMIT_ITEMSIZE: usize = 40;
pub const H2D_RXPOST_SUBMIT_ITEMSIZE: usize = 32;
pub const H2D_TX_POST_ITEMSIZE: usize = 48;
pub const D2H_CTRL_COMPLETE_ITEMSIZE: usize = 24;
pub const D2H_TX_COMPLETE_ITEMSIZE: usize = 16;
pub const D2H_RX_COMPLETE_ITEMSIZE: usize = 32;

/// Ring descriptor size in chip TCM (`BRCMF_RING_MEM_SZ`).
pub const RING_DESC_SIZE: usize = 16;

/// Common 8-byte header shared by every `msgbuf` message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommonHdr {
    pub msgtype: u8,
    pub ifidx: u8,
    pub flags: u8,
    pub epoch: u8,
    pub request_id: u32,
}

impl CommonHdr {
    pub const LEN: usize = 8;

    pub fn encode(&self, out: &mut [u8]) -> Result<(), Error> {
        if out.len() < Self::LEN {
            return Err(Error::BufferTooShort);
        }
        out[0] = self.msgtype;
        out[1] = self.ifidx;
        out[2] = self.flags;
        out[3] = self.epoch;
        write_u32_le(out, 4, self.request_id)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() < Self::LEN {
            return Err(Error::BufferTooShort);
        }
        Ok(Self {
            msgtype: bytes[0],
            ifidx: bytes[1],
            flags: bytes[2],
            epoch: bytes[3],
            request_id: read_u32_le(bytes, 4)?,
        })
    }
}

/// 4-byte completion status sub-header used in D2H completion messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompletionHdr {
    pub status: i16,
    pub flow_ring_id: u16,
}

impl CompletionHdr {
    pub const LEN: usize = 4;

    pub fn encode(&self, out: &mut [u8]) -> Result<(), Error> {
        if out.len() < Self::LEN {
            return Err(Error::BufferTooShort);
        }
        write_u16_le(out, 0, self.status as u16)?;
        write_u16_le(out, 2, self.flow_ring_id)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() < Self::LEN {
            return Err(Error::BufferTooShort);
        }
        Ok(Self {
            status: read_u16_le(bytes, 0)? as i16,
            flow_ring_id: read_u16_le(bytes, 2)?,
        })
    }
}

/// H2D ioctl pointer request (`MSGBUF_TYPE_IOCTLPTR_REQ`, 40 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoctlReq {
    pub ifidx: u8,
    pub flags: u8,
    pub epoch: u8,
    pub request_id: u32,
    pub cmd: u32,
    pub trans_id: u16,
    pub input_buf_len: u16,
    pub output_buf_len: u16,
    pub req_buf_addr: u64,
}

impl IoctlReq {
    pub const LEN: usize = H2D_CTRL_SUBMIT_ITEMSIZE;

    pub fn encode(&self, out: &mut [u8]) -> Result<(), Error> {
        let slice = out.get_mut(..Self::LEN).ok_or(Error::BufferTooShort)?;
        slice.fill(0);
        CommonHdr {
            msgtype: MSGBUF_TYPE_IOCTLPTR_REQ,
            ifidx: self.ifidx,
            flags: self.flags,
            epoch: self.epoch,
            request_id: self.request_id,
        }
        .encode(slice)?;
        write_u32_le(slice, 8, self.cmd)?;
        write_u16_le(slice, 12, self.trans_id)?;
        write_u16_le(slice, 14, self.input_buf_len)?;
        write_u16_le(slice, 16, self.output_buf_len)?;
        write_u64_le(slice, 24, self.req_buf_addr)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() < Self::LEN {
            return Err(Error::BufferTooShort);
        }
        let hdr = CommonHdr::decode(bytes)?;
        if hdr.msgtype != MSGBUF_TYPE_IOCTLPTR_REQ {
            return Err(Error::InvalidHeader);
        }
        Ok(Self {
            ifidx: hdr.ifidx,
            flags: hdr.flags,
            epoch: hdr.epoch,
            request_id: hdr.request_id,
            cmd: read_u32_le(bytes, 8)?,
            trans_id: read_u16_le(bytes, 12)?,
            input_buf_len: read_u16_le(bytes, 14)?,
            output_buf_len: read_u16_le(bytes, 16)?,
            req_buf_addr: read_u64_le(bytes, 24)?,
        })
    }
}

/// D2H ioctl request ack (`MSGBUF_TYPE_IOCTLPTR_REQ_ACK`, 24 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoctlAck {
    pub hdr: CommonHdr,
    pub compl: CompletionHdr,
    pub cmd: u32,
}

impl IoctlAck {
    pub const LEN: usize = D2H_CTRL_COMPLETE_ITEMSIZE;

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() < Self::LEN {
            return Err(Error::BufferTooShort);
        }
        let hdr = CommonHdr::decode(bytes)?;
        if hdr.msgtype != MSGBUF_TYPE_IOCTLPTR_REQ_ACK {
            return Err(Error::InvalidHeader);
        }
        Ok(Self {
            hdr,
            compl: CompletionHdr::decode(&bytes[8..])?,
            cmd: read_u32_le(bytes, 12)?,
        })
    }
}

/// D2H ioctl completion (`MSGBUF_TYPE_IOCTL_CMPLT`, 24 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoctlCmplt {
    pub hdr: CommonHdr,
    pub compl: CompletionHdr,
    pub resp_len: u16,
    pub trans_id: u16,
    pub cmd: u32,
}

impl IoctlCmplt {
    pub const LEN: usize = D2H_CTRL_COMPLETE_ITEMSIZE;

    pub fn encode(&self, out: &mut [u8]) -> Result<(), Error> {
        let slice = out.get_mut(..Self::LEN).ok_or(Error::BufferTooShort)?;
        slice.fill(0);
        CommonHdr {
            msgtype: MSGBUF_TYPE_IOCTL_CMPLT,
            ..self.hdr
        }
        .encode(slice)?;
        self.compl.encode(&mut slice[8..])?;
        write_u16_le(slice, 12, self.resp_len)?;
        write_u16_le(slice, 14, self.trans_id)?;
        write_u32_le(slice, 16, self.cmd)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() < Self::LEN {
            return Err(Error::BufferTooShort);
        }
        let hdr = CommonHdr::decode(bytes)?;
        if hdr.msgtype != MSGBUF_TYPE_IOCTL_CMPLT {
            return Err(Error::InvalidHeader);
        }
        Ok(Self {
            hdr,
            compl: CompletionHdr::decode(&bytes[8..])?,
            resp_len: read_u16_le(bytes, 12)?,
            trans_id: read_u16_le(bytes, 14)?,
            cmd: read_u32_le(bytes, 16)?,
        })
    }
}

/// H2D RX buffer / event buffer / ioctl response buffer post (`32` bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RxBufPost {
    pub msgtype: u8,
    pub ifidx: u8,
    pub flags: u8,
    pub epoch: u8,
    pub request_id: u32,
    pub metadata_buf_len: u16,
    pub data_buf_len: u16,
    pub metadata_buf_addr: u64,
    pub data_buf_addr: u64,
}

impl RxBufPost {
    pub const LEN: usize = H2D_RXPOST_SUBMIT_ITEMSIZE;

    pub fn encode(&self, out: &mut [u8]) -> Result<(), Error> {
        if !matches!(
            self.msgtype,
            MSGBUF_TYPE_RXBUF_POST | MSGBUF_TYPE_EVENT_BUF_POST | MSGBUF_TYPE_IOCTL_RESP_BUF_POST
        ) {
            return Err(Error::InvalidHeader);
        }
        let slice = out.get_mut(..Self::LEN).ok_or(Error::BufferTooShort)?;
        slice.fill(0);
        CommonHdr {
            msgtype: self.msgtype,
            ifidx: self.ifidx,
            flags: self.flags,
            epoch: self.epoch,
            request_id: self.request_id,
        }
        .encode(slice)?;
        write_u16_le(slice, 8, self.metadata_buf_len)?;
        write_u16_le(slice, 10, self.data_buf_len)?;
        write_u64_le(slice, 16, self.metadata_buf_addr)?;
        write_u64_le(slice, 24, self.data_buf_addr)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() < Self::LEN {
            return Err(Error::BufferTooShort);
        }
        let hdr = CommonHdr::decode(bytes)?;
        if !matches!(
            hdr.msgtype,
            MSGBUF_TYPE_RXBUF_POST | MSGBUF_TYPE_EVENT_BUF_POST | MSGBUF_TYPE_IOCTL_RESP_BUF_POST
        ) {
            return Err(Error::InvalidHeader);
        }
        Ok(Self {
            msgtype: hdr.msgtype,
            ifidx: hdr.ifidx,
            flags: hdr.flags,
            epoch: hdr.epoch,
            request_id: hdr.request_id,
            metadata_buf_len: read_u16_le(bytes, 8)?,
            data_buf_len: read_u16_le(bytes, 10)?,
            metadata_buf_addr: read_u64_le(bytes, 16)?,
            data_buf_addr: read_u64_le(bytes, 24)?,
        })
    }
}

/// D2H RX completion (`MSGBUF_TYPE_RX_CMPLT`, 32 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RxCmplt {
    pub hdr: CommonHdr,
    pub compl: CompletionHdr,
    pub metadata_len: u16,
    pub data_len: u16,
    pub data_offset: u16,
    pub flags: u16,
    pub rx_status_0: u32,
    pub rx_status_1: u32,
}

impl RxCmplt {
    pub const LEN: usize = D2H_RX_COMPLETE_ITEMSIZE;

    pub fn encode(&self, out: &mut [u8]) -> Result<(), Error> {
        let slice = out.get_mut(..Self::LEN).ok_or(Error::BufferTooShort)?;
        slice.fill(0);
        CommonHdr {
            msgtype: MSGBUF_TYPE_RX_CMPLT,
            ..self.hdr
        }
        .encode(slice)?;
        self.compl.encode(&mut slice[8..])?;
        write_u16_le(slice, 12, self.metadata_len)?;
        write_u16_le(slice, 14, self.data_len)?;
        write_u16_le(slice, 16, self.data_offset)?;
        write_u16_le(slice, 18, self.flags)?;
        write_u32_le(slice, 20, self.rx_status_0)?;
        write_u32_le(slice, 24, self.rx_status_1)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() < Self::LEN {
            return Err(Error::BufferTooShort);
        }
        let hdr = CommonHdr::decode(bytes)?;
        if hdr.msgtype != MSGBUF_TYPE_RX_CMPLT {
            return Err(Error::InvalidHeader);
        }
        Ok(Self {
            hdr,
            compl: CompletionHdr::decode(&bytes[8..])?,
            metadata_len: read_u16_le(bytes, 12)?,
            data_len: read_u16_le(bytes, 14)?,
            data_offset: read_u16_le(bytes, 16)?,
            flags: read_u16_le(bytes, 18)?,
            rx_status_0: read_u32_le(bytes, 20)?,
            rx_status_1: read_u32_le(bytes, 24)?,
        })
    }
}

/// H2D TX packet post (`MSGBUF_TYPE_TX_POST`, 48 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TxPost {
    pub ifidx: u8,
    pub common_flags: u8,
    pub epoch: u8,
    pub request_id: u32,
    pub txhdr: [u8; 14],
    pub tx_flags: u8,
    pub seg_cnt: u8,
    pub metadata_buf_addr: u64,
    pub data_buf_addr: u64,
    pub metadata_buf_len: u16,
    pub data_len: u16,
}

impl TxPost {
    pub const LEN: usize = H2D_TX_POST_ITEMSIZE;

    pub fn encode(&self, out: &mut [u8]) -> Result<(), Error> {
        let slice = out.get_mut(..Self::LEN).ok_or(Error::BufferTooShort)?;
        slice.fill(0);
        CommonHdr {
            msgtype: MSGBUF_TYPE_TX_POST,
            ifidx: self.ifidx,
            flags: self.common_flags,
            epoch: self.epoch,
            request_id: self.request_id,
        }
        .encode(slice)?;
        slice[8..22].copy_from_slice(&self.txhdr);
        slice[22] = self.tx_flags;
        slice[23] = self.seg_cnt;
        write_u64_le(slice, 24, self.metadata_buf_addr)?;
        write_u64_le(slice, 32, self.data_buf_addr)?;
        write_u16_le(slice, 40, self.metadata_buf_len)?;
        write_u16_le(slice, 42, self.data_len)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() < Self::LEN {
            return Err(Error::BufferTooShort);
        }
        let hdr = CommonHdr::decode(bytes)?;
        if hdr.msgtype != MSGBUF_TYPE_TX_POST {
            return Err(Error::InvalidHeader);
        }
        let mut txhdr = [0u8; 14];
        txhdr.copy_from_slice(&bytes[8..22]);
        Ok(Self {
            ifidx: hdr.ifidx,
            common_flags: hdr.flags,
            epoch: hdr.epoch,
            request_id: hdr.request_id,
            txhdr,
            tx_flags: bytes[22],
            seg_cnt: bytes[23],
            metadata_buf_addr: read_u64_le(bytes, 24)?,
            data_buf_addr: read_u64_le(bytes, 32)?,
            metadata_buf_len: read_u16_le(bytes, 40)?,
            data_len: read_u16_le(bytes, 42)?,
        })
    }
}

/// D2H TX completion (`MSGBUF_TYPE_TX_STATUS`, 16 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TxStatus {
    pub hdr: CommonHdr,
    pub compl: CompletionHdr,
    pub metadata_len: u16,
    pub tx_status: u16,
}

impl TxStatus {
    pub const LEN: usize = D2H_TX_COMPLETE_ITEMSIZE;

    pub fn encode(&self, out: &mut [u8]) -> Result<(), Error> {
        let slice = out.get_mut(..Self::LEN).ok_or(Error::BufferTooShort)?;
        slice.fill(0);
        CommonHdr {
            msgtype: MSGBUF_TYPE_TX_STATUS,
            ..self.hdr
        }
        .encode(slice)?;
        self.compl.encode(&mut slice[8..])?;
        write_u16_le(slice, 12, self.metadata_len)?;
        write_u16_le(slice, 14, self.tx_status)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() < Self::LEN {
            return Err(Error::BufferTooShort);
        }
        let hdr = CommonHdr::decode(bytes)?;
        if hdr.msgtype != MSGBUF_TYPE_TX_STATUS {
            return Err(Error::InvalidHeader);
        }
        Ok(Self {
            hdr,
            compl: CompletionHdr::decode(&bytes[8..])?,
            metadata_len: read_u16_le(bytes, 12)?,
            tx_status: read_u16_le(bytes, 14)?,
        })
    }
}

/// H2D flow ring creation request (`MSGBUF_TYPE_FLOW_RING_CREATE`, 40 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlowRingCreate {
    pub ifidx: u8,
    pub flags: u8,
    pub epoch: u8,
    pub request_id: u32,
    pub da: [u8; 6],
    pub sa: [u8; 6],
    pub tid: u8,
    pub if_flags: u8,
    pub flow_ring_id: u16,
    pub tc: u8,
    pub priority: u8,
    pub int_vector: u16,
    pub max_items: u16,
    pub len_item: u16,
    pub flow_ring_addr: u64,
}

impl FlowRingCreate {
    pub const LEN: usize = H2D_CTRL_SUBMIT_ITEMSIZE;

    pub fn encode(&self, out: &mut [u8]) -> Result<(), Error> {
        let slice = out.get_mut(..Self::LEN).ok_or(Error::BufferTooShort)?;
        slice.fill(0);
        CommonHdr {
            msgtype: MSGBUF_TYPE_FLOW_RING_CREATE,
            ifidx: self.ifidx,
            flags: self.flags,
            epoch: self.epoch,
            request_id: self.request_id,
        }
        .encode(slice)?;
        slice[8..14].copy_from_slice(&self.da);
        slice[14..20].copy_from_slice(&self.sa);
        slice[20] = self.tid;
        slice[21] = self.if_flags;
        write_u16_le(slice, 22, self.flow_ring_id)?;
        slice[24] = self.tc;
        slice[25] = self.priority;
        write_u16_le(slice, 26, self.int_vector)?;
        write_u16_le(slice, 28, self.max_items)?;
        write_u16_le(slice, 30, self.len_item)?;
        write_u64_le(slice, 32, self.flow_ring_addr)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() < Self::LEN {
            return Err(Error::BufferTooShort);
        }
        let hdr = CommonHdr::decode(bytes)?;
        if hdr.msgtype != MSGBUF_TYPE_FLOW_RING_CREATE {
            return Err(Error::InvalidHeader);
        }
        let mut da = [0u8; 6];
        let mut sa = [0u8; 6];
        da.copy_from_slice(&bytes[8..14]);
        sa.copy_from_slice(&bytes[14..20]);
        Ok(Self {
            ifidx: hdr.ifidx,
            flags: hdr.flags,
            epoch: hdr.epoch,
            request_id: hdr.request_id,
            da,
            sa,
            tid: bytes[20],
            if_flags: bytes[21],
            flow_ring_id: read_u16_le(bytes, 22)?,
            tc: bytes[24],
            priority: bytes[25],
            int_vector: read_u16_le(bytes, 26)?,
            max_items: read_u16_le(bytes, 28)?,
            len_item: read_u16_le(bytes, 30)?,
            flow_ring_addr: read_u64_le(bytes, 32)?,
        })
    }
}

/// H2D flow ring deletion request (`MSGBUF_TYPE_FLOW_RING_DELETE`, 40 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlowRingDelete {
    pub ifidx: u8,
    pub flags: u8,
    pub epoch: u8,
    pub request_id: u32,
    pub flow_ring_id: u16,
    pub reason: u16,
}

impl FlowRingDelete {
    pub const LEN: usize = H2D_CTRL_SUBMIT_ITEMSIZE;

    pub fn encode(&self, out: &mut [u8]) -> Result<(), Error> {
        let slice = out.get_mut(..Self::LEN).ok_or(Error::BufferTooShort)?;
        slice.fill(0);
        CommonHdr {
            msgtype: MSGBUF_TYPE_FLOW_RING_DELETE,
            ifidx: self.ifidx,
            flags: self.flags,
            epoch: self.epoch,
            request_id: self.request_id,
        }
        .encode(slice)?;
        write_u16_le(slice, 8, self.flow_ring_id)?;
        write_u16_le(slice, 10, self.reason)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() < Self::LEN {
            return Err(Error::BufferTooShort);
        }
        let hdr = CommonHdr::decode(bytes)?;
        if hdr.msgtype != MSGBUF_TYPE_FLOW_RING_DELETE {
            return Err(Error::InvalidHeader);
        }
        Ok(Self {
            ifidx: hdr.ifidx,
            flags: hdr.flags,
            epoch: hdr.epoch,
            request_id: hdr.request_id,
            flow_ring_id: read_u16_le(bytes, 8)?,
            reason: read_u16_le(bytes, 10)?,
        })
    }
}

/// D2H flow ring create/delete completion (`24` bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlowRingCmplt {
    pub hdr: CommonHdr,
    pub compl: CompletionHdr,
}

impl FlowRingCmplt {
    pub const LEN: usize = D2H_CTRL_COMPLETE_ITEMSIZE;

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() < Self::LEN {
            return Err(Error::BufferTooShort);
        }
        let hdr = CommonHdr::decode(bytes)?;
        if !matches!(
            hdr.msgtype,
            MSGBUF_TYPE_FLOW_RING_CREATE_CMPLT | MSGBUF_TYPE_FLOW_RING_DELETE_CMPLT
        ) {
            return Err(Error::InvalidHeader);
        }
        Ok(Self {
            hdr,
            compl: CompletionHdr::decode(&bytes[8..])?,
        })
    }
}

/// D2H wireless event notification (`MSGBUF_TYPE_WL_EVENT`, 24 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WlEvent {
    pub hdr: CommonHdr,
    pub compl: CompletionHdr,
    pub event_data_len: u16,
    pub seqnum: u16,
}

impl WlEvent {
    pub const LEN: usize = D2H_CTRL_COMPLETE_ITEMSIZE;

    pub fn encode(&self, out: &mut [u8]) -> Result<(), Error> {
        let slice = out.get_mut(..Self::LEN).ok_or(Error::BufferTooShort)?;
        slice.fill(0);
        CommonHdr {
            msgtype: MSGBUF_TYPE_WL_EVENT,
            ..self.hdr
        }
        .encode(slice)?;
        self.compl.encode(&mut slice[8..])?;
        write_u16_le(slice, 12, self.event_data_len)?;
        write_u16_le(slice, 14, self.seqnum)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() < Self::LEN {
            return Err(Error::BufferTooShort);
        }
        let hdr = CommonHdr::decode(bytes)?;
        if hdr.msgtype != MSGBUF_TYPE_WL_EVENT {
            return Err(Error::InvalidHeader);
        }
        Ok(Self {
            hdr,
            compl: CompletionHdr::decode(&bytes[8..])?,
            event_data_len: read_u16_le(bytes, 12)?,
            seqnum: read_u16_le(bytes, 14)?,
        })
    }
}

/// Ring memory descriptor stored in chip TCM (`BRCMF_RING_MEM_SZ = 16` bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RingDesc {
    pub idx: u16,
    pub ring_type: u8,
    pub max_items: u16,
    pub len_item: u16,
    pub base_addr: u64,
}

impl RingDesc {
    pub const LEN: usize = RING_DESC_SIZE;

    pub fn encode(&self, out: &mut [u8]) -> Result<(), Error> {
        let slice = out.get_mut(..Self::LEN).ok_or(Error::BufferTooShort)?;
        slice.fill(0);
        write_u16_le(slice, 0, self.idx)?;
        slice[2] = self.ring_type;
        write_u16_le(slice, 4, self.max_items)?;
        write_u16_le(slice, 6, self.len_item)?;
        write_u64_le(slice, 8, self.base_addr)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() < Self::LEN {
            return Err(Error::BufferTooShort);
        }
        let max_items = read_u16_le(bytes, 4)?;
        let len_item = read_u16_le(bytes, 6)?;
        if max_items < 2 || len_item == 0 {
            return Err(Error::InvalidLength);
        }
        Ok(Self {
            idx: read_u16_le(bytes, 0)?,
            ring_type: bytes[2],
            max_items,
            len_item,
            base_addr: read_u64_le(bytes, 8)?,
        })
    }
}

/// Pure wrap-around ring index state (`0..max_items`).
///
/// One slot is left unused to distinguish empty (`w == r`) from full (`(w + 1) % max_items == r`),
/// matching `brcmf_commonring` semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RingIndices {
    pub max_items: u16,
    pub r_ptr: u16,
    pub w_ptr: u16,
}

impl RingIndices {
    pub fn new(max_items: u16) -> Result<Self, Error> {
        if max_items < 2 {
            return Err(Error::InvalidLength);
        }
        Ok(Self {
            max_items,
            r_ptr: 0,
            w_ptr: 0,
        })
    }

    pub const fn used(&self) -> u16 {
        if self.w_ptr >= self.r_ptr {
            self.w_ptr - self.r_ptr
        } else {
            self.max_items - self.r_ptr + self.w_ptr
        }
    }

    pub const fn free(&self) -> u16 {
        (self.max_items - 1) - self.used()
    }

    pub const fn is_empty(&self) -> bool {
        self.r_ptr == self.w_ptr
    }

    pub const fn is_full(&self) -> bool {
        self.free() == 0
    }

    /// Updates `r_ptr` from firmware (bounds-checked against `max_items`).
    pub fn set_read(&mut self, r_ptr: u16) -> Result<(), Error> {
        if r_ptr >= self.max_items {
            return Err(Error::OutOfBounds);
        }
        self.r_ptr = r_ptr;
        Ok(())
    }

    /// Updates `w_ptr` from firmware (bounds-checked against `max_items`).
    pub fn set_write(&mut self, w_ptr: u16) -> Result<(), Error> {
        if w_ptr >= self.max_items {
            return Err(Error::OutOfBounds);
        }
        self.w_ptr = w_ptr;
        Ok(())
    }

    /// Reserves one slot for writing and returns the slot index, advancing `w_ptr` with wrap.
    pub fn push(&mut self) -> Result<u16, Error> {
        if self.is_full() {
            return Err(Error::RingFull);
        }
        let slot = self.w_ptr;
        let next = self.w_ptr + 1;
        self.w_ptr = if next >= self.max_items { 0 } else { next };
        Ok(slot)
    }

    /// Pops one slot for reading and returns the slot index, advancing `r_ptr` with wrap.
    pub fn pop(&mut self) -> Result<u16, Error> {
        if self.is_empty() {
            return Err(Error::RingEmpty);
        }
        let slot = self.r_ptr;
        let next = self.r_ptr + 1;
        self.r_ptr = if next >= self.max_items { 0 } else { next };
        Ok(slot)
    }
}

/// Monotonic non-zero `u32` request ID allocator with wrap-around.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestIdAlloc {
    next: u32,
}

impl RequestIdAlloc {
    pub const fn new() -> Self {
        Self { next: 1 }
    }

    pub fn alloc(&mut self) -> u32 {
        let id = self.next;
        self.next = self.next.wrapping_add(1);
        if self.next == 0 {
            self.next = 1;
        }
        id
    }
}

impl Default for RequestIdAlloc {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioctl_req_golden_bytes_and_roundtrip() {
        let req = IoctlReq {
            ifidx: 0,
            flags: 0,
            epoch: 2,
            request_id: 0x1122_3344,
            cmd: 263, // WLC_SET_VAR
            trans_id: 7,
            input_buf_len: 16,
            output_buf_len: 512,
            req_buf_addr: 0x0000_0001_ABCD_EF00,
        };
        let mut buf = [0xAAu8; IoctlReq::LEN];
        req.encode(&mut buf).unwrap();

        assert_eq!(buf[0], MSGBUF_TYPE_IOCTLPTR_REQ);
        assert_eq!(buf[3], 2);
        assert_eq!(&buf[4..8], &0x1122_3344u32.to_le_bytes());
        assert_eq!(&buf[8..12], &263u32.to_le_bytes());
        assert_eq!(&buf[12..14], &7u16.to_le_bytes());
        assert_eq!(&buf[14..16], &16u16.to_le_bytes());
        assert_eq!(&buf[16..18], &512u16.to_le_bytes());
        assert_eq!(&buf[24..32], &0x0000_0001_ABCD_EF00u64.to_le_bytes());

        assert_eq!(IoctlReq::decode(&buf).unwrap(), req);
    }

    #[test]
    fn ioctl_cmplt_and_ack_roundtrip() {
        let cmplt = IoctlCmplt {
            hdr: CommonHdr {
                msgtype: MSGBUF_TYPE_IOCTL_CMPLT,
                ifidx: 0,
                flags: 0,
                epoch: 1,
                request_id: 99,
            },
            compl: CompletionHdr {
                status: 0,
                flow_ring_id: 0,
            },
            resp_len: 64,
            trans_id: 7,
            cmd: 262,
        };
        let mut buf = [0u8; IoctlCmplt::LEN];
        cmplt.encode(&mut buf).unwrap();
        assert_eq!(IoctlCmplt::decode(&buf).unwrap(), cmplt);

        // Build an IoctlAck manually
        buf.fill(0);
        buf[0] = MSGBUF_TYPE_IOCTLPTR_REQ_ACK;
        write_u32_le(&mut buf, 4, 42).unwrap();
        write_u16_le(&mut buf, 8, (-1i16) as u16).unwrap();
        write_u32_le(&mut buf, 12, 263).unwrap();
        let ack = IoctlAck::decode(&buf).unwrap();
        assert_eq!(ack.hdr.request_id, 42);
        assert_eq!(ack.compl.status, -1);
        assert_eq!(ack.cmd, 263);
    }

    #[test]
    fn tx_rx_flow_and_event_roundtrip() {
        let tx = TxPost {
            ifidx: 0,
            common_flags: 0x01,
            epoch: 3,
            request_id: 1001,
            txhdr: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 0x08, 0x00],
            tx_flags: 0x20,
            seg_cnt: 1,
            metadata_buf_addr: 0,
            data_buf_addr: 0x9000_0000,
            metadata_buf_len: 0,
            data_len: 1500,
        };
        let mut tx_buf = [0u8; TxPost::LEN];
        tx.encode(&mut tx_buf).unwrap();
        assert_eq!(TxPost::decode(&tx_buf).unwrap(), tx);

        let tx_st = TxStatus {
            hdr: CommonHdr {
                msgtype: MSGBUF_TYPE_TX_STATUS,
                ifidx: 0,
                flags: 0,
                epoch: 3,
                request_id: 1001,
            },
            compl: CompletionHdr {
                status: 0,
                flow_ring_id: 2,
            },
            metadata_len: 0,
            tx_status: 0,
        };
        let mut txs_buf = [0u8; TxStatus::LEN];
        tx_st.encode(&mut txs_buf).unwrap();
        assert_eq!(TxStatus::decode(&txs_buf).unwrap(), tx_st);

        let rxp = RxBufPost {
            msgtype: MSGBUF_TYPE_RXBUF_POST,
            ifidx: 0,
            flags: 0,
            epoch: 0,
            request_id: 55,
            metadata_buf_len: 0,
            data_buf_len: 2048,
            metadata_buf_addr: 0,
            data_buf_addr: 0x8000_4000,
        };
        let mut rxp_buf = [0u8; RxBufPost::LEN];
        rxp.encode(&mut rxp_buf).unwrap();
        assert_eq!(RxBufPost::decode(&rxp_buf).unwrap(), rxp);

        let rxc = RxCmplt {
            hdr: CommonHdr {
                msgtype: MSGBUF_TYPE_RX_CMPLT,
                ifidx: 0,
                flags: 0,
                epoch: 1,
                request_id: 55,
            },
            compl: CompletionHdr {
                status: 0,
                flow_ring_id: 0,
            },
            metadata_len: 0,
            data_len: 128,
            data_offset: 4,
            flags: 0,
            rx_status_0: 0,
            rx_status_1: 0,
        };
        let mut rxc_buf = [0u8; RxCmplt::LEN];
        rxc.encode(&mut rxc_buf).unwrap();
        assert_eq!(RxCmplt::decode(&rxc_buf).unwrap(), rxc);

        let frc = FlowRingCreate {
            ifidx: 0,
            flags: 0,
            epoch: 0,
            request_id: 77,
            da: [0x11; 6],
            sa: [0x22; 6],
            tid: 0,
            if_flags: 0,
            flow_ring_id: 2,
            tc: 0,
            priority: 0,
            int_vector: 0,
            max_items: 512,
            len_item: 48,
            flow_ring_addr: 0xA000_0000,
        };
        let mut frc_buf = [0u8; FlowRingCreate::LEN];
        frc.encode(&mut frc_buf).unwrap();
        assert_eq!(FlowRingCreate::decode(&frc_buf).unwrap(), frc);

        let frd = FlowRingDelete {
            ifidx: 0,
            flags: 0,
            epoch: 0,
            request_id: 78,
            flow_ring_id: 2,
            reason: 1,
        };
        let mut frd_buf = [0u8; FlowRingDelete::LEN];
        frd.encode(&mut frd_buf).unwrap();
        assert_eq!(FlowRingDelete::decode(&frd_buf).unwrap(), frd);

        let ev = WlEvent {
            hdr: CommonHdr {
                msgtype: MSGBUF_TYPE_WL_EVENT,
                ifidx: 0,
                flags: 0,
                epoch: 0,
                request_id: 88,
            },
            compl: CompletionHdr {
                status: 0,
                flow_ring_id: 0,
            },
            event_data_len: 96,
            seqnum: 5,
        };
        let mut ev_buf = [0u8; WlEvent::LEN];
        ev.encode(&mut ev_buf).unwrap();
        assert_eq!(WlEvent::decode(&ev_buf).unwrap(), ev);
    }

    #[test]
    fn ring_desc_and_indices_wraparound() {
        let desc = RingDesc {
            idx: 2,
            ring_type: 1,
            max_items: 4,
            len_item: 48,
            base_addr: 0x1000_2000,
        };
        let mut buf = [0u8; RingDesc::LEN];
        desc.encode(&mut buf).unwrap();
        assert_eq!(RingDesc::decode(&buf).unwrap(), desc);

        let mut ring = RingIndices::new(4).unwrap();
        assert!(ring.is_empty());
        assert_eq!(ring.free(), 3);
        assert_eq!(ring.push().unwrap(), 0);
        assert_eq!(ring.push().unwrap(), 1);
        assert_eq!(ring.push().unwrap(), 2);
        assert!(ring.is_full());
        assert_eq!(ring.push().unwrap_err(), Error::RingFull);

        assert_eq!(ring.pop().unwrap(), 0);
        assert_eq!(ring.pop().unwrap(), 1);
        assert_eq!(ring.push().unwrap(), 3);
        assert_eq!(ring.push().unwrap(), 0); // wrapped!
        assert!(ring.is_full());
        assert_eq!(ring.pop().unwrap(), 2);
        assert_eq!(ring.pop().unwrap(), 3);
        assert_eq!(ring.pop().unwrap(), 0);
        assert!(ring.is_empty());
        assert_eq!(ring.pop().unwrap_err(), Error::RingEmpty);
    }

    #[test]
    fn request_id_allocator_skips_zero_on_wrap() {
        let mut alloc = RequestIdAlloc { next: u32::MAX };
        assert_eq!(alloc.alloc(), u32::MAX);
        assert_eq!(alloc.alloc(), 1);
        assert_eq!(alloc.alloc(), 2);
    }

    #[test]
    fn rejects_short_buffers_and_wrong_msgtype() {
        assert_eq!(
            CommonHdr::decode(&[0; 7]).unwrap_err(),
            Error::BufferTooShort
        );
        let mut bad = [0u8; TxPost::LEN];
        bad[0] = MSGBUF_TYPE_RX_CMPLT;
        assert_eq!(TxPost::decode(&bad).unwrap_err(), Error::InvalidHeader);
    }
}
