//! Apple A8 Synopsys DWC2 USB 2.0 Peripheral + CDC-ECM Ethernet gadget (`apple,t7000-dwc2`).
//!
//! Full Slave/PIO device-mode implementation in pure Rust:
//! - EP0 control state machine (Device, Config, CDC-ECM Functional, String descriptors,
//!   `SET_ADDRESS`, `SET_CONFIGURATION`, `SET_INTERFACE`, `SET_ETHERNET_PACKET_FILTER`)
//! - EP1 IN (`0x81`) & EP1 OUT (`0x01`) Bulk Ethernet pipes bridged into `vibe-net`'s `usb0`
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

// Device-mode registers
const DCFG: usize = 0x800;
const DCTL: usize = 0x804;
const DSTS: usize = 0x808;
const DIEPMSK: usize = 0x810;
const DOEPMSK: usize = 0x814;
const DAINT: usize = 0x818;
const DAINTMSK: usize = 0x81c;

// Per-endpoint register helpers
const fn diepctl(ep: usize) -> usize { 0x900 + ep * 0x20 }
const fn diepint(ep: usize) -> usize { 0x908 + ep * 0x20 }
const fn dieptsiz(ep: usize) -> usize { 0x910 + ep * 0x20 }
const fn dtxfsts(ep: usize) -> usize { 0x918 + ep * 0x20 }
const fn doepctl(ep: usize) -> usize { 0xb00 + ep * 0x20 }
const fn doepint(ep: usize) -> usize { 0xb08 + ep * 0x20 }
const fn doeptsiz(ep: usize) -> usize { 0xb10 + ep * 0x20 }
const fn ep_fifo(ep: usize) -> usize { 0x1000 + ep * 0x1000 }

// Bit definitions
const GAHBCFG_GLBLINTRMSK: u32 = 1 << 0;
const GAHBCFG_DMAEN: u32 = 1 << 5;
const GUSBCFG_FDMOD: u32 = 1 << 30;
const GUSBCFG_FHMOD: u32 = 1 << 29;

const GRSTCTL_CSFTRST: u32 = 1 << 0;
const GRSTCTL_RXFFLSH: u32 = 1 << 4;
const GRSTCTL_TXFFLSH: u32 = 1 << 5;
const GRSTCTL_TXFNUM_ALL: u32 = 0x10 << 6;
const GRSTCTL_AHBIDLE: u32 = 1 << 31;

const GINT_RXFLVL: u32 = 1 << 4;
const GINT_USBRST: u32 = 1 << 12;
const GINT_ENUMDONE: u32 = 1 << 13;
const GINT_IEPINT: u32 = 1 << 18;
const GINT_OEPINT: u32 = 1 << 19;

const DCTL_SFTDISCON: u32 = 1 << 1;
const DCTL_CGNPINNAK: u32 = 1 << 8;
const DCTL_CGOUTNAK: u32 = 1 << 10;

const EPCTL_EPENA: u32 = 1 << 31;
const EPCTL_SETD0PID: u32 = 1 << 28;
const EPCTL_SNAK: u32 = 1 << 27;
const EPCTL_CNAK: u32 = 1 << 26;
const EPCTL_STALL: u32 = 1 << 21;
const EPCTL_USBACTEP: u32 = 1 << 15;

const EPINT_XFERCOMPL: u32 = 1 << 0;
const EPINT_SETUP: u32 = 1 << 3;

const PKTSTS_OUT_DATA: u32 = 2;
const PKTSTS_OUT_DONE: u32 = 3;
const PKTSTS_SETUP_DONE: u32 = 4;
const PKTSTS_SETUP_DATA: u32 = 6;

const MAX_FRAME: usize = 1536;
const RX_RING_CAP: usize = 32;

// ---------------------------------------------------------------------------------------------
// USB 2.0 CDC-ECM Descriptors

const DEV_DESC: [u8; 18] = [
    18,         // bLength
    0x01,       // bDescriptorType = DEVICE
    0x00, 0x02, // bcdUSB = 2.00
    0x02,       // bDeviceClass = CDC
    0x00,       // bDeviceSubClass
    0x00,       // bDeviceProtocol
    64,         // bMaxPacketSize0
    0xac, 0x05, // idVendor = 0x05ac (Apple)
    0x45, 0x41, // idProduct = 0x4145 (vibeOS Ethernet)
    0x00, 0x01, // bcdDevice = 1.00
    1,          // iManufacturer
    2,          // iProduct
    3,          // iSerialNumber
    1,          // bNumConfigurations
];

const DEV_QUAL_DESC: [u8; 10] = [
    10, 0x06, 0x00, 0x02, 0x02, 0x00, 0x00, 64, 1, 0,
];

fn build_config_desc(bulk_mps: u16) -> [u8; 80] {
    let mps_lo = (bulk_mps & 0xff) as u8;
    let mps_hi = (bulk_mps >> 8) as u8;
    [
        // Configuration Descriptor (9)
        9, 0x02, 80, 0, 2, 1, 0, 0xc0, 50,
        // Interface 0: CDC Control / ECM (9)
        9, 0x04, 0, 0, 1, 0x02, 0x06, 0x00, 0,
        // CDC Header Functional Descriptor (5)
        5, 0x24, 0x00, 0x10, 0x01,
        // CDC Union Functional Descriptor (5): control=0, data=1
        5, 0x24, 0x06, 0, 1,
        // CDC Ethernet Networking Functional Descriptor (13): iMAC=4, maxSeg=1514
        13, 0x24, 0x0f, 4, 0, 0, 0, 0, 0xea, 0x05, 0, 0, 0,
        // Endpoint 2 IN (Interrupt, 16B) (7)
        7, 0x05, 0x82, 0x03, 16, 0, 9,
        // Interface 1, Alt 0: CDC Data (idle, 0 endpoints) (9)
        9, 0x04, 1, 0, 0, 0x0a, 0x00, 0x00, 0,
        // Interface 1, Alt 1: CDC Data (active, 2 bulk endpoints) (9)
        9, 0x04, 1, 1, 2, 0x0a, 0x00, 0x00, 0,
        // Endpoint 1 IN (Bulk) (7)
        7, 0x05, 0x81, 0x02, mps_lo, mps_hi, 0,
        // Endpoint 1 OUT (Bulk) (7)
        7, 0x05, 0x01, 0x02, mps_lo, mps_hi, 0,
    ]
}

// Fallback for T7000 trees without a PHY reference.
const LEGACY_USB_PHYS: &[(&str, &str)] = &[(
    "apple,t7000-dwc2", "/soc/bus@20c000000/phy@20c000030",
)];

// Preserve the existing USB identity for this board.
const USB_SERIALS: &[(&str, &str)] = &[("apple,t7000-dwc2", "n61-vibeos-01")];

fn usb_serial() -> &'static str {
    let fdt = dtb::get();
    USB_SERIALS.iter()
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
        4 => "026E36310002", // Host-side MAC address for CDC-ECM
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
    ep0_tx: Vec<u8>,
    ep0_tx_off: usize,
    ep1_tx_busy: bool,
    ep1_need_zlp: bool,
    rx_accum: Vec<u8>,
    rx_queue: VecDeque<Vec<u8>>,
    tx_buf: Vec<u8>,
    tx_queued: VecDeque<Vec<u8>>,
}

pub struct AppleDwc2Net {
    regs: MmioRegion,
    mac: [u8; 6],
    link_up: AtomicBool,
    rx_dropped: AtomicU64,
    inner: SpinLock<Dwc2Inner>,
}

static DWC2: Once<&'static AppleDwc2Net> = Once::new();

impl AppleDwc2Net {
    fn flush_fifos(&self) {
        self.regs.write32(GRSTCTL, GRSTCTL_TXFFLSH | GRSTCTL_TXFNUM_ALL);
        let d1 = time::now_ns() + 5_000_000;
        while (self.regs.read32(GRSTCTL) & GRSTCTL_TXFFLSH) != 0 && time::now_ns() < d1 {
            core::hint::spin_loop();
        }
        self.regs.write32(GRSTCTL, GRSTCTL_RXFFLSH);
        let d2 = time::now_ns() + 5_000_000;
        while (self.regs.read32(GRSTCTL) & GRSTCTL_RXFFLSH) != 0 && time::now_ns() < d2 {
            core::hint::spin_loop();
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
        self.regs.write32(dieptsiz(0), 1 << 19);
        self.regs.write32(diepctl(0), EPCTL_EPENA | EPCTL_CNAK);
    }

    fn arm_ep1_out(&self, mps: u16) {
        self.regs.write32(doeptsiz(1), (1 << 19) | (mps as u32));
        let ctl = EPCTL_EPENA | EPCTL_CNAK | EPCTL_USBACTEP | (2 << 18) | (mps as u32);
        self.regs.write32(doepctl(1), ctl);
    }

    fn enable_data_eps(&self, inner: &mut Dwc2Inner) {
        let mps = inner.bulk_mps;
        // Ensure Global IN/OUT NAK bits are clear so bulk tokens are ACKed.
        let dctl = self.regs.read32(DCTL);
        self.regs
            .write32(DCTL, dctl | DCTL_CGOUTNAK | DCTL_CGNPINNAK);
        // Clear any latched EP1/EP2 interrupts before enabling.
        self.regs.write32(diepint(1), 0xffff_ffff);
        self.regs.write32(diepint(2), 0xffff_ffff);
        self.regs.write32(doepint(1), 0xffff_ffff);
        // EP1 IN: Bulk (type 2), TXFNUM = 1, active, DATA0
        self.regs.write32(
            diepctl(1),
            EPCTL_USBACTEP | EPCTL_SETD0PID | EPCTL_SNAK | (1 << 22) | (2 << 18) | (mps as u32),
        );
        // EP2 IN: Interrupt (type 3), TXFNUM = 2, active, DATA0, MPS=16
        self.regs.write32(
            diepctl(2),
            EPCTL_USBACTEP | EPCTL_SETD0PID | EPCTL_SNAK | (2 << 22) | (3 << 18) | 16,
        );
        // EP1 OUT: 2-step activation per DWC2 databook (activate + DATA0 first, then arm).
        self.regs.write32(
            doepctl(1),
            EPCTL_USBACTEP | EPCTL_SETD0PID | EPCTL_SNAK | (2 << 18) | (mps as u32),
        );
        self.arm_ep1_out(mps);
        // Enable EP0 + EP1 IN/OUT interrupts
        self.regs.write32(DAINTMSK, (1 << 0) | (1 << 1) | (1 << 16) | (1 << 17));
        inner.ep1_tx_busy = false;
        inner.ep1_need_zlp = false;
        inner.rx_accum.clear();
    }

    fn disable_data_eps(&self, inner: &mut Dwc2Inner) {
        for reg in [diepctl(1), diepctl(2), doepctl(1)] {
            let v = self.regs.read32(reg);
            self.regs.write32(reg, (v & !EPCTL_EPENA) | EPCTL_SNAK);
        }
        inner.ep1_tx_busy = false;
        inner.ep1_need_zlp = false;
        inner.rx_accum.clear();
    }

    fn pump_ep1_tx(&self, inner: &mut Dwc2Inner) {
        if inner.ep1_tx_busy || !self.link_up.load(Ordering::Acquire) {
            return;
        }
        let mps = inner.bulk_mps as usize;
        if inner.ep1_need_zlp {
            inner.ep1_need_zlp = false;
            inner.ep1_tx_busy = true;
            self.regs.write32(dieptsiz(1), 1 << 19);
            let ctl = EPCTL_EPENA
                | EPCTL_CNAK
                | EPCTL_USBACTEP
                | (1 << 22)
                | (2 << 18)
                | (mps as u32);
            self.regs.write32(diepctl(1), ctl);
            return;
        }
        let Some(frame) = inner.tx_queued.pop_front() else {
            return;
        };
        let len = frame.len();
        if len == 0 || len > MAX_FRAME {
            return;
        }
        // Check TX FIFO space (32-bit words) before writing.
        let words = len.div_ceil(4) as u32;
        if (self.regs.read32(dtxfsts(1)) & 0xffff) < words {
            inner.tx_queued.push_front(frame);
            return;
        }
        let pkts = len.div_ceil(mps).max(1) as u32;
        inner.ep1_tx_busy = true;
        inner.ep1_need_zlp = (len % mps) == 0;
        self.regs.write32(dieptsiz(1), (pkts << 19) | (len as u32));
        let ctl = EPCTL_EPENA
            | EPCTL_CNAK
            | EPCTL_USBACTEP
            | (1 << 22)
            | (2 << 18)
            | (mps as u32);
        self.regs.write32(diepctl(1), ctl);
        self.write_fifo(1, &frame);
    }

    fn handle_setup(&self, inner: &mut Dwc2Inner) -> bool {
        let s = inner.setup_buf;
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
                    0x01 => Some(DEV_DESC.to_vec()),
                    0x02 => Some(build_config_desc(inner.bulk_mps).to_vec()),
                    0x03 => build_string_desc(didx),
                    0x06 => Some(DEV_QUAL_DESC.to_vec()),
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
                wake_net = true;
                self.ep0_send_zlp(inner);
            }
            (0x00, 0x0a) => {
                // GET_INTERFACE
                inner.ep0_tx = vec![inner.alt_setting];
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
                        0x81 => {
                            let v = self.regs.read32(diepctl(1));
                            self.regs
                                .write32(diepctl(1), (v & !EPCTL_STALL) | EPCTL_SETD0PID);
                        }
                        0x01 => {
                            let v = self.regs.read32(doepctl(1));
                            self.regs
                                .write32(doepctl(1), (v & !EPCTL_STALL) | EPCTL_SETD0PID);
                            if self.link_up.load(Ordering::Acquire) {
                                self.arm_ep1_out(mps);
                            }
                        }
                        0x82 => {
                            let v = self.regs.read32(diepctl(2));
                            self.regs
                                .write32(diepctl(2), (v & !EPCTL_STALL) | EPCTL_SETD0PID);
                        }
                        _ => {}
                    }
                }
                self.ep0_send_zlp(inner);
            }
            (0x00, 0x00) => {
                // GET_STATUS
                inner.ep0_tx = vec![0, 0];
                inner.ep0_tx_off = 0;
                self.ep0_send_next(inner);
            }
            // CDC Class requests (e.g. SET_ETHERNET_PACKET_FILTER 0x43)
            (0x20, _) => {
                self.ep0_send_zlp(inner);
            }
            _ => {
                self.stall_ep0();
            }
        }
        wake_net
    }

    fn handle_irq(&self) {
        let sts = self.regs.read32(GINTSTS);
        let msk = self.regs.read32(GINTMSK);
        let pending = sts & msk;
        if pending == 0 {
            return;
        }
        let mut wake_net = false;

        {
            let mut inner = self.inner.lock();

            if (pending & GINT_USBRST) != 0 {
                let dcfg = self.regs.read32(DCFG) & !(0x7f << 4);
                self.regs.write32(DCFG, dcfg);
                self.flush_fifos();
                inner.configured = false;
                inner.alt_setting = 0;
                inner.ep0_tx.clear();
                inner.ep0_tx_off = 0;
                inner.ep1_tx_busy = false;
                inner.ep1_need_zlp = false;
                inner.rx_accum.clear();
                self.link_up.store(false, Ordering::Release);
                let dctl = self.regs.read32(DCTL);
                self.regs
                    .write32(DCTL, dctl | DCTL_CGOUTNAK | DCTL_CGNPINNAK);
                self.regs.write32(DAINTMSK, (1 << 0) | (1 << 16));
                self.regs.write32(DIEPMSK, EPINT_XFERCOMPL);
                self.regs.write32(DOEPMSK, EPINT_XFERCOMPL | EPINT_SETUP);
                self.arm_ep0_out();
                self.regs.write32(GINTSTS, GINT_USBRST);
                wake_net = true;
            }

            if (pending & GINT_ENUMDONE) != 0 {
                let spd = (self.regs.read32(DSTS) >> 1) & 0x3;
                inner.bulk_mps = if spd == 0 { 512 } else { 64 };
                self.arm_ep0_out();
                self.regs.write32(GINTSTS, GINT_ENUMDONE);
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
                        }
                        (1, PKTSTS_OUT_DATA) => {
                            if inner.rx_accum.len() + bcnt <= MAX_FRAME {
                                self.read_fifo(&mut inner.rx_accum, bcnt);
                            } else {
                                self.discard_fifo(bcnt);
                                inner.rx_accum.clear();
                                self.rx_dropped.fetch_add(1, Ordering::Relaxed);
                            }
                            if bcnt < inner.bulk_mps as usize {
                                if inner.rx_accum.len() >= 14 {
                                    if inner.rx_queue.len() < RX_RING_CAP {
                                        let frame = core::mem::take(&mut inner.rx_accum);
                                        inner.rx_queue.push_back(frame);
                                        wake_net = true;
                                    } else {
                                        inner.rx_accum.clear();
                                        self.rx_dropped.fetch_add(1, Ordering::Relaxed);
                                    }
                                } else {
                                    inner.rx_accum.clear();
                                }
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
            }

            // Re-read GINTSTS after draining RXFLVL so DOEPINT.XFERCOMPL is handled immediately.
            let oep_pending = ((pending | (self.regs.read32(GINTSTS) & msk)) & GINT_OEPINT) != 0;
            if oep_pending {
                let daint = self.regs.read32(DAINT) >> 16;
                if (daint & (1 << 0)) != 0 {
                    let o0 = self.regs.read32(doepint(0));
                    self.regs.write32(doepint(0), o0);
                    if (o0 & EPINT_SETUP) != 0 {
                        if self.handle_setup(&mut inner) {
                            wake_net = true;
                        }
                    } else if (o0 & EPINT_XFERCOMPL) != 0 {
                        self.arm_ep0_out();
                    }
                }
                if (daint & (1 << 1)) != 0 {
                    let o1 = self.regs.read32(doepint(1));
                    self.regs.write32(doepint(1), o1);
                    if (o1 & EPINT_XFERCOMPL) != 0 && self.link_up.load(Ordering::Acquire) {
                        self.arm_ep1_out(inner.bulk_mps);
                    }
                }
            }

            if (pending & GINT_IEPINT) != 0 {
                let daint = self.regs.read32(DAINT) & 0xffff;
                if (daint & (1 << 0)) != 0 {
                    let i0 = self.regs.read32(diepint(0));
                    self.regs.write32(diepint(0), i0);
                    if (i0 & EPINT_XFERCOMPL) != 0 {
                        if inner.ep0_tx_off < inner.ep0_tx.len() {
                            self.ep0_send_next(&mut inner);
                        } else {
                            self.arm_ep0_out();
                        }
                    }
                }
                if (daint & (1 << 1)) != 0 {
                    let i1 = self.regs.read32(diepint(1));
                    self.regs.write32(diepint(1), i1);
                    if (i1 & EPINT_XFERCOMPL) != 0 {
                        inner.ep1_tx_busy = false;
                        self.pump_ep1_tx(&mut inner);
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
        let n = len.min(inner.tx_buf.len());
        let frame = inner.tx_buf[..n].to_vec();
        inner.tx_queued.push_back(frame);
    }

    fn tx_flush(&self) {
        let mut inner = self.inner.lock();
        if !self.link_up.load(Ordering::Acquire) {
            inner.tx_queued.clear();
            return;
        }
        self.pump_ep1_tx(&mut inner);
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
            child.depth() == node.depth() && child.name() == node.name()
                && child.reg().next() == Some((pa, len))
        })
    }) {
        super::pmgr::enable_node_power(&bus);
    }
    if let Some(phy) = node.prop_u32("phys").and_then(|phandle| fdt.find_phandle(phandle))
        .or_else(|| LEGACY_USB_PHYS.iter().find(|(compat, _)| node.is_compatible(compat))
            .and_then(|(_, path)| fdt.find_path(path))) {
        super::pmgr::enable_node_power(&phy);
    }
    super::pmgr::enable_node_power(&node);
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
    let gahbcfg = (regs.read32(GAHBCFG) & !GAHBCFG_DMAEN) | GAHBCFG_GLBLINTRMSK;
    regs.write32(GAHBCFG, gahbcfg);

    // 3. Configure High-Speed device mode, clear global NAKs while staying soft-disconnected, and size FIFOs.
    let dcfg = (regs.read32(DCFG) & !0x7ff) | (1 << 2); // High Speed (0), NZSTSOUTHSHK
    regs.write32(DCFG, dcfg);
    regs.write32(
        DCTL,
        (regs.read32(DCTL) & !0x7ff) | DCTL_SFTDISCON | DCTL_CGOUTNAK | DCTL_CGNPINNAK,
    );
    let dfifo = ((regs.read32(GHWCFG3) >> 16) & 0xffff).max(512);
    if dfifo >= 1024 {
        regs.write32(GRXFSIZ, 512);                 // 0..512   (2048 B RX FIFO)
        regs.write32(GNPTXFSIZ, (64 << 16) | 512);  // 512..576 (256 B EP0 TX)
        regs.write32(DIEPTXF1, (416 << 16) | 576);  // 576..992 (1664 B EP1 Bulk TX >= 1536 B MTU)
        regs.write32(DIEPTXF2, (32 << 16) | 992);   // 992..1024 (128 B EP2 Int TX)
    } else {
        let ep1_tx = dfifo.saturating_sub(352).max(64);
        let ep2_start = 320 + ep1_tx;
        regs.write32(GRXFSIZ, 256);
        regs.write32(GNPTXFSIZ, (64 << 16) | 256);
        regs.write32(DIEPTXF1, (ep1_tx << 16) | 320);
        regs.write32(DIEPTXF2, (32 << 16) | ep2_start);
    }

    let dev = crate::drivers::virtio::leak(AppleDwc2Net {
        regs,
        mac: [0x02, 0x6e, 0x36, 0x31, 0x00, 0x01], // device-side "n61" MAC
        link_up: AtomicBool::new(false),
        rx_dropped: AtomicU64::new(0),
        inner: SpinLock::new(Dwc2Inner {
            bulk_mps: 512,
            configured: false,
            alt_setting: 0,
            setup_buf: [0u8; 8],
            ep0_tx: Vec::new(),
            ep0_tx_off: 0,
            ep1_tx_busy: false,
            ep1_need_zlp: false,
            rx_accum: Vec::with_capacity(MAX_FRAME),
            rx_queue: VecDeque::with_capacity(RX_RING_CAP),
            tx_buf: vec![0u8; MAX_FRAME],
            tx_queued: VecDeque::with_capacity(RX_RING_CAP),
        }),
    });
    let _ = DWC2.set(dev);

    dev.flush_fifos();
    regs.write32(GINTSTS, 0xffff_ffff);
    regs.write32(
        GINTMSK,
        GINT_USBRST | GINT_ENUMDONE | GINT_RXFLVL | GINT_IEPINT | GINT_OEPINT,
    );

    if let Some(spec) = node.interrupts().next() {
        let _ = irq::register_spec(spec, dwc2_irq, 0);
    }

    // 4. Reconnect pull-up so host PC enumerates CDC-ECM Ethernet (`05ac:4145`).
    regs.write32(DCTL, regs.read32(DCTL) & !DCTL_SFTDISCON);

    net::register(dev);
    info!(
        "apple-dwc2: CDC-ECM Ethernet gadget active at {:#x} (SNPSID {:#010x}, dfifo={}, usb0 05ac:4145)",
        pa, snpsid, dfifo
    );
}

#[cfg(feature = "selftest")]
crate::ktest!(fn dwc2_descriptors_are_self_consistent() {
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
});

#[cfg(feature = "selftest")]
crate::ktest!(fn dwc2_config_honors_bulk_mps() {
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
});

#[cfg(feature = "selftest")]
crate::ktest!(fn dwc2_string_descriptors_are_utf16le() {
    let langid = build_string_desc(0).unwrap();
    assert_eq!(langid, [4, 0x03, 0x09, 0x04]);
    // Index 3 (serial) reads the device tree, so it is not exercised here.
    for (idx, expect) in [(1u8, "vibeOS"), (2, "vibeOS iPhone 6 Ethernet"), (4, "026E36310002")] {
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
    assert!(mac[2..].chunks(2).all(|c| c[0].is_ascii_hexdigit() && c[1] == 0));
    // The config's iMACAddress field points at that string.
    assert_eq!(build_config_desc(512)[9 + 9 + 5 + 5 + 3], 4);
    assert!(build_string_desc(5).is_none());
});
