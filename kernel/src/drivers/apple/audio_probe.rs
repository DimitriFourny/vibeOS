//! Read-only probe of the A8X speaker path (iPad Air 2 `j81`/`j82`): SmartIO, MCA3, the two
//! MAX98721 amplifiers. It writes nothing to the audio blocks: it reports their PMGR state and
//! reads a few identification registers, so the first boot on the device shows what the audio
//! driver will find.
//!
//! Hardware facts (addresses, versions, expected values) come from Orchard's J81 notes
//! (`orchard/docs/j81-audio.md`) and its `t7001.dtsi` / `t7001-air2.dtsi`. Only registers that
//! Linux reads at probe time are touched: on MCA v1 a read of an unknown offset (0x64) resets
//! the SoC, so this list must not grow without a source for each offset.
//!
//! Nodes are found by `compatible`; on boards without them (QEMU, iPhone 6) this does nothing.

use crate::dtb::{self, Node};
use crate::mm;
use crate::{info, warn};

use super::{i2c, pmgr};

/// PMGR PS register: actual state in bits 7:4, 0xf = active.
const PS_ACTUAL_SHIFT: u32 = 4;
const PS_ACTIVE: u32 = 0xf;

/// SmartIO (AppleA7IOP version 1) registers read by Linux's `apple-sio-core` at probe.
const SIO_REMAP_ENABLE: usize = 0x20;
const SIO_CPU_CONTROL: usize = 0x28;
const SIO_CPU_RUN: u32 = 1 << 4;
const SIO_MBOX_TX_STATUS: usize = 0x1008;
const SIO_MBOX_RX_STATUS: usize = 0x1020;
const SIO_MAP_LEN: usize = 0x2000;

/// MCA registers shared by every version: version (v1 puts it in the upper half: 0x00010002 on a
/// J81) and FIFO size (0x80 on a J81).
const MCA_VERSION: usize = 0x00;
const MCA_FIFO_SIZE: usize = 0x04;
const MCA_MAP_LEN: usize = 0x1000;

/// MAX98721 registers (MAX98925 map): revision, channel enables, global enable.
const AMP_REV: u8 = 0xff;
const AMP_BLOCK_ENABLE: u8 = 0x36;
const AMP_GLOBAL_ENABLE: u8 = 0x38;

fn enabled(node: &Node<'_>) -> bool {
    node.prop_str("status").is_none_or(|s| s == "okay" || s == "ok")
}

/// Logs `name`'s PMGR state; returns whether its domain is active (registers readable).
fn power(name: &str, node: &Node<'_>) -> bool {
    match pmgr::read_node_state(node) {
        Some(ps) => {
            let on = (ps >> PS_ACTUAL_SHIFT) & 0xf == PS_ACTIVE;
            info!("audio-probe: {} pmgr {:#x} ({})", name, ps, if on { "on" } else { "off" });
            on
        }
        None => {
            warn!("audio-probe: {} has no readable power domain", name);
            false
        }
    }
}

fn probe_sio() {
    let fdt = dtb::get();
    let Some(node) = fdt.find_compatible("apple,t7000-sio").find(enabled) else {
        return;
    };
    let Some((pa, _)) = node.reg().next() else { return };
    info!(
        "audio-probe: sio at {:#x}, firmware {}",
        pa,
        node.prop_str("firmware-name").unwrap_or("?")
    );
    if !power("sio", &node) {
        return;
    }
    let Ok(r) = mm::ioremap(pa as usize, SIO_MAP_LEN) else {
        warn!("audio-probe: sio ioremap failed");
        return;
    };
    let cpu = r.read32(SIO_CPU_CONTROL);
    info!(
        "audio-probe: sio cpu {:#x} ({}), remap {:#x}, tx {:#x}, rx {:#x}",
        cpu,
        if cpu & SIO_CPU_RUN != 0 { "running" } else { "halted" },
        r.read32(SIO_REMAP_ENABLE),
        r.read32(SIO_MBOX_TX_STATUS),
        r.read32(SIO_MBOX_RX_STATUS)
    );
}

fn probe_mca() {
    let fdt = dtb::get();
    for node in fdt.find_compatible("apple,t7001-mca").filter(enabled) {
        let Some((pa, _)) = node.reg().next() else { continue };
        // iBoot hands over with every MCA off; reading an unpowered block aborts.
        if !power(node.name(), &node) {
            continue;
        }
        let Ok(r) = mm::ioremap(pa as usize, MCA_MAP_LEN) else {
            warn!("audio-probe: {} ioremap failed", node.name());
            continue;
        };
        info!(
            "audio-probe: {} version {:#x} fifo {:#x}",
            node.name(),
            r.read32(MCA_VERSION),
            r.read32(MCA_FIFO_SIZE)
        );
    }
}

fn probe_amps() {
    let fdt = dtb::get();
    for node in fdt.find_compatible("maxim,max98721").filter(enabled) {
        let Some(addr) = node.prop_u32("reg").and_then(|a| u8::try_from(a).ok()) else {
            continue;
        };
        match i2c::read_reg8_i2c1(addr, AMP_REV) {
            Some(rev) => info!(
                "audio-probe: amp@{:#04x} rev {:#04x} blocks {:#04x} global {:#04x}",
                addr,
                rev,
                i2c::read_reg8_i2c1(addr, AMP_BLOCK_ENABLE).unwrap_or(0xff),
                i2c::read_reg8_i2c1(addr, AMP_GLOBAL_ENABLE).unwrap_or(0xff)
            ),
            None => warn!("audio-probe: amp@{:#04x} does not answer on i2c1", addr),
        }
    }
}

/// Runs after PMGR and I2C are up. Read-only.
pub fn init() {
    probe_sio();
    probe_mca();
    probe_amps();
}
