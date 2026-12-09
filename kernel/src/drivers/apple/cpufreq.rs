//! Apple A8 / T7000 cluster CPUFreq governor (`apple,t7000-cluster-cpufreq`).
//!
//! Register layout from upstream Linux `drivers/cpufreq/apple-soc-cpufreq.c` (s5l8960x/t7000):
//! - `0x20` `APPLE_DVFS_CMD` (64-bit):
//!   - bit 31: `BUSY`
//!   - bit 25: `SET`
//!   - bits 24:22: `PS1_S5L8960X` (target P-state index 1..=7)
//! - `0x50` `APPLE_DVFS_STATUS` (32-bit):
//!   - bits 5:3: `CUR_PS` (current P-state)
//!   - bits 2:0: `TGT_PS` (target P-state)
//! - `0xc0` `APPLE_DVFS_PLL_STATUS`, `0xc8` `APPLE_DVFS_PLL_FACTOR` (32-bit diagnostics)

use core::time::Duration;

use crate::mm::{self, mmio::MmioRegion};
use crate::{bootargs, dtb, info, percpu, sched, time, warn};

const APPLE_DVFS_CMD: usize = 0x20;
const APPLE_DVFS_CMD_BUSY: u64 = 1 << 31;
const APPLE_DVFS_CMD_SET: u64 = 1 << 25;
const APPLE_DVFS_CMD_PS1_SHIFT: u32 = 22;
const APPLE_DVFS_CMD_PS1_MASK: u64 = 0x7 << APPLE_DVFS_CMD_PS1_SHIFT;

const APPLE_DVFS_STATUS: usize = 0x50;
const APPLE_DVFS_STATUS_CUR_SHIFT: u32 = 3;
const APPLE_DVFS_STATUS_MASK: u32 = 0x7;
const APPLE_DVFS_PLL_STATUS: usize = 0xc0;
const APPLE_DVFS_PLL_FACTOR: usize = 0xc8;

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

fn enabled_status(status: Option<&str>) -> bool {
    matches!(status, None | Some("okay"))
}

/// Bit N names eligible P-state N; holes in the DT are never transition targets.
fn enabled_opps(domain: &dtb::Node<'_>) -> u8 {
    let fdt = dtb::get();
    let table = fdt.nodes().find_map(|cpu| {
        if cpu.prop_str("device_type") != Some("cpu")
            || domain.phandle().is_none()
            || cpu.prop_u32("performance-domains") != domain.phandle()
        {
            return None;
        }
        fdt.find_phandle(cpu.prop_u32("operating-points-v2")?)
    });
    if let Some(table) = table {
        let mut enabled = 0;
        for opp in table.children() {
            // A malformed status is not an absent status.
            if opp.prop("status").is_some()
                && !opp
                    .prop_str("status")
                    .is_some_and(|status| enabled_status(Some(status)))
            {
                continue;
            }
            if let Some(level @ 1..=7) = opp.prop_u32("opp-level") {
                enabled |= 1 << level;
            }
        }
        return enabled;
    }
    // Without a table only the board's known fixed OPP is safe to request.
    BOARD_DEFAULTS
        .iter()
        .find_map(|(compat, (level, _))| {
            fdt.root()
                .filter(|root| root.is_compatible(compat))
                .map(|_| 1 << level)
        })
        .unwrap_or(0)
}

/// Pure policy: immediate boost, four consecutive low samples per downward step.
fn decide(current: u32, enabled: u8, busy: u64, total: u64, low: &mut u8) -> u32 {
    let highest = (1..=7).rev().find(|&level| enabled & (1 << level) != 0);
    let Some(highest) = highest else {
        *low = 0;
        return current;
    };
    if total == 0 {
        *low = 0;
        return current;
    }
    if u128::from(busy) * 100 > u128::from(total) * 80 {
        *low = 0;
        return highest;
    }
    if u128::from(busy) * 100 < u128::from(total) * 30 {
        *low = low.saturating_add(1);
        if *low >= 4 {
            *low = 0;
            return (1..current.min(8))
                .rev()
                .find(|&level| enabled & (1 << level) != 0)
                .unwrap_or(current);
        }
    } else {
        *low = 0;
    }
    current
}

fn wait_level(regs: MmioRegion, target: u32) -> bool {
    let deadline = time::now_ns() + 10_000_000; // 10 ms
    while time::now_ns() < deadline {
        if current_level(regs) == target {
            return true;
        }
        core::hint::spin_loop();
    }
    current_level(regs) == target
}

fn set_level(regs: MmioRegion, target: u32) -> bool {
    if !wait_not_busy(regs) {
        warn!("apple-cpufreq: DVFS busy before set");
        return false;
    }
    let cur_before = current_level(regs);
    let cmd = (regs.read64(APPLE_DVFS_CMD) & !APPLE_DVFS_CMD_PS1_MASK)
        | APPLE_DVFS_CMD_SET
        | (u64::from(target) << APPLE_DVFS_CMD_PS1_SHIFT);
    regs.write64(APPLE_DVFS_CMD, cmd);
    if !wait_not_busy(regs) || !wait_level(regs, target) {
        warn!(
            "apple-cpufreq: P-state {} -> {} transition failed (cur={} cmd={:#x} status={:#x} pll_status={:#x} pll_factor={:#x})",
            cur_before,
            target,
            current_level(regs),
            regs.read64(APPLE_DVFS_CMD),
            regs.read32(APPLE_DVFS_STATUS),
            regs.read32(APPLE_DVFS_PLL_STATUS),
            regs.read32(APPLE_DVFS_PLL_FACTOR),
        );
        return false;
    }
    true
}

fn current_level(regs: MmioRegion) -> u32 {
    (regs.read32(APPLE_DVFS_STATUS) >> APPLE_DVFS_STATUS_CUR_SHIFT) & APPLE_DVFS_STATUS_MASK
}

fn domain_cpus(domain: &dtb::Node<'_>) -> usize {
    let mut mask = 0;
    for node in dtb::get().nodes() {
        if node.prop_str("device_type") != Some("cpu")
            || domain.phandle().is_none()
            || node.prop_u32("performance-domains") != domain.phandle()
        {
            continue;
        }
        if let Some((mpidr, _)) = node.reg().next() {
            for cpu in percpu::online_cpus().filter(|cpu| cpu.mpidr() == mpidr) {
                mask |= 1 << cpu.id();
            }
        }
    }
    mask
}

fn govern(regs: MmioRegion, enabled: u8, cpus: usize) {
    let mut idle = [0; percpu::MAX_CPUS];
    for (cpu, previous) in idle.iter_mut().enumerate() {
        if cpus & (1 << cpu) != 0 {
            *previous = sched::cpu_stats(cpu).idle_ns;
        }
    }
    let mut previous_time = time::now_ns();
    let mut low = 0;
    loop {
        sched::sleep(Duration::from_millis(50));
        let now = time::now_ns();
        let elapsed = now.saturating_sub(previous_time);
        previous_time = now;
        let mut busy = 0;
        let mut total = 0;
        for (cpu, previous) in idle.iter_mut().enumerate() {
            if cpus & (1 << cpu) != 0 {
                let next = sched::cpu_stats(cpu).idle_ns;
                busy += elapsed.saturating_sub(next.saturating_sub(*previous));
                total += elapsed;
                *previous = next;
            }
        }
        let current = current_level(regs);
        let target = decide(current, enabled, busy, total, &mut low);
        if target != current && !set_level(regs, target) {
            // Stop issuing requests after a hardware failure; do not retry indefinitely.
            return;
        }
    }
}

pub fn init() {
    if bootargs::value("cpufreq") == Some("off") {
        return;
    }
    let fdt = dtb::get();
    let Some(node) = COMPATIBLES
        .iter()
        .find_map(|compat| fdt.find_compatible(compat).next())
    else {
        return;
    };
    let enabled = enabled_opps(&node);
    let Some(highest) = (1..=7).rev().find(|&level| enabled & (1 << level) != 0) else {
        warn!("apple-cpufreq: no enabled OPP for performance domain");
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
    if current_level(regs) != highest && !set_level(regs, highest) {
        return;
    }
    info!("apple-cpufreq: initial P-state {}", highest);
    if bootargs::value("cpufreq") == Some("perf") {
        return;
    }
    let cpus = domain_cpus(&node);
    if cpus == 0 {
        warn!("apple-cpufreq: no online CPUs in performance domain; keeping max");
        return;
    }
    if sched::spawn("cpufreq", move || govern(regs, enabled, cpus)).is_err() {
        warn!("apple-cpufreq: governor thread unavailable; keeping max");
    }
}

crate::ktest!(
    fn governor_boost_and_sparse_steps() {
        let enabled = (1 << 1) | (1 << 3) | (1 << 6);
        let mut low = 0;
        assert_eq!(decide(1, enabled, 81, 100, &mut low), 6);
        let mut current = 6;
        for expected in [6, 6, 6, 3, 3, 3, 3, 1, 1, 1, 1, 1] {
            current = decide(current, enabled, 29, 100, &mut low);
            assert_eq!(current, expected);
        }
    }
);

crate::ktest!(
    fn governor_thresholds_and_streak_reset() {
        let enabled = (1 << 1) | (1 << 6);
        let mut low = 0;
        for busy in [0, 0, 0, 30, 0, 0, 0, 80] {
            assert_eq!(decide(6, enabled, busy, 100, &mut low), 6);
        }
        assert_eq!(low, 0);
        assert_eq!(decide(1, enabled, 80, 100, &mut low), 1);
        low = 3;
        assert_eq!(decide(1, enabled, 81, 100, &mut low), 6);
        assert_eq!(low, 0);
        assert_eq!(decide(6, 0, 0, 100, &mut low), 6);
        assert_eq!(decide(6, enabled, 0, 0, &mut low), 6);
        assert_eq!(decide(6, enabled, u64::MAX, u64::MAX, &mut low), 6);
    }
);

crate::ktest!(
    fn governor_status_filter() {
        assert!(enabled_status(None));
        assert!(enabled_status(Some("okay")));
        for status in ["disabled", "reserved", "fail", "fail-power", "ok", ""] {
            assert!(!enabled_status(Some(status)));
        }
    }
);
