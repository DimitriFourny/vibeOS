//! Apple PMGR power-domain controller (`apple,t7000-pmgr` / `power-management@20e000000`).
//!
//! On Apple Silicon, accessing a peripheral's MMIO registers while its PMGR power domain is
//! gated causes an immediate Synchronous External Abort / SError. This module walks the
//! `power-domains` phandle chain in the DTB (parents first) and sets each domain's manual
//! target state to `0xf` (ACTIVE).

use crate::dtb::{self, Node};
use crate::mm::{self, mmio::MmioRegion};
use crate::sync::{Once, SpinLock};
use crate::{info, time, warn};

const PS_MANUAL_MASK: u32 = 0xf;
const PS_ACTUAL_SHIFT: u32 = 4;
const PS_ACTIVE: u32 = 0xf;

struct Pmgr {
    regs: MmioRegion,
    len: usize,
    lock: SpinLock<()>,
}

static PMGR: Once<Pmgr> = Once::new();

pub fn init() {
    let fdt = dtb::get();
    let Some(node) = fdt.find_path("/soc/power-management@20e000000") else {
        return;
    };
    let Some((pa, len)) = node.reg().next() else {
        return;
    };
    let map_len = (len as usize).max(0x30000);
    let Ok(regs) = mm::ioremap(pa as usize, map_len) else {
        warn!("apple-pmgr: ioremap {:#x} failed", pa);
        return;
    };
    let _ = PMGR.set(Pmgr {
        regs,
        len: map_len,
        lock: SpinLock::new(()),
    });
    info!("apple-pmgr: mapped at {:#x} ({:#x} bytes)", pa, map_len);
}

fn enable_offset(off: usize) {
    let Some(pmgr) = PMGR.get() else { return };
    if off + 4 > pmgr.len {
        return;
    }
    let _g = pmgr.lock.lock();
    let cur = pmgr.regs.read32(off);
    if ((cur >> PS_ACTUAL_SHIFT) & 0xf) == PS_ACTIVE && (cur & PS_MANUAL_MASK) == PS_ACTIVE {
        return;
    }
    pmgr.regs.write32(off, (cur & !PS_MANUAL_MASK) | PS_ACTIVE);
    let deadline = time::now_ns() + 10_000_000; // 10 ms
    while time::now_ns() < deadline {
        if ((pmgr.regs.read32(off) >> PS_ACTUAL_SHIFT) & 0xf) == PS_ACTIVE {
            return;
        }
        core::hint::spin_loop();
    }
    warn!("apple-pmgr: domain @{:#x} did not reach ACTIVE", off);
}

fn enable_phandle(phandle: u32, depth: usize) {
    if depth > 6 {
        return;
    }
    let fdt = dtb::get();
    let Some(pd_node) = fdt.find_phandle(phandle) else {
        return;
    };
    // Enable parent power domains first.
    if let Some(parents) = pd_node.prop("power-domains") {
        for chunk in parents.chunks_exact(4) {
            let pph = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            enable_phandle(pph, depth + 1);
        }
    }
    // `reg` of a PMGR child is a 32-bit offset within the PMGR MMIO region.
    if let Some(reg) = pd_node.prop("reg")
        && reg.len() >= 4
    {
        let off = u32::from_be_bytes([reg[0], reg[1], reg[2], reg[3]]) as usize;
        enable_offset(off);
    }
}

/// Raw PS register of the first PMGR domain `node`'s `power-domains` names, without changing it.
pub fn read_node_state(node: &Node<'_>) -> Option<u32> {
    let pmgr = PMGR.get()?;
    let ph = node.prop_u32("power-domains")?;
    let reg = dtb::get().find_phandle(ph)?.prop("reg")?;
    let off = u32::from_be_bytes(reg.get(..4)?.try_into().ok()?) as usize;
    if off + 4 > pmgr.len {
        return None;
    }
    Some(pmgr.regs.read32(off))
}

/// Enables all PMGR power domains referenced by `node`'s `power-domains` property.
pub fn enable_node_power(node: &Node<'_>) {
    if PMGR.get().is_none() {
        return;
    }
    if let Some(pds) = node.prop("power-domains") {
        for chunk in pds.chunks_exact(4) {
            let ph = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            enable_phandle(ph, 0);
        }
    }
}
