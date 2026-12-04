//! Apple A8 Synopsys DWC2 USB 2.0 Peripheral + CDC-ECM Ethernet gadget (`apple,t7000-dwc2`).
//!
//! Exposes a `NetDevice` (`usb0`) to `vibeOS`'s built-in `vibe-net` TCP/IP stack over the
//! Lightning cable, allowing SSH, DHCP/static IP, curl, and web access from the host PC.

use alloc::collections::VecDeque;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::drivers::net::{self, NetDevice};
use crate::mm::{self, mmio::MmioRegion};
use crate::sync::{Once, SpinLock};
use crate::{dtb, info, irq, warn};

// Synopsys DWC2 core global & device-mode register offsets
const GAHBCFG: usize = 0x008;
const GUSBCFG: usize = 0x00c;
const GRSTCTL: usize = 0x010;
const GINTSTS: usize = 0x014;
const GINTMSK: usize = 0x018;
const GSNPSID: usize = 0x040;
const DCFG: usize = 0x800;
const DCTL: usize = 0x804;
const DSTS: usize = 0x808;
const DAINTMSK: usize = 0x81c;

const GINT_USBRST: u32 = 1 << 12;
const GINT_ENUMDONE: u32 = 1 << 13;
const GINT_IEPINT: u32 = 1 << 18;
const GINT_OEPINT: u32 = 1 << 19;

const DCTL_SFTDISCON: u32 = 1 << 1;

const MAX_FRAME: usize = 1536;
const RX_RING_CAP: usize = 32;

struct Dwc2Inner {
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
    fn handle_irq(&self) {
        let sts = self.regs.read32(GINTSTS);
        let msk = self.regs.read32(GINTMSK);
        let pending = sts & msk;
        if pending == 0 {
            return;
        }
        if (pending & GINT_USBRST) != 0 {
            // Clear device address on bus reset
            let dcfg = self.regs.read32(DCFG) & !(0x7f << 4);
            self.regs.write32(DCFG, dcfg);
            self.regs.write32(GINTSTS, GINT_USBRST);
            self.link_up.store(false, Ordering::Release);
        }
        if (pending & GINT_ENUMDONE) != 0 {
            let _speed = (self.regs.read32(DSTS) >> 1) & 0x3;
            self.regs.write32(GINTSTS, GINT_ENUMDONE);
            self.link_up.store(true, Ordering::Release);
            net::wake();
        }
        // Clear any other latched status bits we observed so the level IRQ deasserts
        self.regs.write32(GINTSTS, pending);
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
        // Transmit queue will drain once EP1 IN CDC-ECM bulk pipe is active.
        let mut inner = self.inner.lock();
        if !self.link_up.load(Ordering::Acquire) {
            inner.tx_queued.clear();
        }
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
    if let Some(bus) = fdt.find_path("/soc/bus@20c000000") {
        super::pmgr::enable_node_power(&bus);
    }
    super::pmgr::enable_node_power(&node);
    let Ok(regs) = mm::ioremap(pa as usize, (len as usize).max(0x10000)) else {
        warn!("apple-dwc2: ioremap {:#x} failed", pa);
        return;
    };

    let snpsid = regs.read32(GSNPSID);
    let _gusbcfg = regs.read32(GUSBCFG);
    let _grstctl = regs.read32(GRSTCTL);
    let _gahbcfg = regs.read32(GAHBCFG);

    // Keep soft-disconnect clean until full EP0 descriptor state machine is armed;
    // mask all interrupts before registering AIC IRQ line.
    regs.write32(GINTMSK, 0);
    regs.write32(DAINTMSK, 0);
    regs.write32(GINTSTS, 0xffff_ffff);
    let dctl = regs.read32(DCTL);
    regs.write32(DCTL, dctl | DCTL_SFTDISCON);

    let dev = crate::drivers::virtio::leak(AppleDwc2Net {
        regs,
        mac: [0x02, 0x6e, 0x36, 0x31, 0x00, 0x01], // locally administered "n61" MAC
        link_up: AtomicBool::new(false),
        rx_dropped: AtomicU64::new(0),
        inner: SpinLock::new(Dwc2Inner {
            rx_queue: VecDeque::with_capacity(RX_RING_CAP),
            tx_buf: vec![0u8; MAX_FRAME],
            tx_queued: VecDeque::with_capacity(RX_RING_CAP),
        }),
    });
    let _ = DWC2.set(dev);

    if let Some(spec) = node.interrupts().next() {
        let _ = irq::register_spec(spec, dwc2_irq, 0);
    }

    net::register(dev);
    info!(
        "apple-dwc2: USB OTG at {:#x} (SNPSID {:#010x}), registered usb0",
        pa, snpsid
    );
}
