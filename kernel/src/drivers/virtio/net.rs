//! virtio-net: one receive and one transmit queue, no offloads.
//!
//! Negotiated: `MAC`, `STATUS` (link state, config-change interrupt) and `EVENT_IDX`. No
//! checksum/segmentation offloads and no mergeable receive buffers: every buffer holds a
//! whole frame (12-byte header + up to 1514 bytes), which is all an MTU-1500 link needs.
//!
//! * Receive: [`RX_SLOTS`] 2 KiB buffers stay posted. The interrupt only wakes the network
//!   thread; [`NetDevice::receive`] (thread context) hands frames to the stack straight out
//!   of the DMA buffers and re-posts them, then re-arms the interrupt (draining again if the
//!   device raced us), so a burst costs one interrupt. When every buffer is in use QEMU holds
//!   frames back (and drops what its own queue cannot take): overflow is the device's drop.
//! * Transmit: [`TX_SLOTS`] 2 KiB buffers. Completions are reclaimed lazily when a buffer is
//!   needed; the transmit interrupt is enabled only while the ring is full, to wake the
//!   network thread once room is back. Frames are built in place (zero copy from the stack's
//!   point of view) and one doorbell covers a batch.

use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::drivers::net::{self, NetDevice};
use crate::info;
use crate::sync::SpinLock;

use super::dma::DmaBuf;
use super::mmio::{INT_CONFIG_CHANGE, feature};
use super::{
    Buf, Driver, Transport, VirtioError, Virtqueue, device_id, irq_ctx, leak, register_irq,
};

pub const DRIVER: Driver = Driver {
    device_id: device_id::NET,
    name: "virtio-net",
    probe,
};

const F_MAC: u64 = 1 << 5;
const F_STATUS: u64 = 1 << 16;
const STATUS_LINK_UP: u16 = 1;
const CFG_MAC: usize = 0;
const CFG_STATUS: usize = 6;
/// `virtio_net_hdr` with `num_buffers` (always present with VERSION_1).
const HDR: usize = 12;
const SLOT: usize = 2048;
pub const RX_SLOTS: u16 = 128;
pub const TX_SLOTS: u16 = 64;

struct TxState {
    free: Vec<u16>,
    reserved: Option<u16>,
    queued: u32,
}

static NEXT_UNIT: AtomicU32 = AtomicU32::new(0);

struct VirtioNet {
    name: String,
    t: Transport,
    rxq: Virtqueue,
    txq: Virtqueue,
    rx_mem: DmaBuf,
    tx_mem: DmaBuf,
    mac: [u8; 6],
    has_status: bool,
    link: AtomicBool,
    tx: SpinLock<TxState>,
    /// The transmit ring was full: its interrupt is on until a completion comes back.
    tx_waiting: AtomicBool,
    rx_dropped: AtomicU64,
}

fn read_link(t: &Transport, has_status: bool) -> bool {
    !has_status || t.read_config(|t| t.config_read16(CFG_STATUS)) & STATUS_LINK_UP != 0
}

fn probe(mut t: Transport) -> Result<(), VirtioError> {
    let unit = NEXT_UNIT.fetch_add(1, Ordering::Relaxed);
    let name = alloc::format!("eth{unit}");
    let feats = t.negotiate(F_MAC | F_STATUS | feature::RING_EVENT_IDX)?;
    let mut mac = [0u8; 6];
    if feats & F_MAC != 0 {
        t.read_config(|t| {
            for (i, b) in mac.iter_mut().enumerate() {
                *b = t.config_read8(CFG_MAC + i);
            }
        });
    } else {
        // No MAC from the device: a locally administered one, distinct per instance.
        mac = [0x02, 0x56, 0x49, 0x42, 0x45, 0x01u8.wrapping_add(unit as u8)];
    }
    let has_status = feats & F_STATUS != 0;
    let rxq = t.setup_queue(0, RX_SLOTS)?;
    let txq = t.setup_queue(1, TX_SLOTS)?;
    let rx_mem = DmaBuf::new(rxq.size() as usize * SLOT).ok_or(VirtioError::NoMemory)?;
    let tx_mem = DmaBuf::new(txq.size() as usize * SLOT).ok_or(VirtioError::NoMemory)?;
    let ntx = txq.size();
    let link = read_link(&t, has_status);
    let d = leak(VirtioNet {
        name,
        t,
        rxq,
        txq,
        rx_mem,
        tx_mem,
        mac,
        has_status,
        link: AtomicBool::new(link),
        tx: SpinLock::new(TxState {
            free: (0..ntx).rev().collect(),
            reserved: None,
            queued: 0,
        }),
        tx_waiting: AtomicBool::new(false),
        rx_dropped: AtomicU64::new(0),
    });
    register_irq(&d.t, net_irq, d)?;
    d.txq.disable_irq();
    d.t.driver_ok();
    for slot in 0..d.rxq.size() as usize {
        let b = [Buf::inp(d.rx_mem.pa(slot * SLOT), SLOT as u32)];
        d.rxq
            .add(&b, slot)
            .map_err(|_| VirtioError::QueueUnavailable)?;
    }
    d.rxq.kick();
    net::register(d);
    info!(
        "virtio-net: {} ({}) link {}, {} rx / {} tx buffers",
        d.name,
        d.mac_string(),
        if link { "up" } else { "down" },
        d.rxq.size(),
        ntx
    );
    net::wake();
    Ok(())
}

impl VirtioNet {
    fn mac_string(&self) -> alloc::string::String {
        let m = self.mac;
        alloc::format!(
            "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            m[0],
            m[1],
            m[2],
            m[3],
            m[4],
            m[5]
        )
    }

    fn reclaim_tx(&self, st: &mut TxState) {
        while let Some((slot, _)) = self.txq.pop_used() {
            st.free.push(slot as u16);
        }
    }
}

fn net_irq(_intid: u32, ctx: usize) {
    // SAFETY: registered by `probe` with a leaked `VirtioNet`.
    let d: &VirtioNet = unsafe { irq_ctx(ctx) };
    let s = d.t.ack_interrupt();
    if s & INT_CONFIG_CHANGE != 0 {
        d.link
            .store(read_link(&d.t, d.has_status), Ordering::Release);
    }
    if d.tx_waiting.load(Ordering::Acquire) && d.txq.has_used() {
        d.tx_waiting.store(false, Ordering::Release);
        d.txq.disable_irq();
    }
    net::wake();
}

impl NetDevice for VirtioNet {
    fn name(&self) -> &str {
        &self.name
    }

    fn mac(&self) -> [u8; 6] {
        self.mac
    }

    fn link_up(&self) -> bool {
        self.link.load(Ordering::Acquire)
    }

    fn mtu(&self) -> usize {
        1500
    }

    fn receive(&self, budget: usize, f: &mut dyn FnMut(&[u8])) -> usize {
        let mut n = 0;
        loop {
            while n < budget {
                let Some((slot, len)) = self.rxq.pop_used() else {
                    break;
                };
                let len = len as usize;
                if len > HDR && len <= SLOT {
                    let va = self.rx_mem.va(slot * SLOT + HDR);
                    // SAFETY: the device returned this buffer (used ring), so it no longer
                    // writes it until we post it again below; `len` bytes were written and
                    // lie inside the slot; the slice does not outlive this iteration.
                    let frame = unsafe { core::slice::from_raw_parts(va as *const u8, len - HDR) };
                    f(frame);
                } else {
                    self.rx_dropped.fetch_add(1, Ordering::Relaxed);
                }
                let b = [Buf::inp(self.rx_mem.pa(slot * SLOT), SLOT as u32)];
                // Cannot fail: popping freed exactly this descriptor.
                let _ = self.rxq.add(&b, slot);
                n += 1;
            }
            if n >= budget || self.rxq.enable_irq() {
                break;
            }
        }
        if n > 0 {
            self.rxq.kick();
        }
        n
    }

    fn tx_slot(&self) -> Option<(*mut u8, usize)> {
        let mut st = self.tx.lock();
        let slot_ptr = |s: u16| {
            (
                self.tx_mem.va(s as usize * SLOT + HDR) as *mut u8,
                SLOT - HDR,
            )
        };
        if let Some(s) = st.reserved {
            return Some(slot_ptr(s));
        }
        for attempt in 0..2 {
            self.reclaim_tx(&mut st);
            if let Some(s) = st.free.pop() {
                st.reserved = Some(s);
                return Some(slot_ptr(s));
            }
            if attempt == 0 {
                // Full: interrupt us when the device hands a buffer back. If it already
                // did (race), reclaim and retry instead of waiting.
                self.tx_waiting.store(true, Ordering::Release);
                if self.txq.enable_irq() {
                    return None;
                }
                self.tx_waiting.store(false, Ordering::Release);
                self.txq.disable_irq();
            }
        }
        None
    }

    fn tx_commit(&self, len: usize) {
        let mut st = self.tx.lock();
        let Some(s) = st.reserved.take() else { return };
        let off = s as usize * SLOT;
        for i in 0..HDR / 4 {
            self.tx_mem.write::<u32>(off + 4 * i, 0);
        }
        let len = len.min(SLOT - HDR);
        let b = [Buf::out(self.tx_mem.pa(off), (HDR + len) as u32)];
        match self.txq.add(&b, s as usize) {
            Ok(_) => st.queued += 1,
            Err(_) => st.free.push(s), // cannot happen: one descriptor per slot
        }
    }

    fn tx_flush(&self) {
        let mut st = self.tx.lock();
        if st.queued > 0 {
            st.queued = 0;
            drop(st);
            self.txq.kick();
        }
    }

    fn rx_dropped(&self) -> u64 {
        self.rx_dropped.load(Ordering::Relaxed)
    }
}
