//! Apple A8 DWC2 CDC-ECM Ethernet + CDC-ACM console gadget (`apple,t7000-dwc2`).
//!
//! Full Slave/PIO device-mode implementation in pure Rust:
//! - EP0 control state machine (Device, Config, CDC-ECM Functional, String descriptors,
//!   `SET_ADDRESS`, `SET_CONFIGURATION`, `SET_INTERFACE`, `SET_ETHERNET_PACKET_FILTER`)
//! - EP1 IN (`0x81`) & EP2 OUT (`0x02`) Bulk Ethernet pipes bridged into `vibe-net`'s `usb0`,
//!   EP3 IN (`0x83`) interrupt notification (ECM).
//! - Optional ACM console: interfaces 2/3, EP5 bulk IN/OUT (`0x85`/`0x05`), EP6 interrupt IN
//!   (`0x86`) (`usbacm=off` disables).
//! - Endpoint directions are fixed in the A8 core (measured: `DAINTMSK` reads back `0x01f501eb`):
//!   EP0 bidirectional, EP1/EP3 IN only, EP2/EP4 OUT only, EP5..EP8 bidirectional. Every
//!   endpoint used here must exist in that direction (`EP_HW_DIR`, checked at compile time and
//!   in the descriptor ktest). `DIEPCTL.TXFNUM` is the TX FIFO index, not the endpoint number.
//! - Exposes a standard CDC-ECM Ethernet adapter (`VID 0x05ac / PID 0x4145`) over Lightning
//!   so Windows/WSL can connect via TCP/IP and SSH (`/bin/sshd`) and share internet.

use alloc::collections::VecDeque;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::drivers::net::{self, NetDevice};
use crate::mm::{self, mmio::MmioRegion};
use crate::sync::{Once, SpinLock};
use crate::{dtb, info, irq, time, warn};

// Synopsys DWC2 Core Global registers
const GAHBCFG: usize = 0x008;
const GUSBCFG: usize = 0x00c;
const GRSTCTL: usize = 0x010;
const GINTSTS: usize = 0x014;
const GINTMSK: usize = 0x018;
const GRXSTSP: usize = 0x020;
const GRXFSIZ: usize = 0x024;
const GNPTXFSIZ: usize = 0x028;
const GSNPSID: usize = 0x040;
const GHWCFG3: usize = 0x04c;
const DIEPTXF1: usize = 0x104;
const DIEPTXF2: usize = 0x108;
const DIEPTXF3: usize = 0x10c;
const DIEPTXF4: usize = 0x110;

// Device-mode registers
const DCFG: usize = 0x800;
const DCTL: usize = 0x804;
const DSTS: usize = 0x808;
const DIEPMSK: usize = 0x810;
const DOEPMSK: usize = 0x814;
const DAINT: usize = 0x818;
const DAINTMSK: usize = 0x81c;
const DIEPEMPMSK: usize = 0x834;

// Per-endpoint register helpers
const fn diepctl(ep: usize) -> usize {
    0x900 + ep * 0x20
}
const fn diepint(ep: usize) -> usize {
    0x908 + ep * 0x20
}
const fn dieptsiz(ep: usize) -> usize {
    0x910 + ep * 0x20
}
const fn dtxfsts(ep: usize) -> usize {
    0x918 + ep * 0x20
}
const fn doepctl(ep: usize) -> usize {
    0xb00 + ep * 0x20
}
const fn doepint(ep: usize) -> usize {
    0xb08 + ep * 0x20
}
const fn doeptsiz(ep: usize) -> usize {
    0xb10 + ep * 0x20
}
const fn ep_fifo(ep: usize) -> usize {
    0x1000 + ep * 0x1000
}

// Endpoint plan. Directions are fixed by the hardware (bit 0 = IN exists, bit 1 = OUT exists),
// indexed by endpoint number.
const EP_HW_DIR: [u8; 9] = [3, 1, 2, 1, 2, 3, 3, 3, 3];
const EP_COUNT: usize = 7; // EP0..EP6 are the endpoints this driver uses.
const EP_ECM_IN: usize = 1;
const EP_ECM_OUT: usize = 2;
const EP_ECM_NOTIFY: usize = 3;
const EP_ACM_DATA: usize = 5;
const EP_ACM_NOTIFY: usize = 6;
// Dedicated TX FIFO indices (`DIEPCTL.TXFNUM`, `DIEPTXFn`, `GRSTCTL.TXFNUM`).
const FIFO_ECM_IN: u32 = 1;
const FIFO_ECM_NOTIFY: u32 = 2;
const FIFO_ACM_DATA: u32 = 3;
const FIFO_ACM_NOTIFY: u32 = 4;
// Endpoint addresses (bit 7 = IN).
const ADDR_ECM_IN: u16 = 0x80 | EP_ECM_IN as u16;
const ADDR_ECM_OUT: u16 = EP_ECM_OUT as u16;
const ADDR_ECM_NOTIFY: u16 = 0x80 | EP_ECM_NOTIFY as u16;
const ADDR_ACM_IN: u16 = 0x80 | EP_ACM_DATA as u16;
const ADDR_ACM_OUT: u16 = EP_ACM_DATA as u16;
const ADDR_ACM_NOTIFY: u16 = 0x80 | EP_ACM_NOTIFY as u16;

/// True when the core implements the endpoint address in that direction.
const fn hw_endpoint_exists(addr: u16) -> bool {
    let ep = (addr & 0xf) as usize;
    ep < EP_HW_DIR.len() && EP_HW_DIR[ep] & if addr & 0x80 != 0 { 1 } else { 2 } != 0
}

const _: () = {
    assert!(hw_endpoint_exists(ADDR_ECM_IN));
    assert!(hw_endpoint_exists(ADDR_ECM_OUT));
    assert!(hw_endpoint_exists(ADDR_ECM_NOTIFY));
    assert!(hw_endpoint_exists(ADDR_ACM_IN));
    assert!(hw_endpoint_exists(ADDR_ACM_OUT));
    assert!(hw_endpoint_exists(ADDR_ACM_NOTIFY));
};

const fn in_bit(ep: usize) -> u32 {
    1 << ep
}
const fn out_bit(ep: usize) -> u32 {
    1 << (16 + ep)
}

// Bit definitions
const GAHBCFG_GLBLINTRMSK: u32 = 1 << 0;
const GAHBCFG_DMAEN: u32 = 1 << 5;
const GAHBCFG_TXEMPTY_LEVEL: u32 = (1 << 7) | (1 << 8);
const GUSBCFG_FDMOD: u32 = 1 << 30;
const GUSBCFG_FHMOD: u32 = 1 << 29;

const GRSTCTL_CSFTRST: u32 = 1 << 0;
const GRSTCTL_RXFFLSH: u32 = 1 << 4;
const GRSTCTL_TXFFLSH: u32 = 1 << 5;
const GRSTCTL_TXFNUM_ALL: u32 = 0x10 << 6;
const GRSTCTL_AHBIDLE: u32 = 1 << 31;

const GINT_RXFLVL: u32 = 1 << 4;
const GINT_USBSUSP: u32 = 1 << 11;
const GINT_WKUP: u32 = 1 << 31;
const GINT_USBRST: u32 = 1 << 12;
const GINT_ENUMDONE: u32 = 1 << 13;
const GINT_IEPINT: u32 = 1 << 18;
const GINT_OEPINT: u32 = 1 << 19;

const DCTL_SFTDISCON: u32 = 1 << 1;
const DCTL_CGNPINNAK: u32 = 1 << 8;
const DCTL_CGOUTNAK: u32 = 1 << 10;

const EPCTL_EPENA: u32 = 1 << 31;
const EPCTL_EPDIS: u32 = 1 << 30;
const EPCTL_SETD0PID: u32 = 1 << 28;
const EPCTL_SNAK: u32 = 1 << 27;
const EPCTL_CNAK: u32 = 1 << 26;
const EPCTL_STALL: u32 = 1 << 21;
const EPCTL_USBACTEP: u32 = 1 << 15;

const EPINT_XFERCOMPL: u32 = 1 << 0;
const EPINT_SETUP: u32 = 1 << 3;
const EPINT_DISABLED: u32 = 1 << 1;
const EPINT_AHBERR: u32 = 1 << 2;
const EPINT_TXEMPTY: u32 = 1 << 7;
const EPINT_PKTERR: u32 = 1 << 8;
const EPINT_PKTDROP: u32 = 1 << 11;
const IN_ERRORS: u32 = EPINT_DISABLED | EPINT_AHBERR | EPINT_SETUP | EPINT_PKTERR;
const OUT_ERRORS: u32 = EPINT_DISABLED | EPINT_AHBERR | EPINT_PKTERR | EPINT_PKTDROP;
const IRQ_MASK: u32 = GINT_USBRST | GINT_ENUMDONE | GINT_RXFLVL | GINT_IEPINT | GINT_OEPINT;

const PKTSTS_OUT_DATA: u32 = 2;
const PKTSTS_OUT_DONE: u32 = 3;
const PKTSTS_SETUP_DONE: u32 = 4;
const PKTSTS_SETUP_DATA: u32 = 6;

const MAX_FRAME: usize = 1536;
const RX_RING_CAP: usize = 32;
const FALLBACK_MAC: [u8; 6] = [0x02, 0x6e, 0x36, 0x31, 0x00, 0x01];
const ACM_RING: usize = 2048;

struct AcmTx {
    bytes: [u8; ACM_RING],
    head: usize,
    len: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AcmReset {
    Idle,
    Disable(u64),
    Flush(u8, u64),
    Failed,
}

impl AcmReset {
    fn advance(self, disabled: bool, flushing: bool, now: u64) -> Self {
        match self {
            Self::Disable(_) if disabled && !flushing => Self::Flush(3, now + 5_000_000),
            Self::Flush(3, _) if !flushing => Self::Flush(4, now + 5_000_000),
            Self::Flush(4, _) if !flushing => Self::Idle,
            Self::Disable(deadline) | Self::Flush(_, deadline) if now >= deadline => Self::Failed,
            state => state,
        }
    }
}

impl AcmTx {
    fn new() -> Self {
        Self {
            bytes: [0; ACM_RING],
            head: 0,
            len: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) -> usize {
        let n = bytes.len().min(ACM_RING - self.len);
        for (i, b) in bytes[..n].iter().enumerate() {
            self.bytes[(self.head + self.len + i) % ACM_RING] = *b;
        }
        self.len += n;
        n
    }

    fn consume(&mut self, n: usize) {
        self.head = (self.head + n) % ACM_RING;
        self.len -= n;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FifoLayout {
    rx: u32,
    ep0: u32,
    ep1: u32,
    ep2: u32,
    ep3: u32,
    ep4: u32,
}

impl FifoLayout {
    fn new(hwcfg3: u32, rx: Option<u32>, ep0: Option<u32>, tx: &[u8], acm: bool) -> Option<Self> {
        let total = hwcfg3 >> 16;
        if !tx.len().is_multiple_of(4) || tx.len() > 8 {
            return None;
        }
        let cell = |i| {
            tx.get(i..i + 4)
                .map(|b| u32::from_be_bytes(b.try_into().unwrap()))
        };
        let rx = rx.unwrap_or(if total >= 1024 { 512 } else { 256 });
        let ep0 = ep0.unwrap_or(64);
        let ep2 = cell(4).unwrap_or(32);
        // Dedicated FIFOs: one HS bulk packet on ACM data (FIFO 3), minimum depth on ACM notify (FIFO 4).
        let ep3 = if acm { 128 } else { 0 };
        let ep4 = if acm { 16 } else { 0 };
        let remaining = total.checked_sub(
            rx.checked_add(ep0)?
                .checked_add(ep2)?
                .checked_add(ep3)?
                .checked_add(ep4)?,
        )?;
        let ep1 = cell(0).unwrap_or(remaining.min(416));
        // RX holds a HS packet plus status/setup entries; every TX FIFO holds at least one packet.
        if rx < 256 || ep0 < 16 || ep1 < 128 || ep2 < 16 || ep1 > remaining {
            return None;
        }
        Some(Self {
            rx,
            ep0,
            ep1,
            ep2,
            ep3,
            ep4,
        })
    }
}

fn tx_fifo_chunk(remaining: usize, mps: usize, depth: u32, free: u32) -> usize {
    let room = depth.min(free) as usize * 4;
    if remaining <= room {
        remaining
    } else {
        // Never create an early short packet in the middle of an ECM frame.
        (room / mps) * mps
    }
}

fn derive_mac(local: Option<&[u8]>, serial: Option<&str>) -> [u8; 6] {
    let mut mac = if let Some(bytes) =
        local.filter(|b| b.len() == 6 && b[0] & 1 == 0 && b.iter().any(|v| *v != 0))
    {
        bytes.try_into().unwrap()
    } else if let Some(serial) = serial.filter(|s| !s.is_empty()) {
        // FNV-1a is a stable identity hash, not a source of randomness or a secret.
        let hash = serial.bytes().fold(0xcbf29ce484222325u64, |h, b| {
            (h ^ b as u64).wrapping_mul(0x100000001b3)
        });
        hash.to_be_bytes()[2..].try_into().unwrap()
    } else {
        FALLBACK_MAC
    };
    mac[0] = (mac[0] & !1) | 2;
    mac
}

fn peer_mac(mut mac: [u8; 6]) -> [u8; 6] {
    // A distinct address on the same board, preserving the historical fallback pair.
    mac[5] = mac[5].wrapping_add(1);
    mac
}

fn mac_string_desc(mac: [u8; 6]) -> Vec<u8> {
    let mut out = vec![26, 3];
    for b in mac {
        for nibble in [b >> 4, b & 15] {
            out.extend_from_slice(&[b"0123456789ABCDEF"[nibble as usize], 0]);
        }
    }
    out
}

fn valid_setup(s: [u8; 8], configured: bool, acm: bool) -> bool {
    let value = u16::from_le_bytes([s[2], s[3]]);
    let index = u16::from_le_bytes([s[4], s[5]]);
    let len = u16::from_le_bytes([s[6], s[7]]);
    let endpoint = matches!(index, ADDR_ECM_IN | ADDR_ECM_OUT | ADDR_ECM_NOTIFY)
        || acm && matches!(index, ADDR_ACM_IN | ADDR_ACM_OUT | ADDR_ACM_NOTIFY);
    let interface = index < if acm { 4 } else { 2 };
    match (s[0], s[1]) {
        (0x00, 5) => value <= 127 && index == 0 && len == 0,
        (0x80, 6) => {
            let kind = value >> 8;
            len > 0
                && match kind {
                    1 | 2 | 6 | 7 => value & 255 == 0 && index == 0,
                    3 => value & 255 <= 4 && (index == 0 || index == 0x0409),
                    _ => false,
                }
        }
        (0x80, 8) => value == 0 && index == 0 && len == 1,
        (0x00, 9) => value <= 1 && index == 0 && len == 0,
        (0x81, 10) => configured && value == 0 && interface && len == 1,
        (0x01, 11) => {
            configured && len == 0 && interface && (index == 1 && value <= 1 || value == 0)
        }
        (0x02, 1) => configured && value == 0 && endpoint && len == 0,
        (0x80, 0) => value == 0 && index == 0 && len == 2,
        (0x81, 0) => configured && value == 0 && interface && len == 2,
        (0x82, 0) => {
            value == 0 && len == 2 && (index == 0 || index == 0x80 || configured && endpoint)
        }
        // The advertised ECM capabilities require only SET_ETHERNET_PACKET_FILTER.
        (0x21, 0x43) => configured && index == 0 && value & !0x1f == 0 && len == 0,
        (0x21, 0x20) | (0xa1, 0x21) => configured && acm && index == 2 && value == 0 && len == 7,
        (0x21, 0x22) => configured && acm && index == 2 && value & !3 == 0 && len == 0,
        _ => false,
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct EndpointStats {
    rx_packets: u64,
    tx_packets: u64,
    errors: u64,
    overflows: u64,
}

#[derive(Default)]
struct RxFrame {
    bytes: Vec<u8>,
    dropping: bool,
}

impl RxFrame {
    fn drop_partial(&mut self) {
        self.bytes.clear();
        self.dropping = true;
    }

    fn accept(&mut self, count: usize, mps: usize, stats: &mut EndpointStats) -> bool {
        stats.rx_packets += 1;
        if !self.dropping && (count > mps || self.bytes.len() + count > MAX_FRAME) {
            self.drop_partial();
            stats.errors += 1;
            stats.overflows += 1;
        }
        !self.dropping
    }

    fn finish_packet(&mut self, count: usize, mps: usize) -> Option<Vec<u8>> {
        if count >= mps {
            return None;
        }
        // ECM boundaries are short packets (including ZLP), not per-packet OUT_DONE entries.
        let frame = if !self.dropping && self.bytes.len() >= 14 {
            Some(core::mem::take(&mut self.bytes))
        } else {
            None
        };
        self.bytes.clear();
        self.dropping = false;
        frame
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlushState {
    Idle,
    Tx(u64),
    Rx(u64),
    Failed,
}

impl FlushState {
    fn advance(self, ctl: u32, now: u64) -> Self {
        match self {
            Self::Tx(_) if ctl & GRSTCTL_TXFFLSH == 0 => Self::Rx(now + 5_000_000),
            Self::Rx(_) if ctl & GRSTCTL_RXFFLSH == 0 => Self::Idle,
            Self::Tx(deadline) | Self::Rx(deadline) if now >= deadline => Self::Failed,
            state => state,
        }
    }
}

fn needs_rearm(ctl: u32) -> bool {
    ctl & (EPCTL_EPENA | EPCTL_STALL) == 0
}

#[derive(Debug, PartialEq, Eq)]
enum InRecovery {
    None,
    Rearm,
    Complete,
}

fn in_recovery(ctl: u32, busy: bool, remaining: u32, all_loaded: bool) -> InRecovery {
    if !busy || !needs_rearm(ctl) {
        InRecovery::None
    } else if remaining == 0 && all_loaded {
        InRecovery::Complete
    } else {
        InRecovery::Rearm
    }
}

// ---------------------------------------------------------------------------------------------
// USB 2.0 CDC-ECM Descriptors

const DEV_DESC: [u8; 18] = [
    18,   // bLength
    0x01, // bDescriptorType = DEVICE
    0x00, 0x02, // bcdUSB = 2.00
    0x02, // bDeviceClass = CDC
    0x00, // bDeviceSubClass
    0x00, // bDeviceProtocol
    64,   // bMaxPacketSize0
    0xac, 0x05, // idVendor = 0x05ac (Apple)
    0x45, 0x41, // idProduct = 0x4145 (vibeOS Ethernet)
    0x00, 0x01, // bcdDevice = 1.00
    1,    // iManufacturer
    2,    // iProduct
    3,    // iSerialNumber
    1,    // bNumConfigurations
];

const DEV_QUAL_DESC: [u8; 10] = [10, 0x06, 0x00, 0x02, 0x02, 0x00, 0x00, 64, 1, 0];

#[rustfmt::skip]
fn build_config_desc(bulk_mps: u16) -> [u8; 80] {
    let mps_lo = (bulk_mps & 0xff) as u8;
    let mps_hi = (bulk_mps >> 8) as u8;
    [
        // Configuration Descriptor (9): bus-powered (0x80), 500 mA (bMaxPower = 250 * 2 mA)
        9, 0x02, 80, 0, 2, 1, 0, 0x80, 250, // Interface 0: CDC Control / ECM (9)
        9, 0x04, 0, 0, 1, 0x02, 0x06, 0x00, 0, // CDC Header Functional Descriptor (5)
        5, 0x24, 0x00, 0x10, 0x01, // CDC Union Functional Descriptor (5): control=0, data=1
        5, 0x24, 0x06, 0, 1,
        // CDC Ethernet Networking Functional Descriptor (13): iMAC=4, maxSeg=1514
        13, 0x24, 0x0f, 4, 0, 0, 0, 0, 0xea, 0x05, 0, 0, 0,
        // Endpoint 3 IN (Interrupt, 16B) (7)
        7, 0x05, ADDR_ECM_NOTIFY as u8, 0x03, 16, 0, 9,
        // Interface 1, Alt 0: CDC Data (idle, 0 endpoints) (9)
        9, 0x04, 1, 0, 0, 0x0a, 0x00, 0x00, 0,
        // Interface 1, Alt 1: CDC Data (active, 2 bulk endpoints) (9)
        9, 0x04, 1, 1, 2, 0x0a, 0x00, 0x00, 0, // Endpoint 1 IN (Bulk) (7)
        7, 0x05, ADDR_ECM_IN as u8, 0x02, mps_lo, mps_hi, 0, // Endpoint 2 OUT (Bulk) (7)
        7, 0x05, ADDR_ECM_OUT as u8, 0x02, mps_lo, mps_hi, 0,
    ]
}

#[rustfmt::skip]
fn config_desc(bulk_mps: u16, acm: bool) -> Vec<u8> {
    let ecm = build_config_desc(bulk_mps);
    if !acm {
        return ecm.to_vec();
    }
    let mut out = ecm[..9].to_vec();
    out.extend_from_slice(&[8, 11, 0, 2, 2, 6, 0, 0]); // ECM IAD, interfaces 0/1.
    out.extend_from_slice(&ecm[9..]);
    let [lo, hi] = bulk_mps.to_le_bytes();
    out.extend_from_slice(&[
        // ACM IAD: interfaces 2/3, AT protocol.
        8, 11, 2, 2, 2, 2, 1, 0, // ACM control.
        9, 4, 2, 0, 1, 2, 2, 1, 0, // CDC header.
        5, 0x24, 0, 0x10, 1, // Call management: data interface 3.
        5, 0x24, 1, 0, 3, // ACM: line coding/control state + SERIAL_STATE.
        4, 0x24, 2, 2, // Union: master 2, slave 3.
        5, 0x24, 6, 2, 3, // Notification IN (EP6).
        7, 5, ADDR_ACM_NOTIFY as u8, 3, 16, 0, 9, // Data interface, bulk IN/OUT (EP5).
        9, 4, 3, 0, 2, 0x0a, 0, 0, 0, // EP5 IN.
        7, 5, ADDR_ACM_IN as u8, 2, lo, hi, 0, // EP5 OUT.
        7, 5, ADDR_ACM_OUT as u8, 2, lo, hi, 0,
    ]);
    let len = (out.len() as u16).to_le_bytes();
    out[2..4].copy_from_slice(&len);
    out[4] = 4;
    out
}

fn device_desc(acm: bool) -> [u8; 18] {
    let mut desc = DEV_DESC;
    if acm {
        // The IAD device class lets Windows enumerate each function separately.
        desc[4..7].copy_from_slice(&[0xef, 2, 1]);
    }
    desc
}

// Fallback for T7000 trees without a PHY reference.
const LEGACY_USB_PHYS: &[(&str, &str)] =
    &[("apple,t7000-dwc2", "/soc/bus@20c000000/phy@20c000030")];

// Preserve the existing USB identity for this board.
const USB_SERIALS: &[(&str, &str)] = &[("apple,t7000-dwc2", "n61-vibeos-01")];

fn usb_serial() -> &'static str {
    let fdt = dtb::get();
    USB_SERIALS
        .iter()
        .find(|(compatible, _)| fdt.find_compatible(compatible).next().is_some())
        .map_or("vibeos-01", |(_, serial)| *serial)
}

fn build_string_desc(idx: u8) -> Option<Vec<u8>> {
    if idx == 0 {
        return Some(vec![4, 0x03, 0x09, 0x04]); // en-US
    }
    let s = match idx {
        1 => "vibeOS",
        2 => "vibeOS iPhone 6 Ethernet",
        3 => usb_serial(),
        4 => return Some(mac_string_desc(peer_mac(FALLBACK_MAC))),
        _ => return None,
    };
    let mut out = Vec::with_capacity(2 + s.len() * 2);
    out.push((2 + s.len() * 2) as u8);
    out.push(0x03);
    for b in s.bytes() {
        out.push(b);
        out.push(0);
    }
    Some(out)
}

// ---------------------------------------------------------------------------------------------
// Driver state

struct Dwc2Inner {
    bulk_mps: u16,
    configured: bool,
    alt_setting: u8,
    setup_buf: [u8; 8],
    setup_valid: bool,
    ep0_tx: Vec<u8>,
    ep0_tx_off: usize,
    ep0_tx_busy: bool,
    ep1_tx_busy: bool,
    ep1_need_zlp: bool,
    ep1_tx: Vec<u8>,
    ep1_tx_off: usize,
    acm_tx: AcmTx,
    acm_ready: bool,
    acm_reset: AcmReset,
    acm_in_flight: Option<usize>,
    acm_zlp: bool,
    acm_suspended: bool,
    acm_notify_pending: bool,
    acm_notify_busy: bool,
    line_coding: [u8; 7],
    control_line_state: u16,
    ep0_line_pending: bool,
    ep0_line_data: Option<[u8; 7]>,
    rx: RxFrame,
    rx_queue: VecDeque<Vec<u8>>,
    tx_buf: Vec<u8>,
    tx_queued: VecDeque<Vec<u8>>,
    flush: FlushState,
    stats: [EndpointStats; EP_COUNT],
    spurious_irqs: u64,
    missed_irqs: u64,
    next_stats_log: u64,
    stats_dirty: bool,
    service_timer: Option<time::timer::TimerId>,
    service_generation: usize,
    irq_watch_pending: bool,
}

pub struct AppleDwc2Net {
    regs: MmioRegion,
    mac: [u8; 6],
    ep1_fifo_words: u32,
    acm: bool,
    acm_dropped: AtomicU64,
    link_up: AtomicBool,
    rx_dropped: AtomicU64,
    inner: SpinLock<Dwc2Inner>,
}

static DWC2: Once<&'static AppleDwc2Net> = Once::new();

/// Best-effort console mirror, safe even while another CPU holds the USB lock.
/// Configured USB is the connection criterion; DTR/RTS are stored but ignored.
pub fn console_write(bytes: &[u8]) {
    let Some(dev) = DWC2.get().filter(|dev| dev.acm) else {
        return;
    };
    let Some(mut inner) = dev.inner.try_lock() else {
        dev.acm_dropped
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        return;
    };
    let n = if inner.acm_ready && !inner.acm_suspended && inner.flush == FlushState::Idle {
        inner.acm_tx.push(bytes)
    } else {
        0
    };
    dev.acm_dropped
        .fetch_add((bytes.len() - n) as u64, Ordering::Relaxed);
    if n > 0 && inner.acm_in_flight.is_none() {
        // TXEMPTY is a level IRQ: unmasking an idle FIFO kicks the IRQ drain.
        dev.tx_empty_irq(EP_ACM_DATA, true);
    }
}

impl AppleDwc2Net {
    fn tx_empty_irq(&self, ep: usize, enabled: bool) {
        let mask = self.regs.read32(DIEPEMPMSK) & !(1 << ep);
        self.regs
            .write32(DIEPEMPMSK, mask | if enabled { 1 << ep } else { 0 });
    }

    fn arm_acm_out(&self, mps: u16) {
        self.regs
            .write32(doeptsiz(EP_ACM_DATA), (1 << 19) | mps as u32);
        self.regs.write32(
            doepctl(EP_ACM_DATA),
            EPCTL_EPENA | EPCTL_CNAK | EPCTL_USBACTEP | (2 << 18) | mps as u32,
        );
    }

    fn configure_acm(&self, inner: &mut Dwc2Inner, bus_reset: bool) {
        if !self.acm {
            return;
        }
        self.acm_dropped
            .fetch_add(inner.acm_tx.len as u64, Ordering::Relaxed);
        inner.acm_tx.consume(inner.acm_tx.len);
        inner.acm_ready = false;
        inner.acm_reset = AcmReset::Idle;
        inner.acm_in_flight = None;
        inner.acm_zlp = false;
        inner.acm_suspended = false;
        inner.control_line_state = 0;
        inner.ep0_line_pending = false;
        inner.ep0_line_data = None;
        inner.acm_notify_busy = false;
        inner.acm_notify_pending = inner.configured;
        self.tx_empty_irq(EP_ACM_DATA, false);
        self.tx_empty_irq(EP_ACM_NOTIFY, false);
        if bus_reset {
            // The bus reset and shared FIFO flush retire all active ACM transfers.
            return;
        }
        // Reconfiguration must retire old packets before resetting DATA0 or reusing a FIFO.
        // EPDIS completes asynchronously; neither EP0 nor the IRQ waits for it. Only the IN
        // endpoints own FIFOs. An armed OUT endpoint ignores EPDIS unless global OUT NAK is in
        // effect (a host's bus reset + SET_CONFIGURATION leaves EP5 OUT armed), so it is only
        // NAKed here and reprogrammed by `enable_acm`, as the ECM OUT endpoint is.
        let out = doepctl(EP_ACM_DATA);
        self.regs.write32(out, self.regs.read32(out) | EPCTL_SNAK);
        for reg in [diepctl(EP_ACM_DATA), diepctl(EP_ACM_NOTIFY)] {
            let ctl = self.regs.read32(reg);
            self.regs.write32(
                reg,
                ctl | EPCTL_SNAK
                    | if ctl & EPCTL_EPENA != 0 {
                        EPCTL_EPDIS
                    } else {
                        0
                    },
            );
        }
        inner.acm_reset = AcmReset::Disable(time::now_ns() + 10_000_000);
        self.schedule_service(inner, 1_000_000);
    }

    fn service_acm_reset(&self, inner: &mut Dwc2Inner) {
        let old = inner.acm_reset;
        if matches!(old, AcmReset::Idle | AcmReset::Failed) {
            return;
        }
        let disabled = [diepctl(EP_ACM_DATA), diepctl(EP_ACM_NOTIFY)]
            .iter()
            .all(|reg| self.regs.read32(*reg) & EPCTL_EPENA == 0);
        inner.acm_reset = old.advance(
            disabled,
            self.regs.read32(GRSTCTL) & GRSTCTL_TXFFLSH != 0,
            time::now_ns(),
        );
        if old == inner.acm_reset {
            return;
        }
        match inner.acm_reset {
            AcmReset::Flush(ep, _) => self
                .regs
                .write32(GRSTCTL, GRSTCTL_TXFFLSH | ((ep as u32) << 6)),
            AcmReset::Idle => self.enable_acm(inner),
            AcmReset::Failed => {
                warn!(
                    "apple-dwc2: ACM reset stuck in {old:?} (DIEPCTL5={:#x} DIEPCTL6={:#x} GRSTCTL={:#x}); console off until the next configuration",
                    self.regs.read32(diepctl(EP_ACM_DATA)),
                    self.regs.read32(diepctl(EP_ACM_NOTIFY)),
                    self.regs.read32(GRSTCTL),
                );
                inner.stats[EP_ACM_DATA].errors += 1;
                inner.stats_dirty = true;
            }
            AcmReset::Disable(_) => {}
        }
    }

    fn enable_acm(&self, inner: &mut Dwc2Inner) {
        let acm_bits = in_bit(EP_ACM_DATA) | in_bit(EP_ACM_NOTIFY) | out_bit(EP_ACM_DATA);
        let mask = self.regs.read32(DAINTMSK) & !acm_bits;
        if !inner.configured {
            self.regs.write32(DAINTMSK, mask);
            return;
        }
        for (ep, fifo, kind, mps) in [
            (EP_ACM_DATA, FIFO_ACM_DATA, 2, inner.bulk_mps as u32),
            (EP_ACM_NOTIFY, FIFO_ACM_NOTIFY, 3, 16),
        ] {
            self.regs.write32(diepint(ep), 0xffff_ffff);
            self.regs.write32(
                diepctl(ep),
                EPCTL_USBACTEP | EPCTL_SETD0PID | EPCTL_SNAK | fifo << 22 | kind << 18 | mps,
            );
        }
        self.regs.write32(doepint(EP_ACM_DATA), 0xffff_ffff);
        self.regs.write32(
            doepctl(EP_ACM_DATA),
            EPCTL_USBACTEP | EPCTL_SETD0PID | EPCTL_SNAK | (2 << 18) | inner.bulk_mps as u32,
        );
        self.regs.write32(DAINTMSK, mask | acm_bits);
        inner.acm_ready = true;
        self.arm_acm_out(inner.bulk_mps);
        self.tx_empty_irq(EP_ACM_NOTIFY, true);
    }

    fn pump_acm_tx(&self, inner: &mut Dwc2Inner) {
        if !inner.acm_ready || inner.acm_suspended {
            return;
        }
        if inner.acm_in_flight.is_none() {
            let n = inner.acm_tx.len.min(inner.bulk_mps as usize);
            if (n > 0 || inner.acm_zlp)
                && self.regs.read32(dtxfsts(EP_ACM_DATA)) & 0xffff >= n.div_ceil(4) as u32
                && self.regs.read32(diepctl(EP_ACM_DATA)) & EPCTL_STALL == 0
            {
                let mut packet = [0; 512];
                for (i, b) in packet[..n].iter_mut().enumerate() {
                    *b = inner.acm_tx.bytes[(inner.acm_tx.head + i) % ACM_RING];
                }
                inner.acm_in_flight = Some(n);
                inner.acm_zlp = n == inner.bulk_mps as usize;
                self.regs
                    .write32(dieptsiz(EP_ACM_DATA), (1 << 19) | n as u32);
                self.regs.write32(
                    diepctl(EP_ACM_DATA),
                    EPCTL_EPENA
                        | EPCTL_CNAK
                        | EPCTL_USBACTEP
                        | (FIFO_ACM_DATA << 22)
                        | (2 << 18)
                        | inner.bulk_mps as u32,
                );
                self.write_fifo(EP_ACM_DATA, &packet[..n]);
            }
        }
        // A busy endpoint wakes us on completion; an empty/halted one needs no level IRQ.
        self.tx_empty_irq(
            EP_ACM_DATA,
            inner.acm_in_flight.is_none()
                && (inner.acm_tx.len > 0 || inner.acm_zlp)
                && self.regs.read32(diepctl(EP_ACM_DATA)) & EPCTL_STALL == 0,
        );
        if inner.acm_notify_pending
            && !inner.acm_notify_busy
            && self.regs.read32(dtxfsts(EP_ACM_NOTIFY)) & 0xffff >= 3
            && self.regs.read32(diepctl(EP_ACM_NOTIFY)) & EPCTL_STALL == 0
        {
            inner.acm_notify_pending = false;
            inner.acm_notify_busy = true;
            self.regs.write32(dieptsiz(EP_ACM_NOTIFY), (1 << 19) | 10);
            self.regs.write32(
                diepctl(EP_ACM_NOTIFY),
                EPCTL_EPENA
                    | EPCTL_CNAK
                    | EPCTL_USBACTEP
                    | (FIFO_ACM_NOTIFY << 22)
                    | (3 << 18)
                    | 16,
            );
            // SERIAL_STATE: carrier present on the virtual console, control interface 2.
            self.write_fifo(EP_ACM_NOTIFY, &[0xa1, 0x20, 0, 0, 2, 0, 2, 0, 3, 0]);
        }
        self.tx_empty_irq(
            EP_ACM_NOTIFY,
            inner.acm_notify_pending
                && !inner.acm_notify_busy
                && self.regs.read32(diepctl(EP_ACM_NOTIFY)) & EPCTL_STALL == 0,
        );
    }

    fn complete_acm_tx(&self, inner: &mut Dwc2Inner) {
        if self.regs.read32(dieptsiz(EP_ACM_DATA)) & 0x7ffff != 0 {
            return;
        }
        if let Some(n) = inner.acm_in_flight.take() {
            inner.acm_tx.consume(n);
            inner.stats[EP_ACM_DATA].tx_packets += 1;
        }
        self.pump_acm_tx(inner);
    }

    fn schedule_service(&self, inner: &mut Dwc2Inner, delay: u64) {
        if let Some(id) = inner.service_timer.take() {
            time::timer::cancel(id);
        }
        inner.service_generation = inner.service_generation.wrapping_add(1);
        inner.service_timer = Some(time::timer::add(
            time::Instant::from_nanos(time::now_ns() + delay),
            time::timer::TimerAction::Call(dwc2_service, inner.service_generation),
        ));
    }

    fn start_flush(&self, inner: &mut Dwc2Inner) {
        self.regs.write32(GINTMSK, GINT_USBRST);
        self.regs.write32(DAINTMSK, 0);
        self.regs.write32(DIEPEMPMSK, 0);
        for ep in 0..=if self.acm {
            EP_ACM_NOTIFY
        } else {
            EP_ECM_NOTIFY
        } {
            self.regs.write32(diepint(ep), 0xffff_ffff);
            self.regs.write32(doepint(ep), 0xffff_ffff);
        }
        self.regs
            .write32(GRSTCTL, GRSTCTL_TXFFLSH | GRSTCTL_TXFNUM_ALL);
        inner.flush = FlushState::Tx(time::now_ns() + 5_000_000);
        self.schedule_service(inner, 1_000_000);
    }

    fn service_flush(&self, inner: &mut Dwc2Inner) {
        let old = inner.flush;
        inner.flush = old.advance(self.regs.read32(GRSTCTL), time::now_ns());
        if old == inner.flush {
            return;
        }
        inner.stats_dirty = true;
        match inner.flush {
            FlushState::Rx(_) => self.regs.write32(GRSTCTL, GRSTCTL_RXFFLSH),
            FlushState::Idle => {
                self.regs.write32(DAINTMSK, (1 << 0) | (1 << 16));
                self.regs.write32(DIEPMSK, EPINT_XFERCOMPL | IN_ERRORS);
                self.regs
                    .write32(DOEPMSK, EPINT_XFERCOMPL | EPINT_SETUP | OUT_ERRORS);
                self.arm_ep0_out();
                self.regs
                    .write32(GINTMSK, IRQ_MASK | GINT_USBSUSP | GINT_WKUP);
                self.regs.write32(
                    DCTL,
                    (self.regs.read32(DCTL) & !DCTL_SFTDISCON) | DCTL_CGOUTNAK | DCTL_CGNPINNAK,
                );
            }
            FlushState::Failed => {
                inner.stats[0].errors += 1;
                self.regs
                    .write32(DCTL, self.regs.read32(DCTL) | DCTL_SFTDISCON);
                self.regs.write32(GINTMSK, 0);
            }
            FlushState::Tx(_) => {}
        }
    }

    fn log_stats(&self) {
        let snapshot = {
            let mut inner = self.inner.lock();
            let now = time::now_ns();
            if !inner.stats_dirty || now < inner.next_stats_log {
                return;
            }
            inner.next_stats_log = now + 5_000_000_000;
            inner.stats_dirty = false;
            (
                inner.stats,
                inner.spurious_irqs,
                inner.missed_irqs,
                inner.flush,
            )
        };
        for (ep, stats) in snapshot.0.iter().enumerate() {
            info!(
                "apple-dwc2: ep{} rx={} tx={} errors={} overflows={}",
                ep, stats.rx_packets, stats.tx_packets, stats.errors, stats.overflows
            );
        }
        info!(
            "apple-dwc2: spurious-irqs={} missed-irqs={} flush={:?}",
            snapshot.1, snapshot.2, snapshot.3
        );
        if self.acm {
            info!(
                "apple-dwc2: ACM dropped bytes={}",
                self.acm_dropped.load(Ordering::Relaxed)
            );
        }
    }

    fn arm_ep0_out(&self) {
        // SUPCNT=3 (bits 30:29), PKTCNT=1 (bit 19), XFERSIZE=64
        self.regs.write32(doeptsiz(0), (3 << 29) | (1 << 19) | 64);
        self.regs.write32(doepctl(0), EPCTL_EPENA | EPCTL_CNAK);
    }

    fn stall_ep0(&self) {
        let v = self.regs.read32(diepctl(0));
        self.regs.write32(diepctl(0), v | EPCTL_STALL);
        self.arm_ep0_out();
        let v = self.regs.read32(doepctl(0));
        self.regs.write32(doepctl(0), v | EPCTL_STALL);
    }

    fn write_fifo(&self, ep: usize, data: &[u8]) {
        let port = ep_fifo(ep);
        let mut i = 0;
        while i < data.len() {
            let mut w = 0u32;
            for b in 0..4 {
                if i + b < data.len() {
                    w |= (data[i + b] as u32) << (b * 8);
                }
            }
            self.regs.write32(port, w);
            i += 4;
        }
    }

    fn read_fifo(&self, dst: &mut Vec<u8>, bcnt: usize) {
        let port = ep_fifo(0);
        let mut rem = bcnt;
        while rem > 0 {
            let w = self.regs.read32(port);
            let take = rem.min(4);
            for b in 0..take {
                dst.push(((w >> (b * 8)) & 0xff) as u8);
            }
            rem -= take;
        }
    }

    fn discard_fifo(&self, bcnt: usize) {
        let port = ep_fifo(0);
        let words = bcnt.div_ceil(4);
        for _ in 0..words {
            let _ = self.regs.read32(port);
        }
    }

    fn ep0_send_next(&self, inner: &mut Dwc2Inner) {
        let rem = inner.ep0_tx.len().saturating_sub(inner.ep0_tx_off);
        let chunk = rem.min(64);
        inner.ep0_tx_busy = true;
        self.regs.write32(dieptsiz(0), (1 << 19) | (chunk as u32));
        // EP0 MPS = 0 (64 bytes), TXFNUM = 0
        self.regs.write32(diepctl(0), EPCTL_EPENA | EPCTL_CNAK);
        if chunk > 0 {
            let slice = &inner.ep0_tx[inner.ep0_tx_off..inner.ep0_tx_off + chunk];
            self.write_fifo(0, slice);
            inner.ep0_tx_off += chunk;
        }
    }

    fn ep0_send_zlp(&self, inner: &mut Dwc2Inner) {
        inner.ep0_tx.clear();
        inner.ep0_tx_off = 0;
        inner.ep0_tx_busy = true;
        self.regs.write32(dieptsiz(0), 1 << 19);
        self.regs.write32(diepctl(0), EPCTL_EPENA | EPCTL_CNAK);
    }

    fn arm_ecm_out(&self, mps: u16) {
        self.regs
            .write32(doeptsiz(EP_ECM_OUT), (1 << 19) | (mps as u32));
        let ctl = EPCTL_EPENA | EPCTL_CNAK | EPCTL_USBACTEP | (2 << 18) | (mps as u32);
        self.regs.write32(doepctl(EP_ECM_OUT), ctl);
    }

    fn enable_data_eps(&self, inner: &mut Dwc2Inner) {
        let mps = inner.bulk_mps;
        // Ensure Global IN/OUT NAK bits are clear so bulk tokens are ACKed.
        let dctl = self.regs.read32(DCTL);
        self.regs
            .write32(DCTL, dctl | DCTL_CGOUTNAK | DCTL_CGNPINNAK);
        // Clear any latched ECM endpoint interrupts before enabling.
        self.regs.write32(diepint(EP_ECM_IN), 0xffff_ffff);
        self.regs.write32(diepint(EP_ECM_NOTIFY), 0xffff_ffff);
        self.regs.write32(doepint(EP_ECM_OUT), 0xffff_ffff);
        // EP1 IN: Bulk (type 2), TX FIFO 1, active, DATA0
        self.regs.write32(
            diepctl(EP_ECM_IN),
            EPCTL_USBACTEP
                | EPCTL_SETD0PID
                | EPCTL_SNAK
                | (FIFO_ECM_IN << 22)
                | (2 << 18)
                | (mps as u32),
        );
        // EP3 IN: Interrupt (type 3), TX FIFO 2, active, DATA0, MPS=16
        self.regs.write32(
            diepctl(EP_ECM_NOTIFY),
            EPCTL_USBACTEP | EPCTL_SETD0PID | EPCTL_SNAK | (FIFO_ECM_NOTIFY << 22) | (3 << 18) | 16,
        );
        // EP2 OUT: 2-step activation per DWC2 databook (activate + DATA0 first, then arm).
        self.regs.write32(
            doepctl(EP_ECM_OUT),
            EPCTL_USBACTEP | EPCTL_SETD0PID | EPCTL_SNAK | (2 << 18) | (mps as u32),
        );
        self.arm_ecm_out(mps);
        // Enable EP0 + ECM bulk IN/OUT interrupts
        self.regs.write32(
            DAINTMSK,
            self.regs.read32(DAINTMSK)
                | in_bit(0)
                | out_bit(0)
                | in_bit(EP_ECM_IN)
                | out_bit(EP_ECM_OUT),
        );
        inner.ep1_tx_busy = false;
        inner.ep1_need_zlp = false;
        inner.ep1_tx.clear();
        inner.ep1_tx_off = 0;
        inner.rx = RxFrame::default();
    }

    fn disable_data_eps(&self, inner: &mut Dwc2Inner) {
        for reg in [
            diepctl(EP_ECM_IN),
            diepctl(EP_ECM_NOTIFY),
            doepctl(EP_ECM_OUT),
        ] {
            let v = self.regs.read32(reg);
            self.regs.write32(reg, (v & !EPCTL_EPENA) | EPCTL_SNAK);
        }
        inner.ep1_tx_busy = false;
        inner.ep1_need_zlp = false;
        inner.ep1_tx.clear();
        inner.ep1_tx_off = 0;
        self.tx_empty_irq(EP_ECM_IN, false);
        self.regs.write32(
            DAINTMSK,
            self.regs.read32(DAINTMSK) & !(in_bit(EP_ECM_IN) | out_bit(EP_ECM_OUT)),
        );
        inner.rx = RxFrame::default();
    }

    fn pump_ep1_tx(&self, inner: &mut Dwc2Inner) {
        if inner.ep1_tx_busy
            || inner.flush != FlushState::Idle
            || !self.link_up.load(Ordering::Acquire)
        {
            return;
        }
        let mps = inner.bulk_mps as usize;
        if inner.ep1_need_zlp {
            inner.ep1_need_zlp = false;
            inner.ep1_tx_busy = true;
            self.regs.write32(dieptsiz(EP_ECM_IN), 1 << 19);
            let ctl = EPCTL_EPENA
                | EPCTL_CNAK
                | EPCTL_USBACTEP
                | (FIFO_ECM_IN << 22)
                | (2 << 18)
                | (mps as u32);
            self.regs.write32(diepctl(EP_ECM_IN), ctl);
            return;
        }
        let Some(frame) = inner.tx_queued.pop_front() else {
            return;
        };
        let len = frame.len();
        if len == 0 || len > MAX_FRAME {
            inner.stats[EP_ECM_IN].errors += 1;
            return;
        }
        let pkts = len.div_ceil(mps).max(1) as u32;
        inner.ep1_tx_busy = true;
        inner.ep1_need_zlp = (len % mps) == 0;
        inner.ep1_tx = frame;
        inner.ep1_tx_off = 0;
        self.regs
            .write32(dieptsiz(EP_ECM_IN), (pkts << 19) | (len as u32));
        let ctl = EPCTL_EPENA
            | EPCTL_CNAK
            | EPCTL_USBACTEP
            | (FIFO_ECM_IN << 22)
            | (2 << 18)
            | (mps as u32);
        self.regs.write32(diepctl(EP_ECM_IN), ctl);
        self.fill_ep1_fifo(inner);
    }

    fn fill_ep1_fifo(&self, inner: &mut Dwc2Inner) {
        let remaining = inner.ep1_tx.len().saturating_sub(inner.ep1_tx_off);
        let chunk = tx_fifo_chunk(
            remaining,
            inner.bulk_mps as usize,
            self.ep1_fifo_words,
            self.regs.read32(dtxfsts(EP_ECM_IN)) & 0xffff,
        );
        let end = inner.ep1_tx_off + chunk;
        self.write_fifo(EP_ECM_IN, &inner.ep1_tx[inner.ep1_tx_off..end]);
        inner.ep1_tx_off = end;
        // TXEMPTY is a level interrupt: mask it as soon as all bytes have been loaded.
        self.tx_empty_irq(EP_ECM_IN, end < inner.ep1_tx.len());
    }

    fn complete_ep1_tx(&self, inner: &mut Dwc2Inner) {
        if !inner.ep1_tx_busy
            || inner.ep1_tx_off != inner.ep1_tx.len()
            || self.regs.read32(dieptsiz(EP_ECM_IN)) & 0x7ffff != 0
        {
            inner.stats[EP_ECM_IN].errors += 1;
            self.recover_endpoints(inner);
            return;
        }
        inner.stats[EP_ECM_IN].tx_packets +=
            inner.ep1_tx.len().div_ceil(inner.bulk_mps as usize).max(1) as u64;
        inner.ep1_tx_busy = false;
        inner.ep1_tx.clear();
        inner.ep1_tx_off = 0;
        self.tx_empty_irq(EP_ECM_IN, false);
        self.pump_ep1_tx(inner);
    }

    fn handle_setup(&self, inner: &mut Dwc2Inner) -> bool {
        let s = inner.setup_buf;
        let valid =
            core::mem::take(&mut inner.setup_valid) && valid_setup(s, inner.configured, self.acm);
        inner.ep0_tx.clear();
        inner.ep0_tx_off = 0;
        inner.ep0_tx_busy = false;
        if !valid {
            inner.ep0_line_pending = false;
            inner.ep0_line_data = None;
            inner.stats[0].errors += 1;
            self.stall_ep0();
            return false;
        }
        let bm_req = s[0];
        let b_req = s[1];
        let w_val = u16::from_le_bytes([s[2], s[3]]);
        let w_idx = u16::from_le_bytes([s[4], s[5]]);
        let w_len = u16::from_le_bytes([s[6], s[7]]) as usize;
        let mut wake_net = false;

        match (bm_req & 0x60, b_req) {
            // Standard requests
            (0x00, 0x05) => {
                // SET_ADDRESS
                let addr = (w_val & 0x7f) as u32;
                let dcfg = (self.regs.read32(DCFG) & !(0x7f << 4)) | (addr << 4);
                self.regs.write32(DCFG, dcfg);
                self.ep0_send_zlp(inner);
            }
            (0x00, 0x06) => {
                // GET_DESCRIPTOR
                let dtype = (w_val >> 8) as u8;
                let didx = (w_val & 0xff) as u8;
                let data: Option<Vec<u8>> = match dtype {
                    0x01 => Some(device_desc(self.acm).to_vec()),
                    0x02 => Some(config_desc(inner.bulk_mps, self.acm)),
                    0x07 => {
                        let mut desc =
                            config_desc(if inner.bulk_mps == 512 { 64 } else { 512 }, self.acm);
                        desc[1] = 7;
                        Some(desc)
                    }
                    0x03 if didx == 4 => Some(mac_string_desc(peer_mac(self.mac))),
                    0x03 => build_string_desc(didx),
                    0x06 => {
                        let mut desc = DEV_QUAL_DESC;
                        if self.acm {
                            desc[4..7].copy_from_slice(&[0xef, 2, 1]);
                        }
                        Some(desc.to_vec())
                    }
                    _ => None,
                };
                if let Some(mut v) = data {
                    v.truncate(w_len);
                    inner.ep0_tx = v;
                    inner.ep0_tx_off = 0;
                    self.ep0_send_next(inner);
                } else {
                    self.stall_ep0();
                }
            }
            (0x00, 0x08) => {
                // GET_CONFIGURATION
                inner.ep0_tx = vec![u8::from(inner.configured)];
                inner.ep0_tx_off = 0;
                self.ep0_send_next(inner);
            }
            (0x00, 0x09) => {
                // SET_CONFIGURATION
                inner.configured = (w_val & 0xff) != 0;
                inner.alt_setting = 0;
                self.link_up.store(false, Ordering::Release);
                self.disable_data_eps(inner);
                self.configure_acm(inner, false);
                super::sn2400::set_usb_grant(if inner.configured { 500 } else { 100 }, inner.configured);
                wake_net = true;
                self.ep0_send_zlp(inner);
            }
            (0x00, 0x0a) => {
                // GET_INTERFACE
                inner.ep0_tx = vec![if w_idx == 1 { inner.alt_setting } else { 0 }];
                inner.ep0_tx_off = 0;
                self.ep0_send_next(inner);
            }
            (0x00, 0x0b) => {
                // SET_INTERFACE
                if w_idx == 1 {
                    inner.alt_setting = (w_val & 0xff) as u8;
                    let up = inner.alt_setting == 1;
                    if up {
                        self.enable_data_eps(inner);
                    } else {
                        self.disable_data_eps(inner);
                    }
                    self.link_up.store(up, Ordering::Release);
                    wake_net = true;
                }
                self.ep0_send_zlp(inner);
            }
            (0x00, 0x01) => {
                // CLEAR_FEATURE
                if w_val == 0 {
                    // ENDPOINT_HALT: clear STALL, reset DATA0 PID
                    let mps = inner.bulk_mps;
                    match w_idx & 0xff {
                        ADDR_ECM_IN => {
                            let v = self.regs.read32(diepctl(EP_ECM_IN));
                            self.regs
                                .write32(diepctl(EP_ECM_IN), (v & !EPCTL_STALL) | EPCTL_SETD0PID);
                        }
                        ADDR_ECM_OUT => {
                            let v = self.regs.read32(doepctl(EP_ECM_OUT));
                            self.regs
                                .write32(doepctl(EP_ECM_OUT), (v & !EPCTL_STALL) | EPCTL_SETD0PID);
                            if self.link_up.load(Ordering::Acquire) {
                                self.arm_ecm_out(mps);
                            }
                        }
                        ADDR_ECM_NOTIFY => {
                            let v = self.regs.read32(diepctl(EP_ECM_NOTIFY));
                            self.regs.write32(
                                diepctl(EP_ECM_NOTIFY),
                                (v & !EPCTL_STALL) | EPCTL_SETD0PID,
                            );
                        }
                        ADDR_ACM_IN | ADDR_ACM_NOTIFY | ADDR_ACM_OUT => {
                            let ep = (w_idx & 15) as usize;
                            let reg = if w_idx & 0x80 != 0 {
                                diepctl(ep)
                            } else {
                                doepctl(ep)
                            };
                            self.regs.write32(
                                reg,
                                (self.regs.read32(reg) & !EPCTL_STALL) | EPCTL_SETD0PID,
                            );
                            if w_idx == ADDR_ACM_OUT && inner.acm_ready {
                                self.arm_acm_out(mps);
                            }
                            self.pump_acm_tx(inner);
                        }
                        _ => {}
                    }
                }
                self.ep0_send_zlp(inner);
            }
            (0x00, 0x00) => {
                // GET_STATUS
                let status = if bm_req == 0x80 {
                    0 // Bus-powered, matching bmAttributes in the configuration descriptor.
                } else if bm_req == 0x82 {
                    let ep = (w_idx & 0xf) as usize;
                    let reg = if w_idx & 0x80 != 0 {
                        diepctl(ep)
                    } else {
                        doepctl(ep)
                    };
                    u8::from(self.regs.read32(reg) & EPCTL_STALL != 0)
                } else {
                    0
                };
                inner.ep0_tx = vec![status, 0];
                inner.ep0_tx_off = 0;
                self.ep0_send_next(inner);
            }
            (0x20, 0x43) => {
                self.ep0_send_zlp(inner);
            }
            (0x20, 0x20) => {
                // The OUT payload may already be in the RX FIFO behind the SETUP entry.
                if let Some(coding) = inner.ep0_line_data.take() {
                    inner.line_coding = coding;
                    inner.ep0_line_pending = false;
                    self.ep0_send_zlp(inner);
                } else {
                    inner.ep0_line_pending = true;
                    self.arm_ep0_out();
                }
            }
            (0x20, 0x21) => {
                inner.ep0_tx = inner.line_coding.to_vec();
                self.ep0_send_next(inner);
            }
            (0x20, 0x22) => {
                inner.control_line_state = w_val;
                self.ep0_send_zlp(inner);
            }
            _ => {
                self.stall_ep0();
            }
        }
        wake_net
    }

    fn recover_endpoints(&self, inner: &mut Dwc2Inner) {
        // FIFO data can arrive after the IRQ's initial snapshot. Let it be consumed before
        // treating an inactive OUT endpoint as a lost completion and overwriting its size.
        if inner.flush != FlushState::Idle
            || self.regs.read32(GINTSTS) & (GINT_RXFLVL | GINT_USBRST) != 0
        {
            return;
        }
        let before = inner.stats;
        if needs_rearm(self.regs.read32(doepctl(0))) {
            inner.stats[0].errors += 1;
            inner.missed_irqs += 1;
            inner.setup_valid = false;
            self.arm_ep0_out();
        }
        let ctl = self.regs.read32(diepctl(0));
        let recovery = in_recovery(
            ctl,
            inner.ep0_tx_busy,
            self.regs.read32(dieptsiz(0)) & 0x7f,
            true,
        );
        if recovery != InRecovery::None {
            inner.stats[0].errors += 1;
            inner.missed_irqs += 1;
            if recovery == InRecovery::Complete {
                self.regs.write32(diepint(0), EPINT_XFERCOMPL);
                self.complete_ep0_tx(inner);
            } else {
                self.regs
                    .write32(diepctl(0), ctl | EPCTL_EPENA | EPCTL_CNAK);
            }
        }
        if inner.acm_ready && !inner.acm_suspended {
            if needs_rearm(self.regs.read32(doepctl(EP_ACM_DATA))) {
                self.arm_acm_out(inner.bulk_mps);
            }
            if inner.acm_in_flight.is_some() {
                let ctl = self.regs.read32(diepctl(EP_ACM_DATA));
                match in_recovery(
                    ctl,
                    true,
                    self.regs.read32(dieptsiz(EP_ACM_DATA)) & 0x7ffff,
                    true,
                ) {
                    InRecovery::Complete => {
                        self.regs.write32(diepint(EP_ACM_DATA), EPINT_XFERCOMPL);
                        self.complete_acm_tx(inner);
                    }
                    InRecovery::Rearm => self
                        .regs
                        .write32(diepctl(EP_ACM_DATA), ctl | EPCTL_EPENA | EPCTL_CNAK),
                    InRecovery::None => {}
                }
            }
            if inner.acm_notify_busy {
                let ctl = self.regs.read32(diepctl(EP_ACM_NOTIFY));
                match in_recovery(
                    ctl,
                    true,
                    self.regs.read32(dieptsiz(EP_ACM_NOTIFY)) & 0x7ffff,
                    true,
                ) {
                    InRecovery::Complete => {
                        self.regs.write32(diepint(EP_ACM_NOTIFY), EPINT_XFERCOMPL);
                        inner.acm_notify_busy = false;
                        inner.stats[EP_ACM_NOTIFY].tx_packets += 1;
                    }
                    InRecovery::Rearm => self
                        .regs
                        .write32(diepctl(EP_ACM_NOTIFY), ctl | EPCTL_EPENA | EPCTL_CNAK),
                    InRecovery::None => {}
                }
            }
            self.pump_acm_tx(inner);
        }
        if !self.link_up.load(Ordering::Acquire) {
            inner.stats_dirty |= inner.stats != before;
            return;
        }
        if needs_rearm(self.regs.read32(doepctl(EP_ECM_OUT))) {
            inner.stats[EP_ECM_OUT].errors += 1;
            inner.missed_irqs += 1;
            // An unaccounted OUT completion can hide a lost fragment or frame boundary.
            inner.rx.drop_partial();
            self.arm_ecm_out(inner.bulk_mps);
        }
        if inner.ep1_tx_busy {
            let ctl = self.regs.read32(diepctl(EP_ECM_IN));
            let recovery = in_recovery(
                ctl,
                true,
                self.regs.read32(dieptsiz(EP_ECM_IN)) & 0x7ffff,
                inner.ep1_tx_off == inner.ep1_tx.len(),
            );
            if recovery != InRecovery::None {
                inner.stats[EP_ECM_IN].errors += 1;
                inner.missed_irqs += 1;
                if recovery == InRecovery::Complete {
                    self.regs.write32(diepint(EP_ECM_IN), EPINT_XFERCOMPL);
                    self.complete_ep1_tx(inner);
                } else {
                    // Retain both the residual transfer size and bytes already in the FIFO.
                    self.regs
                        .write32(diepctl(EP_ECM_IN), ctl | EPCTL_EPENA | EPCTL_CNAK);
                }
            }
            self.fill_ep1_fifo(inner);
        } else {
            self.pump_ep1_tx(inner);
        }
        inner.stats_dirty |= inner.stats != before;
    }

    fn complete_ep0_tx(&self, inner: &mut Dwc2Inner) {
        if !inner.ep0_tx_busy || self.regs.read32(dieptsiz(0)) & 0x7f != 0 {
            inner.stats[0].errors += 1;
            self.recover_endpoints(inner);
            return;
        }
        inner.stats[0].tx_packets += 1;
        inner.ep0_tx_busy = false;
        if inner.ep0_tx_off < inner.ep0_tx.len() {
            self.ep0_send_next(inner);
        } else {
            self.arm_ep0_out();
        }
    }

    fn handle_irq(&self) {
        let mut wake_net = false;

        {
            let mut inner = self.inner.lock();
            let msk = self.regs.read32(GINTMSK);
            let pending = self.regs.read32(GINTSTS) & msk;
            inner.irq_watch_pending = false;
            inner.stats_dirty = true;
            if pending == 0 {
                inner.spurious_irqs += 1;
                self.recover_endpoints(&mut inner);
                drop(inner);
                net::wake();
                return;
            }

            if (pending & GINT_USBRST) != 0 {
                let dcfg = self.regs.read32(DCFG) & !(0x7f << 4);
                self.regs.write32(DCFG, dcfg);
                inner.configured = false;
                inner.alt_setting = 0;
                inner.ep0_tx.clear();
                inner.ep0_tx_off = 0;
                inner.ep0_tx_busy = false;
                inner.setup_valid = false;
                inner.ep1_tx_busy = false;
                inner.ep1_need_zlp = false;
                inner.ep1_tx.clear();
                inner.ep1_tx_off = 0;
                inner.rx = RxFrame::default();
                inner.rx_queue.clear();
                inner.tx_queued.clear();
                self.configure_acm(&mut inner, true);
                self.link_up.store(false, Ordering::Release);
                let dctl = self.regs.read32(DCTL);
                self.regs
                    .write32(DCTL, dctl | DCTL_CGOUTNAK | DCTL_CGNPINNAK);
                self.regs.write32(GINTSTS, GINT_USBRST);
                super::sn2400::set_usb_grant(100, false);
                self.start_flush(&mut inner);
                drop(inner);
                net::wake();
                return;
            }
            if inner.flush != FlushState::Idle {
                return;
            }

            if pending & GINT_USBSUSP != 0 {
                self.regs.write32(GINTSTS, GINT_USBSUSP);
                super::sn2400::set_usb_grant(2, inner.configured);
                if self.acm {
                    inner.acm_suspended = true;
                    self.tx_empty_irq(EP_ACM_DATA, false);
                    self.tx_empty_irq(EP_ACM_NOTIFY, false);
                }
            }
            if pending & GINT_WKUP != 0 {
                self.regs.write32(GINTSTS, GINT_WKUP);
                super::sn2400::set_usb_grant(
                    if inner.configured { 500 } else { 100 },
                    inner.configured,
                );
                if self.acm {
                    inner.acm_suspended = false;
                    self.pump_acm_tx(&mut inner);
                }
            }

            if (pending & GINT_ENUMDONE) != 0 {
                let spd = (self.regs.read32(DSTS) >> 1) & 0x3;
                inner.bulk_mps = if spd == 0 { 512 } else { 64 };
                self.arm_ep0_out();
                self.regs.write32(GINTSTS, GINT_ENUMDONE);
            }

            // Invalidate before draining: a tail must never be delivered before its error IRQ.
            let out_errors = self.regs.read32(doepint(EP_ECM_OUT)) & OUT_ERRORS;
            let acm_out_errors = if inner.acm_ready {
                self.regs.read32(doepint(EP_ACM_DATA)) & OUT_ERRORS
            } else {
                0
            };
            if out_errors != 0 {
                inner.rx.drop_partial();
                inner.stats[EP_ECM_OUT].errors += 1;
                if out_errors & EPINT_PKTDROP != 0 {
                    inner.stats[EP_ECM_OUT].overflows += 1;
                    self.rx_dropped.fetch_add(1, Ordering::Relaxed);
                }
                self.regs.write32(doepint(EP_ECM_OUT), out_errors);
                wake_net = true;
            }
            if (pending & GINT_RXFLVL) != 0 {
                // Drain available RX FIFO status entries (bounded).
                for _ in 0..32 {
                    if (self.regs.read32(GINTSTS) & GINT_RXFLVL) == 0 {
                        break;
                    }
                    let grx = self.regs.read32(GRXSTSP);
                    let ep = (grx & 0xf) as usize;
                    let bcnt = ((grx >> 4) & 0x7ff) as usize;
                    let pktsts = (grx >> 17) & 0xf;
                    match (ep, pktsts) {
                        (0, PKTSTS_SETUP_DATA) if bcnt == 8 => {
                            let w0 = self.regs.read32(ep_fifo(0)).to_le_bytes();
                            let w1 = self.regs.read32(ep_fifo(0)).to_le_bytes();
                            inner.setup_buf[..4].copy_from_slice(&w0);
                            inner.setup_buf[4..].copy_from_slice(&w1);
                            inner.setup_valid = true;
                            inner.ep0_line_data = None;
                            inner.ep0_line_pending = self.acm
                                && inner.setup_buf[0..2] == [0x21, 0x20]
                                && valid_setup(inner.setup_buf, inner.configured, true);
                            inner.stats[0].rx_packets += 1;
                        }
                        (0, PKTSTS_SETUP_DATA) => {
                            self.discard_fifo(bcnt);
                            inner.setup_valid = false;
                            inner.ep0_line_pending = false;
                            inner.ep0_line_data = None;
                            inner.stats[0].errors += 1;
                            self.stall_ep0();
                        }
                        (EP_ECM_OUT, PKTSTS_OUT_DATA) => {
                            let mps = inner.bulk_mps as usize;
                            let before = inner.stats[EP_ECM_OUT].overflows;
                            let Dwc2Inner { rx, stats, .. } = &mut *inner;
                            if rx.accept(bcnt, mps, &mut stats[EP_ECM_OUT]) {
                                self.read_fifo(&mut rx.bytes, bcnt);
                            } else {
                                self.discard_fifo(bcnt);
                            }
                            if inner.stats[EP_ECM_OUT].overflows != before {
                                self.rx_dropped.fetch_add(1, Ordering::Relaxed);
                                wake_net = true;
                            }
                            if let Some(frame) = inner.rx.finish_packet(bcnt, mps) {
                                if inner.rx_queue.len() < RX_RING_CAP {
                                    inner.rx_queue.push_back(frame);
                                    wake_net = true;
                                } else {
                                    inner.stats[EP_ECM_OUT].errors += 1;
                                    inner.stats[EP_ECM_OUT].overflows += 1;
                                    self.rx_dropped.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                        (EP_ACM_DATA, PKTSTS_OUT_DATA) if inner.acm_ready => {
                            // One packet, no allocation; share the UART's console input queue.
                            let mut packet = [0; 512];
                            for at in (0..bcnt).step_by(4) {
                                let word = self.regs.read32(ep_fifo(0)).to_le_bytes();
                                let n = (bcnt - at).min(4);
                                if bcnt <= inner.bulk_mps as usize && acm_out_errors == 0 {
                                    packet[at..at + n].copy_from_slice(&word[..n]);
                                }
                            }
                            if bcnt <= inner.bulk_mps as usize && acm_out_errors == 0 {
                                let n = crate::fs::console::receive_input(&packet[..bcnt]);
                                if n < bcnt {
                                    inner.stats[EP_ACM_DATA].overflows += 1;
                                }
                                inner.stats[EP_ACM_DATA].rx_packets += 1;
                            } else if bcnt > inner.bulk_mps as usize {
                                inner.stats[EP_ACM_DATA].errors += 1;
                            }
                        }
                        (0, PKTSTS_OUT_DATA) if inner.ep0_line_pending => {
                            if bcnt == 7 {
                                let mut coding = [0; 7];
                                coding[..4]
                                    .copy_from_slice(&self.regs.read32(ep_fifo(0)).to_le_bytes());
                                coding[4..].copy_from_slice(
                                    &self.regs.read32(ep_fifo(0)).to_le_bytes()[..3],
                                );
                                inner.stats[0].rx_packets += 1;
                                inner.ep0_line_pending = false;
                                if inner.setup_valid {
                                    inner.ep0_line_data = Some(coding);
                                } else {
                                    inner.line_coding = coding;
                                    self.ep0_send_zlp(&mut inner);
                                }
                            } else {
                                self.discard_fifo(bcnt);
                                inner.ep0_line_pending = false;
                                inner.setup_valid = false;
                                inner.stats[0].errors += 1;
                                self.stall_ep0();
                            }
                        }
                        (0, PKTSTS_OUT_DATA) => {
                            self.discard_fifo(bcnt);
                            inner.stats[0].rx_packets += 1;
                            if bcnt != 0 {
                                inner.stats[0].errors += 1;
                                self.stall_ep0();
                            }
                        }
                        (_, PKTSTS_OUT_DONE | PKTSTS_SETUP_DONE) => {}
                        _ => {
                            if bcnt > 0 {
                                self.discard_fifo(bcnt);
                            }
                        }
                    }
                }
                // More entries remain: leave level IRQ asserted and finish draining on the next IRQ.
                // Processing SETUP/XFERCOMPL now could consume stale data or overwrite a live OUT size.
                if self.regs.read32(GINTSTS) & GINT_RXFLVL != 0 {
                    drop(inner);
                    net::wake();
                    return;
                }
            }

            // Re-read GINTSTS after draining RXFLVL so DOEPINT.XFERCOMPL is handled immediately.
            let oep_pending = ((pending | (self.regs.read32(GINTSTS) & msk)) & GINT_OEPINT) != 0;
            if oep_pending {
                let daint = (self.regs.read32(DAINT) & self.regs.read32(DAINTMSK)) >> 16;
                if daint == 0 && out_errors == 0 {
                    inner.spurious_irqs += 1;
                    self.recover_endpoints(&mut inner);
                    wake_net = true;
                }
                if out_errors != 0
                    && self.link_up.load(Ordering::Acquire)
                    && needs_rearm(self.regs.read32(doepctl(EP_ECM_OUT)))
                {
                    self.arm_ecm_out(inner.bulk_mps);
                }
                if (daint & (1 << 0)) != 0 {
                    let o0 = self.regs.read32(doepint(0)) & self.regs.read32(DOEPMSK);
                    self.regs.write32(doepint(0), o0);
                    if (o0 & EPINT_SETUP) != 0 {
                        if self.handle_setup(&mut inner) {
                            wake_net = true;
                        }
                    } else if (o0 & EPINT_XFERCOMPL) != 0 {
                        if needs_rearm(self.regs.read32(doepctl(0))) {
                            self.arm_ep0_out();
                        }
                    } else {
                        inner.stats[0].errors += 1;
                        inner.setup_valid = false;
                        if needs_rearm(self.regs.read32(doepctl(0))) {
                            self.arm_ep0_out();
                        }
                    }
                }
                if (daint & (1 << EP_ECM_OUT)) != 0 {
                    let o1 = self.regs.read32(doepint(EP_ECM_OUT)) & self.regs.read32(DOEPMSK);
                    self.regs.write32(doepint(EP_ECM_OUT), o1);
                    if o1 == 0 && out_errors == 0 {
                        inner.stats[EP_ECM_OUT].errors += 1;
                        inner.rx.drop_partial();
                        wake_net = true;
                    }
                    if self.link_up.load(Ordering::Acquire)
                        && needs_rearm(self.regs.read32(doepctl(EP_ECM_OUT)))
                    {
                        self.arm_ecm_out(inner.bulk_mps);
                    }
                }
                if self.acm && daint & (1 << EP_ACM_DATA) != 0 {
                    let status = self.regs.read32(doepint(EP_ACM_DATA)) & self.regs.read32(DOEPMSK);
                    self.regs.write32(doepint(EP_ACM_DATA), status);
                    if inner.acm_ready && status & OUT_ERRORS != 0 {
                        inner.stats[EP_ACM_DATA].errors += 1;
                    }
                    if inner.acm_ready && needs_rearm(self.regs.read32(doepctl(EP_ACM_DATA))) {
                        self.arm_acm_out(inner.bulk_mps);
                    }
                }
            }

            if ((pending | self.regs.read32(GINTSTS)) & msk & GINT_IEPINT) != 0 {
                let daint = self.regs.read32(DAINT) & self.regs.read32(DAINTMSK) & 0xffff;
                if daint == 0 {
                    inner.spurious_irqs += 1;
                    self.recover_endpoints(&mut inner);
                    wake_net = true;
                }
                if (daint & (1 << 0)) != 0 {
                    let i0 = self.regs.read32(diepint(0)) & self.regs.read32(DIEPMSK);
                    self.regs.write32(diepint(0), i0);
                    if (i0 & EPINT_XFERCOMPL) != 0 {
                        self.complete_ep0_tx(&mut inner);
                    } else {
                        inner.stats[0].errors += 1;
                        self.recover_endpoints(&mut inner);
                        wake_net = true;
                    }
                }
                if (daint & (1 << EP_ECM_IN)) != 0 {
                    let mask = self.regs.read32(DIEPMSK)
                        | if self.regs.read32(DIEPEMPMSK) & (1 << EP_ECM_IN) != 0 {
                            EPINT_TXEMPTY
                        } else {
                            0
                        };
                    let i1 = self.regs.read32(diepint(EP_ECM_IN)) & mask;
                    self.regs.write32(diepint(EP_ECM_IN), i1 & !EPINT_TXEMPTY);
                    if (i1 & EPINT_XFERCOMPL) != 0 {
                        self.complete_ep1_tx(&mut inner);
                        wake_net = true;
                    } else if i1 & EPINT_TXEMPTY != 0 {
                        self.fill_ep1_fifo(&mut inner);
                    }
                    if i1 & IN_ERRORS != 0 || i1 == 0 {
                        inner.stats[EP_ECM_IN].errors += 1;
                        self.recover_endpoints(&mut inner);
                        wake_net = true;
                    }
                }
                if daint & (1 << EP_ECM_NOTIFY) != 0 {
                    let i2 = self.regs.read32(diepint(EP_ECM_NOTIFY)) & self.regs.read32(DIEPMSK);
                    self.regs.write32(diepint(EP_ECM_NOTIFY), i2);
                    if i2 & EPINT_XFERCOMPL != 0 {
                        inner.stats[EP_ECM_NOTIFY].tx_packets += 1;
                    } else {
                        inner.stats[EP_ECM_NOTIFY].errors += 1;
                    }
                }
                let acm_eps: &[usize] = if self.acm {
                    &[EP_ACM_DATA, EP_ACM_NOTIFY]
                } else {
                    &[]
                };
                for &ep in acm_eps {
                    if daint & (1 << ep) == 0 {
                        continue;
                    }
                    let mask = self.regs.read32(DIEPMSK)
                        | if self.regs.read32(DIEPEMPMSK) & (1 << ep) != 0 {
                            EPINT_TXEMPTY
                        } else {
                            0
                        };
                    let status = self.regs.read32(diepint(ep)) & mask;
                    self.regs.write32(diepint(ep), status & !EPINT_TXEMPTY);
                    if status & EPINT_XFERCOMPL != 0 {
                        if ep == EP_ACM_DATA {
                            self.complete_acm_tx(&mut inner);
                        } else {
                            inner.acm_notify_busy = false;
                            inner.stats[EP_ACM_NOTIFY].tx_packets += 1;
                        }
                    }
                    if inner.acm_ready && status & IN_ERRORS != 0 {
                        inner.stats[ep].errors += 1;
                        self.recover_endpoints(&mut inner);
                    }
                    if status & EPINT_TXEMPTY != 0 {
                        self.pump_acm_tx(&mut inner);
                    }
                }
            }

            // Clear any remaining writable interrupt bits.
            let clearable = pending & !(GINT_RXFLVL | GINT_IEPINT | GINT_OEPINT);
            if clearable != 0 {
                self.regs.write32(GINTSTS, clearable);
            }
        }

        if wake_net {
            net::wake();
        }
    }
}

impl NetDevice for AppleDwc2Net {
    fn name(&self) -> &str {
        "usb0"
    }

    fn mac(&self) -> [u8; 6] {
        self.mac
    }

    fn link_up(&self) -> bool {
        self.link_up.load(Ordering::Acquire)
    }

    fn mtu(&self) -> usize {
        1500
    }

    fn receive(&self, budget: usize, f: &mut dyn FnMut(&[u8])) -> usize {
        let mut inner = self.inner.lock();
        let mut count = 0;
        while count < budget {
            let Some(frame) = inner.rx_queue.pop_front() else {
                break;
            };
            drop(inner);
            f(&frame);
            count += 1;
            inner = self.inner.lock();
        }
        count
    }

    fn tx_slot(&self) -> Option<(*mut u8, usize)> {
        let mut inner = self.inner.lock();
        if inner.tx_queued.len() >= RX_RING_CAP {
            return None;
        }
        Some((inner.tx_buf.as_mut_ptr(), inner.tx_buf.len()))
    }

    fn tx_commit(&self, len: usize) {
        let mut inner = self.inner.lock();
        if len == 0 || len > inner.tx_buf.len() || inner.tx_queued.len() >= RX_RING_CAP {
            inner.stats[EP_ECM_IN].errors += 1;
            if len > inner.tx_buf.len() || inner.tx_queued.len() >= RX_RING_CAP {
                inner.stats[EP_ECM_IN].overflows += 1;
            }
            inner.stats_dirty = true;
            return;
        }
        let frame = inner.tx_buf[..len].to_vec();
        inner.tx_queued.push_back(frame);
    }

    fn tx_flush(&self) {
        let mut inner = self.inner.lock();
        if !self.link_up.load(Ordering::Acquire) {
            inner.tx_queued.clear();
        } else {
            self.pump_ep1_tx(&mut inner);
        }
        drop(inner);
        self.log_stats();
    }

    fn rx_dropped(&self) -> u64 {
        self.rx_dropped.load(Ordering::Relaxed)
    }
}

fn dwc2_irq(_intid: u32, _ctx: usize) {
    if let Some(dev) = DWC2.get() {
        dev.handle_irq();
    }
}

fn dwc2_service(generation: usize) {
    let Some(dev) = DWC2.get() else { return };
    let flushing = {
        let mut inner = dev.inner.lock();
        if generation != inner.service_generation {
            return;
        }
        inner.service_timer = None;
        dev.service_flush(&mut inner);
        if inner.flush == FlushState::Idle {
            dev.service_acm_reset(&mut inner);
        }
        inner.flush != FlushState::Idle
    };
    if !flushing {
        // Give a newly pending IRQ a chance to dispatch before counting it as missed.
        let (pending, recover) = {
            let mut inner = dev.inner.lock();
            let pending = dev.regs.read32(GINTSTS) & dev.regs.read32(GINTMSK) != 0;
            let recover = pending && inner.irq_watch_pending;
            inner.irq_watch_pending = pending && !recover;
            if recover {
                inner.missed_irqs += 1;
            }
            (pending, recover)
        };
        if recover {
            dev.handle_irq();
        }
        if !pending || recover {
            dev.recover_endpoints(&mut dev.inner.lock());
        }
    }
    let mut inner = dev.inner.lock();
    let state = inner.flush;
    if inner.stats_dirty && time::now_ns() >= inner.next_stats_log {
        net::wake();
    }
    if state != FlushState::Failed && inner.service_timer.is_none() {
        let delay = if matches!(state, FlushState::Tx(_) | FlushState::Rx(_))
            || inner.irq_watch_pending
            || matches!(
                inner.acm_reset,
                AcmReset::Disable(_) | AcmReset::Flush(_, _)
            ) {
            1_000_000
        } else {
            100_000_000
        };
        dev.schedule_service(&mut inner, delay);
    }
}

pub fn init() {
    let fdt = dtb::get();
    let Some(node) = fdt
        .find_compatible("apple,t7000-dwc2")
        .next()
        .or_else(|| fdt.find_compatible("apple,dwc2").next())
    else {
        return;
    };
    let Some((pa, len)) = node.reg().next() else {
        return;
    };
    // Power the containing bus before the PHY and controller. Locate the parent
    // structurally so moving the USB complex does not change discovery.
    if let Some(bus) = fdt.nodes().find(|parent| {
        parent.children().any(|child| {
            child.depth() == node.depth()
                && child.name() == node.name()
                && child.reg().next() == Some((pa, len))
        })
    }) {
        if let Err(err) = super::pmgr::power_on(&bus) {
            warn!("apple-dwc2: bus power-on failed: {:?}", err);
            return;
        }
    }
    if let Some(phy) = node
        .prop_u32("phys")
        .and_then(|phandle| fdt.find_phandle(phandle))
        .or_else(|| {
            LEGACY_USB_PHYS
                .iter()
                .find(|(compat, _)| node.is_compatible(compat))
                .and_then(|(_, path)| fdt.find_path(path))
        })
    {
        if let Err(err) = super::pmgr::power_on(&phy) {
            warn!("apple-dwc2: PHY power-on failed: {:?}", err);
            return;
        }
    }
    if let Err(err) = super::pmgr::power_on(&node) {
        warn!("apple-dwc2: controller power-on failed: {:?}", err);
        return;
    }
    let Ok(regs) = mm::ioremap(pa as usize, (len as usize).max(0x10000)) else {
        warn!("apple-dwc2: ioremap {:#x} failed", pa);
        return;
    };

    let snpsid = regs.read32(GSNPSID);

    // 1. Soft-disconnect while resetting core and reconfiguring device mode & FIFOs.
    regs.write32(GINTMSK, 0);
    regs.write32(DAINTMSK, 0);
    let dctl = regs.read32(DCTL);
    regs.write32(DCTL, dctl | DCTL_SFTDISCON);
    let saved_gusbcfg = regs.read32(GUSBCFG);

    // Core Soft Reset so any prior iBoot/Orchard DMA or endpoint NAK state is cleanly cleared.
    let wait_ahb_1 = time::now_ns() + 10_000_000;
    while (regs.read32(GRSTCTL) & GRSTCTL_AHBIDLE) == 0 && time::now_ns() < wait_ahb_1 {
        core::hint::spin_loop();
    }
    regs.write32(GRSTCTL, GRSTCTL_CSFTRST);
    let wait_rst = time::now_ns() + 10_000_000;
    while (regs.read32(GRSTCTL) & GRSTCTL_CSFTRST) != 0 && time::now_ns() < wait_rst {
        core::hint::spin_loop();
    }
    let wait_ahb_2 = time::now_ns() + 10_000_000;
    while (regs.read32(GRSTCTL) & GRSTCTL_AHBIDLE) == 0 && time::now_ns() < wait_ahb_2 {
        core::hint::spin_loop();
    }

    // 2. Restore PHY interface bits, Force Device Mode, wait 25 ms per DWC2 databook, and set PIO mode.
    let gusbcfg = (saved_gusbcfg & !GUSBCFG_FHMOD) | GUSBCFG_FDMOD;
    regs.write32(GUSBCFG, gusbcfg);
    let wait_fd = time::now_ns() + 25_000_000;
    while time::now_ns() < wait_fd {
        core::hint::spin_loop();
    }
    // Assert FIFO-empty IRQs only when empty, so a small FIFO never interrupts with less
    // than one MPS of space and repeatedly fails to make progress in the IRQ handler.
    let gahbcfg =
        (regs.read32(GAHBCFG) & !GAHBCFG_DMAEN) | GAHBCFG_GLBLINTRMSK | GAHBCFG_TXEMPTY_LEVEL;
    regs.write32(GAHBCFG, gahbcfg);

    // 3. Configure High-Speed device mode, clear global NAKs while staying soft-disconnected, and size FIFOs.
    let dcfg = (regs.read32(DCFG) & !0x7ff) | (1 << 2); // High Speed (0), NZSTSOUTHSHK
    regs.write32(DCFG, dcfg);
    regs.write32(
        DCTL,
        (regs.read32(DCTL) & !0x7ff) | DCTL_SFTDISCON | DCTL_CGOUTNAK | DCTL_CGNPINNAK,
    );
    let hwcfg3 = regs.read32(GHWCFG3);
    let dfifo = hwcfg3 >> 16;
    let acm = crate::bootargs::value("usbacm") != Some("off");
    let Some(fifo) = FifoLayout::new(
        hwcfg3,
        node.prop_u32("g-rx-fifo-size"),
        node.prop_u32("g-np-tx-fifo-size"),
        node.prop("g-tx-fifo-size").unwrap_or(&[]),
        acm,
    ) else {
        warn!(
            "apple-dwc2: invalid FIFO layout (hardware depth {} words); staying disconnected",
            dfifo
        );
        return;
    };
    regs.write32(GRXFSIZ, fifo.rx);
    regs.write32(GNPTXFSIZ, (fifo.ep0 << 16) | fifo.rx);
    regs.write32(DIEPTXF1, (fifo.ep1 << 16) | (fifo.rx + fifo.ep0));
    regs.write32(DIEPTXF2, (fifo.ep2 << 16) | (fifo.rx + fifo.ep0 + fifo.ep1));
    if acm {
        let start = fifo.rx + fifo.ep0 + fifo.ep1 + fifo.ep2;
        regs.write32(DIEPTXF3, (fifo.ep3 << 16) | start);
        regs.write32(DIEPTXF4, (fifo.ep4 << 16) | (start + fifo.ep3));
    }
    let serial = node
        .prop_str("serial-number")
        .or_else(|| fdt.root().and_then(|root| root.prop_str("serial-number")));
    let mac = derive_mac(node.prop("local-mac-address"), serial);

    let dev = crate::drivers::virtio::leak(AppleDwc2Net {
        regs,
        mac,
        ep1_fifo_words: fifo.ep1,
        acm,
        acm_dropped: AtomicU64::new(0),
        link_up: AtomicBool::new(false),
        rx_dropped: AtomicU64::new(0),
        inner: SpinLock::new(Dwc2Inner {
            bulk_mps: 512,
            configured: false,
            alt_setting: 0,
            setup_buf: [0u8; 8],
            setup_valid: false,
            ep0_tx: Vec::new(),
            ep0_tx_off: 0,
            ep0_tx_busy: false,
            ep1_tx_busy: false,
            ep1_need_zlp: false,
            ep1_tx: Vec::new(),
            ep1_tx_off: 0,
            acm_tx: AcmTx::new(),
            acm_ready: false,
            acm_reset: AcmReset::Idle,
            acm_in_flight: None,
            acm_zlp: false,
            acm_suspended: false,
            acm_notify_pending: false,
            acm_notify_busy: false,
            line_coding: [0x00, 0xc2, 0x01, 0x00, 0, 0, 8], // 115200, 8N1.
            control_line_state: 0,
            ep0_line_pending: false,
            ep0_line_data: None,
            rx: RxFrame {
                bytes: Vec::with_capacity(MAX_FRAME),
                dropping: false,
            },
            rx_queue: VecDeque::with_capacity(RX_RING_CAP),
            tx_buf: vec![0u8; MAX_FRAME],
            tx_queued: VecDeque::with_capacity(RX_RING_CAP),
            flush: FlushState::Idle,
            stats: [EndpointStats::default(); EP_COUNT],
            spurious_irqs: 0,
            missed_irqs: 0,
            next_stats_log: 0,
            stats_dirty: true,
            service_timer: None,
            service_generation: 0,
            irq_watch_pending: false,
        }),
    });
    let _ = DWC2.set(dev);

    regs.write32(GINTSTS, 0xffff_ffff);
    let Some(spec) = node.interrupts().next() else {
        warn!("apple-dwc2: missing interrupt; staying disconnected");
        return;
    };
    if irq::register_spec(spec, dwc2_irq, 0).is_err() {
        warn!("apple-dwc2: interrupt registration failed; staying disconnected");
        return;
    }
    if acm {
        crate::fs::console::register_input();
    }
    // 4. Flush asynchronously, then reconnect only after both flush commands complete.
    dev.start_flush(&mut dev.inner.lock());

    net::register(dev);
    info!(
        "apple-dwc2: CDC-ECM Ethernet gadget active at {:#x} (SNPSID {:#010x}, dfifo={}, usb0 05ac:4145)",
        pa, snpsid, dfifo
    );
    info!(
        "apple-dwc2: FIFO words rx={} ep0={} ep1={} ep2={} ep3={} ep4={}, ACM={}, MAC={:02x?}",
        fifo.rx, fifo.ep0, fifo.ep1, fifo.ep2, fifo.ep3, fifo.ep4, acm, mac
    );
}

#[cfg(feature = "selftest")]
crate::ktest!(
    fn dwc2_composite_descriptors_and_ecm_fallback() {
        for acm in [false, true] {
            let dev = device_desc(acm);
            assert_eq!(dev[0] as usize, dev.len());
            assert_eq!(&dev[4..7], if acm { &[0xef, 2, 1] } else { &[2, 0, 0] });
            for mps in [64, 512] {
                let cfg = config_desc(mps, acm);
                assert_eq!(cfg.len(), if acm { 154 } else { 80 });
                assert_eq!(u16::from_le_bytes([cfg[2], cfg[3]]) as usize, cfg.len());
                assert_eq!(cfg[4], if acm { 4 } else { 2 });
                let mut interfaces = 0u8;
                let mut endpoints = [false; 256];
                let mut seen_alts = [[false; 2]; 4];
                let mut iad = 0;
                let mut bulk = 0;
                let mut off = 9;
                let mut remaining_eps = 0;
                let mut interface = 0;
                while off < cfg.len() {
                    let len = cfg[off] as usize;
                    assert!(len >= 2 && off + len <= cfg.len());
                    let d = &cfg[off..off + len];
                    match d[1] {
                        11 => {
                            assert_eq!(remaining_eps, 0);
                            assert_eq!(len, 8);
                            assert_eq!(&d[2..4], &[iad * 2, 2]);
                            assert_eq!(&d[4..7], if iad == 0 { &[2, 6, 0] } else { &[2, 2, 1] });
                            iad += 1;
                        }
                        4 => {
                            assert_eq!(remaining_eps, 0);
                            assert_eq!(len, 9);
                            assert!(d[2] < cfg[4] && d[3] <= 1);
                            assert!(!seen_alts[d[2] as usize][d[3] as usize]);
                            seen_alts[d[2] as usize][d[3] as usize] = true;
                            interfaces |= 1 << d[2];
                            interface = d[2];
                            remaining_eps = d[4];
                        }
                        5 => {
                            assert_eq!(len, 7);
                            assert!(remaining_eps > 0);
                            remaining_eps -= 1;
                            assert!(!endpoints[d[2] as usize]);
                            endpoints[d[2] as usize] = true;
                            let addr = u16::from(d[2]);
                            assert!(matches!(
                                (interface, addr),
                                (0, ADDR_ECM_NOTIFY)
                                    | (1, ADDR_ECM_IN | ADDR_ECM_OUT)
                                    | (2, ADDR_ACM_NOTIFY)
                                    | (3, ADDR_ACM_IN | ADDR_ACM_OUT)
                            ));
                            assert!(
                                matches!(addr, ADDR_ECM_IN | ADDR_ECM_OUT | ADDR_ECM_NOTIFY)
                                    || acm
                                        && matches!(
                                            addr,
                                            ADDR_ACM_IN | ADDR_ACM_OUT | ADDR_ACM_NOTIFY
                                        )
                            );
                            // The A8 core has no OUT on EP1/EP3 and no IN on EP2/EP4.
                            assert!(hw_endpoint_exists(addr), "ep {:#x} missing in hw", addr);
                            assert!(!matches!(addr, 0x01 | 0x03 | 0x82 | 0x84));
                            if d[3] == 2 {
                                assert_eq!(u16::from_le_bytes([d[4], d[5]]), mps);
                                bulk += 1;
                            }
                        }
                        0x24 if d[2] == 6 => {
                            assert_eq!(
                                &d[3..],
                                if interfaces & 4 == 0 {
                                    &[0, 1]
                                } else {
                                    &[2, 3]
                                }
                            );
                        }
                        _ => {}
                    }
                    off += len;
                }
                assert_eq!(off, cfg.len());
                assert_eq!(remaining_eps, 0);
                assert_eq!(interfaces, (1 << cfg[4]) - 1);
                assert_eq!(iad, if acm { 2 } else { 0 });
                assert_eq!(bulk, if acm { 4 } else { 2 });
                assert!(seen_alts[1][0] && seen_alts[1][1]);
                for present in seen_alts.iter().take(cfg[4] as usize) {
                    assert!(present[0]);
                }
                if !acm {
                    assert_eq!(cfg, build_config_desc(mps));
                }
            }
        }
    }
);

#[cfg(feature = "selftest")]
crate::ktest!(
    fn dwc2_acm_fifo_ring_and_class_requests() {
        for total in [624, 768, 1024, 2048] {
            let fifo = FifoLayout::new(total << 16, None, None, &[], true).unwrap();
            assert!(fifo.rx + fifo.ep0 + fifo.ep1 + fifo.ep2 + fifo.ep3 + fifo.ep4 <= total);
            assert!(fifo.ep1 >= 128 && fifo.ep3 >= 128 && fifo.ep4 >= 16);
        }
        assert!(FifoLayout::new(623 << 16, None, None, &[], true).is_none());
        let mut ring = AcmTx::new();
        assert_eq!(ring.push(&[1; ACM_RING + 1]), ACM_RING);
        assert_eq!(ring.push(&[2]), 0);
        ring.consume(1500);
        assert_eq!(ring.push(&[2; 1501]), 1500);
        for i in 0..ACM_RING {
            assert_eq!(
                ring.bytes[(ring.head + i) % ACM_RING],
                if i < ACM_RING - 1500 { 1 } else { 2 }
            );
        }
        ring.consume(ACM_RING);
        assert_eq!(ring.len, 0);
        let requests = [
            [0x21, 0x20, 0, 0, 2, 0, 7, 0],
            [0xa1, 0x21, 0, 0, 2, 0, 7, 0],
            [0x21, 0x22, 3, 0, 2, 0, 0, 0],
        ];
        for s in requests {
            assert!(valid_setup(s, true, true));
            assert!(!valid_setup(s, true, false));
            assert!(!valid_setup(s, false, true));
            let mut wrong = s;
            wrong[0] ^= 0x80;
            assert!(!valid_setup(wrong, true, true));
            wrong = s;
            wrong[4] = 0;
            assert!(!valid_setup(wrong, true, true));
            wrong = s;
            wrong[6] += 1;
            assert!(!valid_setup(wrong, true, true));
        }
        assert!(valid_setup([0x81, 10, 0, 0, 3, 0, 1, 0], true, true));
        assert!(!valid_setup([0x01, 11, 1, 0, 3, 0, 0, 0], true, true));
        assert!(!valid_setup([0x21, 0x22, 4, 0, 2, 0, 0, 0], true, true));
    }
);

#[cfg(feature = "selftest")]
crate::ktest!(
    fn dwc2_endpoints_respect_fixed_hardware_directions() {
        // Hardware table measured on the A8 (DAINTMSK readback 0x01f501eb).
        for (ep, dirs) in [(1u16, "in"), (2, "out"), (3, "in"), (4, "out")] {
            assert_eq!(hw_endpoint_exists(0x80 | ep), dirs == "in");
            assert_eq!(hw_endpoint_exists(ep), dirs == "out");
        }
        for ep in [0u16, 5, 6, 7, 8] {
            assert!(hw_endpoint_exists(0x80 | ep) && hw_endpoint_exists(ep));
        }
        assert!(!hw_endpoint_exists(0x89));
        // Old, nonexistent endpoints are rejected by SETUP validation.
        for index in [0x01u8, 0x03, 0x82, 0x84] {
            for acm in [false, true] {
                assert!(!valid_setup([0x02, 1, 0, 0, index, 0, 0, 0], true, acm));
            }
        }
        assert!(valid_setup([0x02, 1, 0, 0, 0x02, 0, 0, 0], true, false));
        assert!(valid_setup([0x02, 1, 0, 0, 0x83, 0, 0, 0], true, false));
        assert!(!valid_setup([0x02, 1, 0, 0, 0x85, 0, 0, 0], true, false));
        for index in [0x05u8, 0x85, 0x86] {
            assert!(valid_setup([0x02, 1, 0, 0, index, 0, 0, 0], true, true));
        }
        // TX FIFO indices are distinct from endpoint numbers where they diverge.
        assert_eq!(
            [FIFO_ECM_IN, FIFO_ECM_NOTIFY, FIFO_ACM_DATA, FIFO_ACM_NOTIFY],
            [1, 2, 3, 4]
        );
        assert!(EP_ACM_NOTIFY < EP_COUNT);
    }
);

#[cfg(feature = "selftest")]
crate::ktest!(
    fn dwc2_acm_reconfiguration_retires_packets_before_fifo_reuse() {
        let disable = AcmReset::Disable(10_000_000);
        assert_eq!(disable.advance(false, false, 1), disable);
        assert_eq!(disable.advance(true, true, 1), disable);
        assert_eq!(disable.advance(false, false, 10_000_000), AcmReset::Failed);
        let ep3 = disable.advance(true, false, 1_000_000);
        assert_eq!(ep3, AcmReset::Flush(3, 6_000_000));
        assert_eq!(ep3.advance(true, true, 2_000_000), ep3);
        assert_eq!(ep3.advance(true, true, 6_000_000), AcmReset::Failed);
        let ep4 = ep3.advance(true, false, 2_000_000);
        assert_eq!(ep4, AcmReset::Flush(4, 7_000_000));
        assert_eq!(ep4.advance(true, true, 7_000_000), AcmReset::Failed);
        assert_eq!(ep4.advance(true, false, 3_000_000), AcmReset::Idle);
    }
);

#[cfg(feature = "selftest")]
crate::ktest!(
    fn dwc2_descriptors_are_self_consistent() {
        assert_eq!(DEV_DESC[0] as usize, DEV_DESC.len());
        assert_eq!(DEV_DESC[1], 0x01);
        assert_eq!(u16::from_le_bytes([DEV_DESC[8], DEV_DESC[9]]), 0x05ac);
        assert_eq!(u16::from_le_bytes([DEV_DESC[10], DEV_DESC[11]]), 0x4145);
        assert_eq!(DEV_QUAL_DESC[0] as usize, DEV_QUAL_DESC.len());
        assert_eq!(DEV_QUAL_DESC[1], 0x06);

        // wTotalLength matches the array, and the descriptors chain exactly to its end.
        let cfg = build_config_desc(512);
        assert_eq!(u16::from_le_bytes([cfg[2], cfg[3]]) as usize, cfg.len());
        let mut off = 0;
        let mut count = 0;
        while off < cfg.len() {
            let len = cfg[off] as usize;
            assert!(len >= 2 && off + len <= cfg.len());
            off += len;
            count += 1;
        }
        assert_eq!(off, cfg.len());
        // config, ECM iface, 3 functional, notify EP, 2 data alts, bulk IN, bulk OUT.
        assert_eq!(count, 10);
        // Bus-powered (0x80) requesting 500 mA (bMaxPower = 250 * 2 mA) in both ECM and ECM+ACM.
        for acm in [false, true] {
            let full = config_desc(512, acm);
            assert_eq!(full[7], 0x80);
            assert_eq!(full[8], 250);
        }
    }
);

#[cfg(feature = "selftest")]
crate::ktest!(
    fn dwc2_config_honors_bulk_mps() {
        for mps in [64u16, 512] {
            let cfg = build_config_desc(mps);
            let mut found = 0;
            let mut off = 0;
            while off < cfg.len() {
                let len = cfg[off] as usize;
                // Endpoint descriptors of type bulk (bmAttributes = 2).
                if cfg[off + 1] == 0x05 && cfg[off + 3] == 0x02 {
                    assert_eq!(u16::from_le_bytes([cfg[off + 4], cfg[off + 5]]), mps);
                    found += 1;
                }
                off += len;
            }
            assert_eq!(found, 2);
        }
    }
);

#[cfg(feature = "selftest")]
crate::ktest!(
    fn dwc2_string_descriptors_are_utf16le() {
        let langid = build_string_desc(0).unwrap();
        assert_eq!(langid, [4, 0x03, 0x09, 0x04]);
        // Index 3 (serial) reads the device tree, so it is not exercised here.
        for (idx, expect) in [
            (1u8, "vibeOS"),
            (2, "vibeOS iPhone 6 Ethernet"),
            (4, "026E36310002"),
        ] {
            let d = build_string_desc(idx).unwrap();
            assert_eq!(d[0] as usize, d.len());
            assert_eq!(d[1], 0x03);
            assert_eq!(d.len(), 2 + expect.len() * 2);
            for (i, c) in expect.bytes().enumerate() {
                assert_eq!(d[2 + i * 2], c);
                assert_eq!(d[3 + i * 2], 0);
            }
        }
        // iMACAddress (index 4) is 12 hex digits, as CDC-ECM requires.
        let mac = build_string_desc(4).unwrap();
        assert_eq!((mac.len() - 2) / 2, 12);
        assert!(
            mac[2..]
                .chunks(2)
                .all(|c| c[0].is_ascii_hexdigit() && c[1] == 0)
        );
        // The config's iMACAddress field points at that string.
        assert_eq!(build_config_desc(512)[9 + 9 + 5 + 5 + 3], 4);
        assert!(build_string_desc(5).is_none());
    }
);

#[cfg(feature = "selftest")]
crate::ktest!(
    fn dwc2_fifo_layout_and_streaming_tx() {
        for total in [480, 512, 768, 1024, 2048, 65535] {
            let fifo = FifoLayout::new(total << 16, None, None, &[], false).unwrap();
            assert!(fifo.rx + fifo.ep0 + fifo.ep1 + fifo.ep2 <= total);
            for mps in [64, 512] {
                for len in [60, 64, 512, 1514, 1536] {
                    let mut left = len;
                    let mut packets = 0;
                    // The old driver could never start 1536-byte TX with these small FIFOs.
                    for _ in 0..MAX_FRAME / 64 + 1 {
                        if left == 0 {
                            break;
                        }
                        let n = tx_fifo_chunk(left, mps, fifo.ep1, fifo.ep1);
                        assert!(n > 0 && n.div_ceil(4) <= fifo.ep1 as usize);
                        assert!(n == left || n.is_multiple_of(mps));
                        packets += n.div_ceil(mps);
                        left -= n;
                    }
                    assert_eq!(left, 0);
                    assert_eq!(packets, len.div_ceil(mps));
                }
            }
        }
        assert_eq!(tx_fifo_chunk(1514, 512, 160, 0), 0);
        assert_eq!(tx_fifo_chunk(1514, 512, 160, 127), 0);
        assert_eq!(tx_fifo_chunk(1514, 512, 160, 128), 512);
        assert_eq!(tx_fifo_chunk(490, 512, 160, 123), 490);
        assert!(FifoLayout::new(0, None, None, &[], false).is_none());
        assert!(FifoLayout::new(479 << 16, None, None, &[], false).is_none());
        assert!(FifoLayout::new(512 << 16, Some(u32::MAX), None, &[], false).is_none());
        assert!(FifoLayout::new(512 << 16, None, None, &[0, 0, 1, 160], false).is_none());
        assert!(FifoLayout::new(512 << 16, None, None, &[0, 0, 0, 127], false).is_none());
        let fifo = FifoLayout::new(
            512 << 16,
            Some(256),
            Some(32),
            &[0, 0, 0, 128, 0, 0, 0, 16],
            false,
        )
        .unwrap();
        assert_eq!((fifo.rx, fifo.ep0, fifo.ep1, fifo.ep2), (256, 32, 128, 16));
    }
);

#[cfg(feature = "selftest")]
crate::ktest!(
    fn dwc2_rx_overflow_discards_through_boundary() {
        let mut rx = RxFrame::default();
        let mut stats = EndpointStats::default();
        let mut packet = |count| {
            if rx.accept(count, 512, &mut stats) {
                rx.bytes.resize(rx.bytes.len() + count, 0x5a);
            }
            rx.finish_packet(count, 512)
        };
        for _ in 0..5 {
            assert!(packet(512).is_none());
        }
        // A valid-looking tail must not become an Ethernet frame.
        assert!(packet(60).is_none());
        assert_eq!(packet(60).unwrap().len(), 60);
        assert_eq!(stats.overflows, 1);
        assert_eq!(stats.errors, 1);
        assert_eq!(stats.rx_packets, 7);
        rx.drop_partial();
        assert!(!rx.accept(512, 512, &mut stats));
        assert!(rx.finish_packet(512, 512).is_none());
        assert!(!rx.accept(0, 512, &mut stats));
        assert!(rx.finish_packet(0, 512).is_none());
        assert!(rx.accept(60, 512, &mut stats));
        // Overflow on the short packet itself resynchronizes immediately after dropping it.
        rx.bytes.resize(MAX_FRAME, 0);
        assert!(!rx.accept(60, 512, &mut stats));
        assert!(rx.finish_packet(60, 512).is_none());
        assert!(rx.accept(60, 512, &mut stats));
    }
);

#[cfg(feature = "selftest")]
crate::ktest!(
    fn dwc2_rearm_preserves_live_and_halted_endpoints() {
        assert!(needs_rearm(EPCTL_USBACTEP | EPCTL_SNAK));
        assert!(needs_rearm(0));
        assert!(!needs_rearm(EPCTL_EPENA | EPCTL_USBACTEP));
        assert!(!needs_rearm(EPCTL_STALL));
        assert!(!needs_rearm(EPCTL_STALL | EPCTL_EPENA));
        assert_eq!(in_recovery(EPCTL_EPENA, true, 0, true), InRecovery::None);
        assert_eq!(in_recovery(EPCTL_STALL, true, 0, true), InRecovery::None);
        assert_eq!(in_recovery(0, false, 0, true), InRecovery::None);
        assert_eq!(in_recovery(0, true, 0, true), InRecovery::Complete);
        assert_eq!(in_recovery(0, true, 64, true), InRecovery::Rearm);
        // A spurious completion cannot discard bytes that have not reached the FIFO.
        assert_eq!(in_recovery(0, true, 0, false), InRecovery::Rearm);
    }
);

#[cfg(feature = "selftest")]
crate::ktest!(
    fn dwc2_setup_checks_direction_length_and_recipient() {
        let requests = [
            [0x00, 5, 42, 0, 0, 0, 0, 0],
            [0x80, 6, 0, 1, 0, 0, 18, 0],
            [0x80, 8, 0, 0, 0, 0, 1, 0],
            [0x00, 9, 1, 0, 0, 0, 0, 0],
            [0x81, 10, 0, 0, 1, 0, 1, 0],
            [0x01, 11, 1, 0, 1, 0, 0, 0],
            [0x02, 1, 0, 0, 0x81, 0, 0, 0],
            [0x80, 0, 0, 0, 0, 0, 2, 0],
            [0x81, 0, 0, 0, 1, 0, 2, 0],
            [0x82, 0, 0, 0, 0x81, 0, 2, 0],
            [0x21, 0x43, 15, 0, 0, 0, 0, 0],
        ];
        for s in requests {
            assert!(valid_setup(s, true, false));
            let mut wrong_direction = s;
            wrong_direction[0] ^= 0x80;
            assert!(!valid_setup(wrong_direction, true, false));
            let mut wrong_length = s;
            wrong_length[6] = if s[1] == 6 { 0 } else { s[6] + 1 };
            assert!(!valid_setup(wrong_length, true, false));
            let mut wrong_index = s;
            wrong_index[5] = 0xff;
            assert!(!valid_setup(wrong_index, true, false));
        }
        assert!(!valid_setup([0x21, 0x44, 0, 0, 0, 0, 0, 0], true, false));
        assert!(!valid_setup([0x00, 5, 128, 0, 0, 0, 0, 0], true, false));
        assert!(!valid_setup([0x01, 11, 1, 0, 1, 0, 0, 0], false, false));
        assert!(valid_setup([0x80, 6, 0, 2, 0, 0, 9, 0], false, false));
    }
);

#[cfg(feature = "selftest")]
crate::ktest!(
    fn dwc2_mac_is_stable_local_and_shared_with_descriptor() {
        assert_eq!(derive_mac(None, None), FALLBACK_MAC);
        assert_eq!(derive_mac(None, Some("")), FALLBACK_MAC);
        assert_eq!(
            derive_mac(Some(&[0; 6]), Some("board-one")),
            derive_mac(None, Some("board-one"))
        );
        assert_eq!(derive_mac(Some(&[1; 6]), None), FALLBACK_MAC);
        assert_eq!(
            derive_mac(Some(&[0, 1, 2, 3, 4, 5]), Some("ignored")),
            [2, 1, 2, 3, 4, 5]
        );
        let first = derive_mac(None, Some("board-one"));
        assert_eq!(first, derive_mac(None, Some("board-one")));
        assert_ne!(first, derive_mac(None, Some("board-two")));
        assert_eq!(first[0] & 3, 2);
        let peer = peer_mac(first);
        assert_ne!(first, peer);
        let d = mac_string_desc(peer);
        assert_eq!(d.len(), 26);
        for (i, b) in peer.iter().enumerate() {
            assert_eq!(d[2 + i * 4], b"0123456789ABCDEF"[(b >> 4) as usize]);
            assert_eq!(d[4 + i * 4], b"0123456789ABCDEF"[(b & 15) as usize]);
        }
    }
);

#[cfg(feature = "selftest")]
crate::ktest!(
    fn dwc2_flush_is_ordered_bounded_and_endpoint_stats_are_separate() {
        let tx = FlushState::Tx(5_000_000);
        assert_eq!(tx.advance(GRSTCTL_TXFFLSH, 1_000_000), tx);
        assert_eq!(tx.advance(GRSTCTL_TXFFLSH, 5_000_000), FlushState::Failed);
        let rx = tx.advance(0, 1_000_000);
        assert_eq!(rx, FlushState::Rx(6_000_000));
        assert_eq!(rx.advance(GRSTCTL_RXFFLSH, 2_000_000), rx);
        assert_eq!(rx.advance(GRSTCTL_RXFFLSH, 6_000_000), FlushState::Failed);
        assert_eq!(rx.advance(0, 2_000_000), FlushState::Idle);
        let mut stats = [EndpointStats::default(); 3];
        let mut rx = RxFrame::default();
        assert!(!rx.accept(513, 512, &mut stats[1]));
        assert_eq!(stats[1].rx_packets, 1);
        assert_eq!(stats[1].overflows, 1);
        assert_eq!(stats[1].errors, 1);
        assert_eq!(stats[0].rx_packets + stats[2].rx_packets, 0);
        assert_eq!(stats[0].errors + stats[2].errors, 0);
    }
);
