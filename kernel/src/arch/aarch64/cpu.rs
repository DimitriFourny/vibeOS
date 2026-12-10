//! Thin wrappers around CPU registers and instructions.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, Ordering};

/// DAIF.I — IRQ mask bit.
const DAIF_I: u64 = 1 << 7;
/// DAIF.F — FIQ mask bit (used by Apple AIC for the ARM generic timer).
const DAIF_F: u64 = 1 << 6;

static FIQ_ENABLED: AtomicBool = AtomicBool::new(false);

// Intersection and publication flag, serialized against a secondary arriving after
// SMP's boot timeout. No CPU may go online without supporting the published bits.
static CPU_FEATURES: crate::sync::SpinLock<(u64, bool)> =
    crate::sync::SpinLock::new((u64::MAX, false));

fn decode_crypto_features(isar0: u64) -> u64 {
    use vibe_abi::cpu_features::*;
    let aes = (isar0 >> 4) & 0xf;
    let sha1 = (isar0 >> 8) & 0xf;
    let sha2 = (isar0 >> 12) & 0xf;
    let crc32 = (isar0 >> 16) & 0xf;
    // Only architecturally defined encodings grant capabilities.
    (if matches!(aes, 1 | 2) { AES } else { 0 })
        | (if aes == 2 { PMULL } else { 0 })
        | (if matches!(sha2, 1 | 2) { SHA2 } else { 0 })
        | (if sha2 == 2 { SHA512 } else { 0 })
        | (if sha1 == 1 { SHA1 } else { 0 })
        | (if crc32 == 1 { CRC32 } else { 0 })
}

fn record_cpu_features() {
    let isar0: u64;
    // SAFETY: read-only ID register at EL1; no SIMD instructions or register use.
    unsafe {
        asm!("mrs {0}, id_aa64isar0_el1", out(reg) isar0, options(nomem, nostack, preserves_flags))
    };
    let local = decode_crypto_features(isar0);
    let mut state = CPU_FEATURES.lock();
    if state.1 && local & state.0 != state.0 {
        drop(state);
        crate::warn!("cpu: late CPU lacks published instruction features; leaving it offline");
        halt();
    }
    state.0 &= local;
}

/// Freezes the boot intersection for userspace caching. SMP bring-up precedes
/// userspace; an incompatible late CPU is stopped before it can go online.
pub fn cpu_features() -> u64 {
    let mut state = CPU_FEATURES.lock();
    state.1 = true;
    state.0
}

pub fn set_fiq_enabled(on: bool) {
    FIQ_ENABLED.store(on, Ordering::Relaxed);
}

#[inline(always)]
pub fn fiq_enabled() -> bool {
    FIQ_ENABLED.load(Ordering::Relaxed)
}

/// PSTATE.DIT as it appears in SPSR (bit 24).
pub const PSTATE_DIT: u64 = 1 << 24;

/// FEAT_DIT (ARMv8.4 data-independent timing) implemented? (`ID_AA64PFR0_EL1.DIT`, bits
/// 51:48.) Apple Silicon has it (HVF passes it through); QEMU's cortex-a72 does not.
pub fn has_dit() -> bool {
    let v: u64;
    // SAFETY: read-only ID register.
    unsafe {
        asm!("mrs {0}, id_aa64pfr0_el1", out(reg) v, options(nomem, nostack, preserves_flags))
    };
    (v >> 48) & 0xf != 0
}

/// Sets PSTATE.DIT on this CPU if it has FEAT_DIT: the listed data-processing, multiply and
/// load/store instructions then take a time independent of their data (on Apple cores it
/// also stops the data memory-dependent prefetcher). Returns whether it did. The bit is
/// unchanged by exception entry and restored from SPSR on exception return, so each user
/// thread carries its own copy (set in its initial SPSR, see `TrapFrame::new_user`).
///
/// The boot CPU decides for all (`off`: the `nodit` boot argument, for measurements); later
/// CPUs and every new user thread follow.
pub fn enable_dit(off: bool) -> bool {
    // This is the once-per-CPU boot hook in kmain and secondary_main, even with
    // nodit. Record capabilities before either CPU is made schedulable.
    record_cpu_features();
    if off || !has_dit() {
        return false;
    }
    DIT_ON.store(true, Ordering::Relaxed);
    // SAFETY: MSR to DIT (op0=3, op1=3, CRn=4, CRm=2, op2=5), present per the check above;
    // it changes only the timing contract of later instructions.
    unsafe {
        asm!("msr s3_3_c4_c2_5, {0}", in(reg) PSTATE_DIT, options(nomem, nostack, preserves_flags))
    };
    true
}

static DIT_ON: AtomicBool = AtomicBool::new(false);

/// Whether DIT was turned on at boot (new user threads get it in their SPSR).
pub fn dit_on() -> bool {
    DIT_ON.load(Ordering::Relaxed)
}

/// The current PSTATE.DIT (only meaningful with FEAT_DIT; reads 0 otherwise).
pub fn dit() -> bool {
    if !has_dit() {
        return false;
    }
    let v: u64;
    // SAFETY: MRS from DIT, present per the check above.
    unsafe { asm!("mrs {0}, s3_3_c4_c2_5", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v & PSTATE_DIT != 0
}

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
    if fiq_enabled() {
        // SAFETY: reading DAIF and masking IRQs and FIQs (Apple AIC) has no memory effects.
        unsafe {
            asm!("mrs {0}, daif", "msr daifset, #3", out(reg) daif, options(nostack, preserves_flags))
        };
    } else {
        // SAFETY: reading DAIF and masking IRQs has no memory effects.
        unsafe {
            asm!("mrs {0}, daif", "msr daifset, #2", out(reg) daif, options(nostack, preserves_flags))
        };
    }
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
    if fiq_enabled() {
        (daif & (DAIF_I | DAIF_F)) != 0
    } else {
        daif & DAIF_I != 0
    }
}

#[inline(always)]
pub fn irqs_enabled() -> bool {
    let daif: u64;
    // SAFETY: reading DAIF has no side effects.
    unsafe { asm!("mrs {0}, daif", out(reg) daif, options(nomem, nostack, preserves_flags)) };
    !daif_irqs_masked(daif)
}

#[inline(always)]
pub fn irq_enable() {
    if fiq_enabled() {
        // SAFETY: unmasking IRQs and FIQs (Apple AIC: the timer is an FIQ).
        unsafe { asm!("msr daifclr, #3", options(nostack, preserves_flags)) };
    } else {
        // SAFETY: unmasking IRQs.
        unsafe { asm!("msr daifclr, #2", options(nostack, preserves_flags)) };
    }
}

#[inline(always)]
pub fn irq_disable() {
    if fiq_enabled() {
        // SAFETY: masking IRQs and FIQs is always safe.
        unsafe { asm!("msr daifset, #3", options(nostack, preserves_flags)) };
    } else {
        // SAFETY: masking IRQs is always safe.
        unsafe { asm!("msr daifset, #2", options(nostack, preserves_flags)) };
    }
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

/// Cleans `[addr, addr+len)` to the point of coherency before starting CPU-to-device DMA.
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

/// Invalidates `[addr, addr+len)` before the CPU reads data written by a non-coherent device.
pub fn dcache_invalidate_poc(addr: usize, len: usize) {
    dcache_maintain_poc(addr, len, "ivac");
}

/// Cleans and invalidates a bidirectional DMA range before handing it to a device.
pub fn dcache_clean_invalidate_poc(addr: usize, len: usize) {
    dcache_maintain_poc(addr, len, "civac");
}

fn dcache_maintain_poc(addr: usize, len: usize, op: &str) {
    let line = dcache_line_size();
    let mut p = addr & !(line - 1);
    while p < addr.saturating_add(len) {
        match op {
            "ivac" => {
                // SAFETY: caller supplies a mapped range; invalidate does not access memory.
                unsafe { asm!("dc ivac, {0}", in(reg) p, options(nostack, preserves_flags)) };
            }
            _ => {
                // SAFETY: caller supplies a mapped range; cache maintenance does not access memory.
                unsafe { asm!("dc civac, {0}", in(reg) p, options(nostack, preserves_flags)) };
            }
        }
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

crate::ktest!(
    fn crypto_feature_id_fields() {
        use vibe_abi::cpu_features::*;
        assert_eq!(decode_crypto_features(0), 0);
        assert_eq!(decode_crypto_features(0x11110), AES | SHA1 | SHA2 | CRC32);
        assert_eq!(
            decode_crypto_features(0x12120),
            AES | PMULL | SHA1 | SHA2 | SHA512 | CRC32
        );
        assert_eq!(decode_crypto_features(u64::MAX), 0);
        let a72 = decode_crypto_features(0x11120);
        let sha_only = decode_crypto_features(0x1000);
        assert_eq!(a72 & sha_only, SHA2);
        assert_eq!(a72 & decode_crypto_features(0), 0);
    }
);

crate::ktest!(
    fn dit_set_for_kernel_and_new_user_threads() {
        let tf = crate::arch::TrapFrame::new_user(0x20_0000, 0x30_0000, 0);
        if !dit_on() {
            assert_eq!(tf.spsr & PSTATE_DIT, 0);
            crate::kprint!("  FEAT_DIT absent or nodit: not used\n");
            return;
        }
        assert!(has_dit() && dit(), "PSTATE.DIT clear on this CPU");
        assert_ne!(
            tf.spsr & PSTATE_DIT,
            0,
            "new user threads must start with DIT"
        );
        // It survives a context switch (another thread runs in between).
        crate::sched::yield_now();
        crate::sched::sleep(core::time::Duration::from_millis(1));
        assert!(dit(), "PSTATE.DIT lost across a context switch");
    }
);
