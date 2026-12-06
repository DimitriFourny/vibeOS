//! Apple A8 / T7000 cluster CPUFreq DVFS boost driver (`apple,t7000-cluster-cpufreq`).
//!
//! Register layout from upstream Linux `drivers/cpufreq/apple-soc-cpufreq.c` (s5l8960x/t7000):
//! - `0x20` `APPLE_DVFS_CMD` (64-bit):
//!   - bit 31: `BUSY`
//!   - bit 25: `SET`
//!   - bits 24:22: `PS1_S5L8960X` (target P-state index 1..=7)
//! - `0x50` `APPLE_DVFS_STATUS` (64-bit):
//!   - bits 5:3: `CUR_PS` (current P-state)
//!   - bits 2:0: `TGT_PS` (target P-state)

use crate::mm::{self, mmio::MmioRegion};
use crate::{dtb, info, time, warn};

const APPLE_DVFS_CMD: usize = 0x20;
const APPLE_DVFS_CMD_BUSY: u64 = 1 << 31;
const APPLE_DVFS_CMD_SET: u64 = 1 << 25;
const APPLE_DVFS_CMD_PS1_SHIFT: u32 = 22;
const APPLE_DVFS_CMD_PS1_MASK: u64 = 0x7 << APPLE_DVFS_CMD_PS1_SHIFT;

const APPLE_DVFS_STATUS: usize = 0x50;
const APPLE_DVFS_STATUS_CUR_SHIFT: u32 = 3;
const APPLE_DVFS_STATUS_MASK: u64 = 0x7;

// Legacy fallback for n61 trees without OPP data. Other boards must supply their OPPs.
const BOARD_DEFAULTS: &[(&str, (u32, u64))] = &[("apple,n61", (6, 1_392_000_000))];
// Linux arch/arm64/boot/dts/apple/t7001.dtsi uses these same compatibles;
// no distinct apple,t7001-cluster-cpufreq binding is confirmed.
const COMPATIBLES: &[&str] = &[
    "apple,t7000-cluster-cpufreq",
    "apple,s5l8960x-cluster-cpufreq",
];

fn wait_not_busy(regs: MmioRegion) -> bool {
    let deadline = time::now_ns() + 10_000_000; // 10 ms
    while time::now_ns() < deadline {
        if (regs.read64(APPLE_DVFS_CMD) & APPLE_DVFS_CMD_BUSY) == 0 {
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

/// Finds the highest enabled OPP belonging to this performance domain.
fn best_opp(domain: &dtb::Node<'_>) -> Option<(u32, u64)> {
    let fdt = dtb::get();
    let fallback = || {
        BOARD_DEFAULTS.iter().find_map(|(compat, opp)| {
            fdt.root()
                .filter(|root| root.is_compatible(compat))
                .map(|_| *opp)
        })
    };
    let table = fdt.nodes().find_map(|cpu| {
        if cpu.prop_str("device_type") != Some("cpu")
            || cpu.prop_u32("performance-domains") != domain.phandle()
            || domain.phandle().is_none()
        {
            return None;
        }
        fdt.find_phandle(cpu.prop_u32("operating-points-v2")?)
    });
    let Some(table) = table else {
        return fallback();
    };
    let mut best = (0u32, 0u64);
    for child in table.children() {
        if child.prop_str("status") == Some("disabled") {
            continue;
        }
        let Some(lvl) = child.prop_u32("opp-level") else {
            continue;
        };
        let hz = child.prop_u64("opp-hz").unwrap_or(0);
        if lvl > best.0 && lvl <= 7 {
            best = (lvl, hz);
        }
    }
    if best.0 == 0 { fallback() } else { Some(best) }
}

pub fn init() {
    let fdt = dtb::get();
    let Some(node) = COMPATIBLES
        .iter()
        .find_map(|compat| fdt.find_compatible(compat).next())
    else {
        return;
    };
    let Some((pa, len)) = node.reg().next() else {
        warn!("apple-cpufreq: node has no reg");
        return;
    };
    let Ok(regs) = mm::ioremap(pa as usize, (len as usize).max(0x1000)) else {
        warn!("apple-cpufreq: ioremap {:#x} failed", pa);
        return;
    };

    let Some((target_lvl, target_hz)) = best_opp(&node) else {
        warn!("apple-cpufreq: no OPP data for performance domain");
        return;
    };
    let cur_before = ((regs.read64(APPLE_DVFS_STATUS) >> APPLE_DVFS_STATUS_CUR_SHIFT)
        & APPLE_DVFS_STATUS_MASK) as u32;

    if cur_before == target_lvl {
        info!(
            "apple-cpufreq: already at P-state {} ({} MHz)",
            cur_before,
            target_hz / 1_000_000
        );
        return;
    }

    if !wait_not_busy(regs) {
        warn!("apple-cpufreq: DVFS busy before set");
        return;
    }

    let cmd = (regs.read64(APPLE_DVFS_CMD) & !APPLE_DVFS_CMD_PS1_MASK)
        | APPLE_DVFS_CMD_SET
        | (((target_lvl as u64) & 0x7) << APPLE_DVFS_CMD_PS1_SHIFT);
    regs.write64(APPLE_DVFS_CMD, cmd);

    if !wait_not_busy(regs) {
        warn!("apple-cpufreq: DVFS busy timeout after set");
    }
    let cur_after = ((regs.read64(APPLE_DVFS_STATUS) >> APPLE_DVFS_STATUS_CUR_SHIFT)
        & APPLE_DVFS_STATUS_MASK) as u32;
    info!(
        "apple-cpufreq: P-state {} -> {} (target {} = {} MHz)",
        cur_before,
        cur_after,
        target_lvl,
        target_hz / 1_000_000
    );
}
