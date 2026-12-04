//! ARM generic timer, EL1 virtual timer (CNTV_*). The virtual timer is what HVF virtualises
//! natively; under TCG it behaves the same.

use core::arch::asm;

/// Current virtual counter value.
#[inline(always)]
pub fn counter() -> u64 {
    let v: u64;
    // SAFETY: reading CNTVCT_EL0; the ISB keeps the read from being hoisted.
    unsafe {
        asm!("isb", "mrs {0}, cntvct_el0", out(reg) v, options(nomem, nostack, preserves_flags))
    };
    v
}

/// EL0 gets no access to the generic timer or counters (`CNTKCTL_EL1 = 0`): userspace reads
/// time through `CLOCK_GET`, and the reset value of this register is architecturally UNKNOWN,
/// so it is written explicitly on every CPU.
pub fn deny_el0_access() {
    // SAFETY: writing this CPU's EL1 timer control register.
    unsafe {
        asm!(
            "msr cntkctl_el1, xzr",
            "isb",
            options(nostack, preserves_flags)
        )
    };
}

/// Counter frequency in Hz.
pub fn frequency() -> u64 {
    let v: u64;
    // SAFETY: reading CNTFRQ_EL0.
    unsafe { asm!("mrs {0}, cntfrq_el0", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

/// Arms the timer to fire when the counter reaches `ticks` (absolute).
#[inline]
pub fn set_deadline(ticks: u64) {
    // SAFETY: programming this CPU's virtual timer; CTL = ENABLE, IMASK clear.
    unsafe {
        asm!("msr cntv_cval_el0, {0}", "mov {1}, #1", "msr cntv_ctl_el0, {1}", "isb",
             in(reg) ticks, out(reg) _, options(nostack, preserves_flags))
    };
}

/// Disables the timer (deasserts its interrupt).
#[inline]
pub fn disarm() {
    // SAFETY: programming this CPU's virtual timer.
    unsafe {
        asm!(
            "msr cntv_ctl_el0, xzr",
            "isb",
            options(nostack, preserves_flags)
        )
    };
}

/// True if the EL1 virtual timer interrupt is currently asserted (`CNTV_CTL_EL0.ISTATUS`).
#[inline]
pub fn is_pending() -> bool {
    let ctl: u64;
    // SAFETY: reading CNTV_CTL_EL0.
    unsafe { asm!("mrs {0}, cntv_ctl_el0", out(reg) ctl, options(nomem, nostack, preserves_flags)) };
    (ctl & (1 << 2)) != 0
}
