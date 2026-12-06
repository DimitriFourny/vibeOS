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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerError {
    /// The PMGR controller was not initialized.
    Unavailable,
    /// A domain reference, parent chain, or register offset is invalid.
    InvalidDomain,
    /// The domain did not reach ACTIVE; `last_state` is the raw PS register.
    Timeout { offset: usize, last_state: u32 },
}

fn actual_state(state: u32) -> u32 {
    (state >> PS_ACTUAL_SHIFT) & PS_MANUAL_MASK
}

struct Pmgr {
    regs: MmioRegion,
    len: usize,
    lock: SpinLock<()>,
}

static PMGR: Once<Pmgr> = Once::new();

pub fn init() {
    let fdt = dtb::get();
    let Some(node) = fdt.find_compatible("apple,t7000-pmgr").next() else {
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

fn enable_offset(off: usize) -> Result<(), PowerError> {
    let pmgr = PMGR.get().ok_or(PowerError::Unavailable)?;
    if off % 4 != 0 || off.checked_add(4).is_none_or(|end| end > pmgr.len) {
        return Err(PowerError::InvalidDomain);
    }
    let _g = pmgr.lock.lock();
    let cur = pmgr.regs.read32(off);
    if actual_state(cur) == PS_ACTIVE && (cur & PS_MANUAL_MASK) == PS_ACTIVE {
        return Ok(());
    }
    pmgr.regs.write32(off, (cur & !PS_MANUAL_MASK) | PS_ACTIVE);
    let deadline = time::now_ns() + 10_000_000; // 10 ms
    let mut last_state = pmgr.regs.read32(off);
    while time::now_ns() < deadline {
        if actual_state(last_state) == PS_ACTIVE {
            return Ok(());
        }
        core::hint::spin_loop();
        last_state = pmgr.regs.read32(off);
    }
    if actual_state(last_state) == PS_ACTIVE {
        return Ok(());
    }
    Err(PowerError::Timeout {
        offset: off,
        last_state,
    })
}

fn enable_phandle(phandle: u32, depth: usize) -> Result<(), PowerError> {
    if depth > 6 {
        return Err(PowerError::InvalidDomain);
    }
    let fdt = dtb::get();
    let pd_node = fdt.find_phandle(phandle).ok_or(PowerError::InvalidDomain)?;
    // Enable parent power domains first.
    if let Some(parents) = pd_node.prop("power-domains") {
        if parents.len() % 4 != 0 {
            return Err(PowerError::InvalidDomain);
        }
        for chunk in parents.chunks_exact(4) {
            let pph = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            enable_phandle(pph, depth + 1)?;
        }
    }
    // `reg` of a PMGR child is a 32-bit offset within the PMGR MMIO region.
    let reg = pd_node.prop("reg").ok_or(PowerError::InvalidDomain)?;
    let bytes = reg.get(..4).ok_or(PowerError::InvalidDomain)?;
    let off = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    enable_offset(off)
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
/// Returns an error if any domain or its parents cannot be enabled.
/// Domains already enabled before an error remain powered on.
#[must_use]
pub fn power_on(node: &Node<'_>) -> Result<(), PowerError> {
    // A node without power domains has nothing to switch on: it is ready as it is.
    let Some(pds) = node.prop("power-domains") else {
        return Ok(());
    };
    if pds.len() % 4 != 0 {
        return Err(PowerError::InvalidDomain);
    }
    for chunk in pds.chunks_exact(4) {
        let ph = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        enable_phandle(ph, 0)?;
    }
    Ok(())
}

/// deprecated: use power_on
pub fn enable_node_power(node: &Node<'_>) {
    if let Err(err) = power_on(node) {
        warn!("apple-pmgr: {} power-on failed: {:?}", node.name(), err);
    }
}

#[cfg(feature = "selftest")]
crate::ktest!(
    fn apple_pmgr_actual_state_decodes() {
        for actual in 0..=0xf {
            for manual in 0..=0xf {
                let state = 0xffff_ff00 | (actual << PS_ACTUAL_SHIFT) | manual;
                assert_eq!(actual_state(state), actual);
                assert_eq!(actual_state(state) == PS_ACTIVE, actual == 0xf);
            }
        }
    }
);
