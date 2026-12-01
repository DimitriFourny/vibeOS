//! Thin wrappers around CPU registers and instructions.

use core::arch::asm;

/// DAIF.I — IRQ mask bit.
const DAIF_I: u64 = 1 << 7;

/// Masks IRQs and returns the previous DAIF value.
#[inline(always)]
/// Privileged Access Never (ARMv8.1) implemented? The boot code then runs the kernel with
/// `PSTATE.PAN` set (and `SCTLR_EL1.SPAN` clear, so every exception sets it again).
pub fn has_pan() -> bool {
    let v: u64;
    // SAFETY: read-only ID register.
    unsafe {
        asm!("mrs {0}, id_aa64mmfr1_el1", out(reg) v, options(nomem, nostack, preserves_flags))
    };
    (v >> 20) & 0xf != 0
}

pub fn irq_save() -> u64 {
    let daif: u64;
    // SAFETY: reading DAIF and masking IRQs has no memory effects; the compiler barrier
    // (no `nomem`) keeps memory accesses inside the critical section.
    unsafe {
        asm!("mrs {0}, daif", "msr daifset, #2", out(reg) daif, options(nostack, preserves_flags))
    };
    daif
}

/// Writes DAIF back (only use values obtained from [`irq_save`]).
#[inline(always)]
pub fn daif_write(daif: u64) {
    // SAFETY: restores a mask state previously read from DAIF.
    unsafe { asm!("msr daif, {0}", in(reg) daif, options(nostack, preserves_flags)) };
}

#[inline(always)]
pub fn daif_irqs_masked(daif: u64) -> bool {
    daif & DAIF_I != 0
}

#[inline(always)]
pub fn irqs_enabled() -> bool {
    let daif: u64;
    // SAFETY: reading DAIF has no side effects.
    unsafe { asm!("mrs {0}, daif", out(reg) daif, options(nomem, nostack, preserves_flags)) };
    daif & DAIF_I == 0
}

#[inline(always)]
pub fn irq_enable() {
    // SAFETY: unmasking IRQs; callers only do this where interrupts may be taken.
    unsafe { asm!("msr daifclr, #2", options(nostack, preserves_flags)) };
}

#[inline(always)]
pub fn irq_disable() {
    // SAFETY: masking IRQs is always safe.
    unsafe { asm!("msr daifset, #2", options(nostack, preserves_flags)) };
}

/// Waits for an interrupt. With IRQs masked a pending IRQ still ends the wait.
#[inline(always)]
pub fn wfi() {
    // SAFETY: WFI only suspends execution until an interrupt/event.
    unsafe { asm!("dsb sy", "wfi", options(nostack, preserves_flags)) };
}

pub fn halt() -> ! {
    irq_disable();
    loop {
        wfi();
    }
}

#[inline(always)]
pub fn mpidr() -> u64 {
    let v: u64;
    // SAFETY: MPIDR_EL1 is a read-only ID register.
    unsafe { asm!("mrs {0}, mpidr_el1", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

/// MPIDR affinity fields only (Aff3..Aff0), as used by PSCI and the GIC.
#[inline]
pub fn mpidr_affinity(mpidr: u64) -> u64 {
    mpidr & 0xff_00ff_ffff
}

#[inline(always)]
pub fn tpidr_el1() -> usize {
    let v: usize;
    // SAFETY: TPIDR_EL1 holds the per-CPU pointer; reading it has no side effects.
    unsafe { asm!("mrs {0}, tpidr_el1", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

/// # Safety
/// `v` must point to this CPU's `PerCpu` block, which must outlive the CPU.
pub unsafe fn set_tpidr_el1(v: usize) {
    // SAFETY: guaranteed by the caller.
    unsafe { asm!("msr tpidr_el1, {0}", in(reg) v, options(nostack, preserves_flags)) };
}

#[inline(always)]
pub fn isb() {
    // SAFETY: barrier only.
    unsafe { asm!("isb", options(nostack, preserves_flags)) };
}

#[inline(always)]
pub fn dsb_ish() {
    // SAFETY: barrier only.
    unsafe { asm!("dsb ish", options(nostack, preserves_flags)) };
}

/// Smallest data cache line size in bytes (CTR_EL0.DminLine).
pub fn dcache_line_size() -> usize {
    let ctr: u64;
    // SAFETY: CTR_EL0 is a read-only ID register.
    unsafe { asm!("mrs {0}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags)) };
    4 << ((ctr >> 16) & 0xf)
}

/// Cleans `[addr, addr+len)` to the point of coherency, so a CPU running with its MMU off (or a
/// non-coherent observer) sees the data.
pub fn dcache_clean_poc(addr: usize, len: usize) {
    let line = dcache_line_size();
    let mut p = addr & !(line - 1);
    while p < addr + len {
        // SAFETY: cache maintenance by VA on mapped kernel memory has no architectural effect
        // on memory contents.
        unsafe { asm!("dc cvac, {0}", in(reg) p, options(nostack, preserves_flags)) };
        p += line;
    }
    // SAFETY: barrier only.
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
}

/// Cleans `[addr, addr+len)` to the point of unification (before executing code written
/// through the data side).
pub fn dcache_clean_pou(addr: usize, len: usize) {
    let line = dcache_line_size();
    let mut p = addr & !(line - 1);
    while p < addr + len {
        // SAFETY: cache maintenance by VA on mapped memory does not change its contents.
        unsafe { asm!("dc cvau, {0}", in(reg) p, options(nostack, preserves_flags)) };
        p += line;
    }
    // SAFETY: barrier only.
    unsafe { asm!("dsb ish", options(nostack, preserves_flags)) };
}

/// Invalidates all instruction caches (inner shareable domain).
pub fn icache_invalidate_all() {
    // SAFETY: I-cache invalidation has no effect on memory contents.
    unsafe {
        asm!(
            "ic ialluis",
            "dsb ish",
            "isb",
            options(nostack, preserves_flags)
        )
    };
}

pub fn read_esr() -> u64 {
    let v: u64;
    // SAFETY: reading a syndrome register.
    unsafe { asm!("mrs {0}, esr_el1", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

pub fn current_el() -> u64 {
    let v: u64;
    // SAFETY: reading CurrentEL.
    unsafe { asm!("mrs {0}, CurrentEL", out(reg) v, options(nomem, nostack, preserves_flags)) };
    (v >> 2) & 3
}

pub fn midr() -> u64 {
    let v: u64;
    // SAFETY: read-only ID register.
    unsafe { asm!("mrs {0}, midr_el1", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}
