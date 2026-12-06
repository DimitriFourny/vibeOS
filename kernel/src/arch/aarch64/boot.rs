//! Kernel entry.
//!
//! The image starts with a Linux arm64 `Image` header so QEMU's `-kernel` loader treats it as a
//! Linux kernel: it is loaded at a 2 MiB aligned address, entered with the MMU off, `x0` = DTB
//! physical address, and `-initrd`/`-append` are described in `/chosen`.
//!
//! Boot flow (primary CPU):
//! 1. record the entry timestamp, drop from EL2 to EL1 if needed;
//! 2. build tiny early page tables in `.boot_pt` (MMU still off):
//!    * TTBR0: identity map of the 1 GiB blocks holding the kernel and the DTB (+ device block 0
//!      for the earliest console),
//!    * TTBR1: the same blocks through the direct map, and the kernel image at its link address
//!      (2 MiB blocks);
//! 3. enable the MMU, jump to the link address, clear `.bss`, switch to the boot stack;
//! 4. `kmain(dtb_pa, kernel_pa, entry_ticks, entry_el)`; Rust then builds the real page tables.
//!
//! Secondary CPUs enter at `secondary_entry` (PSCI CPU_ON) with `x0` = physical address of a
//! [`SecondaryBoot`] block, reuse the identity map, and switch straight to the final TTBR1.
//! Spin-table CPUs (Apple, no PSCI) get no argument registers: they enter at `spin_entry`, which
//! loads `x0` from [`SPIN_MAILBOX`] and continues as above.

use core::arch::global_asm;
use core::cell::UnsafeCell;
use core::sync::atomic::AtomicU64;

use crate::arch::mmu;
use crate::mm::layout::DIRECT_MAP_BASE;

/// Boot stack of CPU 0 (becomes CPU 0's idle thread stack). 64 KiB aligned: the exception entry
/// stack-overflow check requires bit 15 of a valid SP to be 1, so only the upper 32 KiB is used.
#[repr(C, align(65536))]
pub struct BootStack(UnsafeCell<[u8; BOOT_STACK_SIZE]>);
pub const BOOT_STACK_SIZE: usize = 65536;

// SAFETY: only CPU 0 uses the boot stack, as its stack; it is never accessed as data.
unsafe impl Sync for BootStack {}

pub static BOOT_STACK: BootStack = BootStack(UnsafeCell::new([0; BOOT_STACK_SIZE]));

/// Four page-table pages: L0, shared L1 (identity + direct map), kernel L1, kernel L2.
#[repr(C, align(4096))]
pub struct BootPageTables(UnsafeCell<[u64; 4 * 512]>);

// SAFETY: written only by the boot CPU with the MMU off, read afterwards by the MMU only.
unsafe impl Sync for BootPageTables {}

#[unsafe(link_section = ".boot_pt")]
pub static BOOT_PT: BootPageTables = BootPageTables(UnsafeCell::new([0; 4 * 512]));

/// Handed to a secondary CPU through PSCI CPU_ON's context argument (physical address).
#[repr(C)]
pub struct SecondaryBoot {
    pub ttbr1: u64,
    pub stack_top: u64,
    pub percpu: u64,
    pub cpu_index: u64,
}

/// Physical address of the [`SecondaryBoot`] block for the one spin-table CPU being released
/// (those CPUs start with no argument registers). Written and cleaned to the point of coherency
/// before the release address is written; CPUs are released one at a time, each checking in
/// before the next.
pub static SPIN_MAILBOX: AtomicU64 = AtomicU64::new(0);

impl BootStack {
    pub fn top(&self) -> usize {
        self.0.get() as usize + BOOT_STACK_SIZE
    }
}

/// Physical address of the boot identity-map L0 table (valid after the kernel PA is known).
pub fn boot_idmap_root_pa() -> usize {
    crate::mm::kernel_virt_to_phys(BOOT_PT.0.get() as usize)
}

global_asm!(
    r#"
.section .text.head, "ax"
.global _start
_start:
    b       primary_entry
    .long   0
    .quad   0                       // text_offset
    .quad   __kernel_size           // image_size (includes .bss)
    .quad   0xa                     // flags: little endian, 4 KiB pages, place anywhere
    .quad   0
    .quad   0
    .quad   0
    .ascii  "ARM\x64"
    .long   0

.section .text.boot, "ax"
primary_entry:
    mrs     x20, cntvct_el0
    mrs     x22, CurrentEL
    lsr     x22, x22, #2            // exception level at entry
    mov     x19, x0                 // DTB physical address
    adrp    x21, _start             // MMU off: this is the physical load address
    bl      el2_to_el1
    msr     daifset, #0xf
    tst     x21, #0x1fffff          // the early 2 MiB kernel mapping needs 2 MiB alignment
    b.ne    boot_hang
    bl      boot_build_tables
    adrp    x0, {boot_pt}
    mov     x1, x0
    bl      mmu_enable
    ldr     x9, =primary_high
    br      x9

// Drop from EL2 to EL1h if we were entered at EL2 (e.g. QEMU virtualization=on). Preserves
// x19-x30 apart from lr semantics; clobbers x9-x10.
el2_to_el1:
    mrs     x9, CurrentEL
    lsr     x9, x9, #2
    cmp     x9, #2
    b.ne    2f
    mov     x9, #(1 << 31)          // HCR_EL2.RW: EL1 is AArch64; everything else off
    msr     hcr_el2, x9
    mov     x9, #3                  // CNTHCTL_EL2: EL1 may use the physical counter/timer
    msr     cnthctl_el2, x9
    msr     cntvoff_el2, xzr
    mrs     x9, id_aa64pfr0_el1     // GICv3 system register interface present?
    ubfx    x9, x9, #24, #4
    cbz     x9, 1f
    mrs     x9, icc_sre_el2
    orr     x9, x9, #0x1            // SRE
    orr     x9, x9, #0x8            // Enable: let EL1 use ICC_* system registers
    msr     icc_sre_el2, x9
    isb
    msr     ich_hcr_el2, xzr
1:  mov     x9, #0x33ff             // CPTR_EL2: do not trap FP/SIMD
    msr     cptr_el2, x9
    msr     hstr_el2, xzr
    mrs     x9, midr_el1
    msr     vpidr_el2, x9
    mrs     x9, mpidr_el1
    msr     vmpidr_el2, x9
    msr     vttbr_el2, xzr
    ldr     x9, ={sctlr_mmu_off}
    msr     sctlr_el1, x9
    mov     x9, #0x3c5              // EL1h, DAIF masked
    msr     spsr_el2, x9
    adr     x9, 2f
    msr     elr_el2, x9
    eret
2:  ret

// Build the early tables in .boot_pt. Inputs: x19 = DTB PA, x21 = kernel PA. Clobbers x0-x15.
boot_build_tables:
    adrp    x0, {boot_pt}
    add     x3, x0, #(4 * 4096)
    mrs     x4, ctr_el0             // x5 = smallest D-cache line
    ubfx    x4, x4, #16, #4
    mov     x5, #4
    lsl     x5, x5, x4
    // Discard any stale (possibly dirty) lines before writing with the MMU off.
    mov     x2, x0
1:  dc      ivac, x2
    add     x2, x2, x5
    cmp     x2, x3
    b.lo    1b
    dsb     sy
    mov     x2, x0
2:  stp     xzr, xzr, [x2], #16
    cmp     x2, x3
    b.lo    2b
    add     x1, x0, #4096           // L1 shared: identity (TTBR0) == direct map (TTBR1)
    add     x2, x0, #(2 * 4096)     // L1 kernel
    add     x3, x0, #(3 * 4096)     // L2 kernel
    ldr     x6, ={normal_block}
    // L0[kpa >> 39] -> L1 shared
    ubfx    x4, x21, #39, #9
    orr     x7, x1, #3
    str     x7, [x0, x4, lsl #3]
    // L1 shared: 1 GiB blocks for the kernel and the DTB
    ubfx    x4, x21, #30, #9
    lsr     x7, x21, #30
    lsl     x7, x7, #30
    orr     x7, x7, x6
    str     x7, [x1, x4, lsl #3]
    ubfx    x4, x19, #30, #9
    lsr     x7, x19, #30
    lsl     x7, x7, #30
    orr     x7, x7, x6
    str     x7, [x1, x4, lsl #3]
    // L1 shared[0]: device block for the earliest console (only if RAM does not live there)
    lsr     x7, x21, #30
    cbz     x7, 3f
    ldr     x7, ={device_block}
    str     x7, [x1]
3:  // L0[511] -> L1 kernel; L1 kernel[510] -> L2 kernel
    orr     x7, x2, #3
    str     x7, [x0, #(511 * 8)]
    orr     x7, x3, #3
    str     x7, [x2, #(510 * 8)]
    // L2 kernel[i] = kpa + i * 2 MiB, for the whole image including .bss
    ldr     x8, =__kernel_size
    ldr     x9, =0x1fffff
    add     x8, x8, x9
    lsr     x8, x8, #21
    mov     x4, #0
    orr     x7, x21, x6
4:  str     x7, [x3, x4, lsl #3]
    add     x7, x7, #0x200000
    add     x4, x4, #1
    cmp     x4, x8
    b.lo    4b
    // Make the tables visible to the (cacheable) table walker.
    dsb     sy
    adrp    x2, {boot_pt}
    add     x3, x2, #(4 * 4096)
5:  dc      ivac, x2
    add     x2, x2, x5
    cmp     x2, x3
    b.lo    5b
    dsb     sy
    isb
    ret

// x0 = TTBR0, x1 = TTBR1. Programs MAIR/TCR/SCTLR and turns the MMU on. Clobbers x9-x12.
.global mmu_enable
mmu_enable:
    ldr     x9, ={mair}
    msr     mair_el1, x9
    ldr     x10, ={tcr}
    mrs     x9, id_aa64mmfr0_el1
    and     x11, x9, #0xf           // PARange, capped at 48 bits
    mov     x12, #5
    cmp     x11, x12
    csel    x11, x11, x12, ls
    bfi     x10, x11, #32, #3       // TCR.IPS
    ubfx    x11, x9, #4, #4         // ASIDBits == 0b0010 -> 16-bit ASIDs
    cmp     x11, #2
    b.ne    1f
    orr     x10, x10, #(1 << 36)    // TCR.AS
1:  msr     tcr_el1, x10
    msr     ttbr0_el1, x0
    msr     ttbr1_el1, x1
    mov     x9, #(3 << 20)          // CPACR_EL1.FPEN: no FP/SIMD traps (user threads use FP)
    msr     cpacr_el1, x9
    isb
    tlbi    vmalle1
    dsb     nsh
    isb
    ldr     x9, ={sctlr}
    msr     sctlr_el1, x9
    isb
    ic      iallu
    dsb     nsh
    isb
    ret

boot_hang:
    wfe
    b       boot_hang

.global spin_entry
spin_entry:
    adrp    x1, {spin_mailbox}      // MMU off: PC-relative gives the physical address
    ldr     x0, [x1, :lo12:{spin_mailbox}]
    // falls through
.global secondary_entry
secondary_entry:
    mov     x19, x0                 // SecondaryBoot PA
    bl      el2_to_el1
    msr     daifset, #0xf
    ldr     x1, [x19]               // final TTBR1 (cleaned to PoC by the boot CPU)
    adrp    x0, {boot_pt}           // identity map for the switch-over
    bl      mmu_enable
    ldr     x9, =secondary_high
    br      x9

.ltorg

.section .text, "ax"
primary_high:
    adrp    x0, __bss_start
    add     x0, x0, :lo12:__bss_start
    adrp    x1, __bss_end
    add     x1, x1, :lo12:__bss_end
1:  cmp     x0, x1
    b.hs    2f
    stp     xzr, xzr, [x0], #16
    b       1b
2:  adrp    x0, {boot_stack}
    add     x0, x0, :lo12:{boot_stack}
    add     x0, x0, #{boot_stack_size}
    mov     sp, x0
    adrp    x0, exception_vectors
    add     x0, x0, :lo12:exception_vectors
    msr     vbar_el1, x0
    mrs     x9, id_aa64mmfr1_el1    // PAN implemented (ARMv8.1+)?
    ubfx    x9, x9, #20, #4
    cbz     x9, 7f
    mrs     x9, sctlr_el1
    bic     x9, x9, #(1 << 23)      // SPAN = 0: every exception to EL1 sets PSTATE.PAN
    msr     sctlr_el1, x9
    .inst   0xd500419f              // msr pan, #1 (the kernel runs with PAN set)
7:  mrs     x9, id_aa64mmfr2_el1    // UAO implemented (ARMv8.2+)?
    ubfx    x9, x9, #4, #4
    cbz     x9, 8f
    .inst   0xd500407f              // msr uao, #0: LDTR/STTR (user copies) stay unprivileged
8:
    adrp    x0, {cpus}
    add     x0, x0, :lo12:{cpus}
    msr     tpidr_el1, x0
    isb
    mov     x0, x19
    mov     x1, x21
    mov     x2, x20
    mov     x3, x22
    bl      kmain
    b       boot_hang

secondary_high:
    ldr     x9, ={direct_map}
    add     x19, x19, x9            // SecondaryBoot through the direct map
    ldr     x9, [x19, #8]
    mov     sp, x9
    ldr     x9, [x19, #16]
    msr     tpidr_el1, x9
    adrp    x0, exception_vectors
    add     x0, x0, :lo12:exception_vectors
    msr     vbar_el1, x0
    mrs     x9, id_aa64mmfr1_el1    // PAN implemented (ARMv8.1+)?
    ubfx    x9, x9, #20, #4
    cbz     x9, 7f
    mrs     x9, sctlr_el1
    bic     x9, x9, #(1 << 23)      // SPAN = 0: every exception to EL1 sets PSTATE.PAN
    msr     sctlr_el1, x9
    .inst   0xd500419f              // msr pan, #1 (the kernel runs with PAN set)
7:  mrs     x9, id_aa64mmfr2_el1    // UAO implemented (ARMv8.2+)?
    ubfx    x9, x9, #4, #4
    cbz     x9, 8f
    .inst   0xd500407f              // msr uao, #0: LDTR/STTR (user copies) stay unprivileged
8:
    isb
    ldr     x0, [x19, #24]
    bl      secondary_main
    b       boot_hang
"#,
    boot_pt = sym BOOT_PT,
    spin_mailbox = sym SPIN_MAILBOX,
    boot_stack = sym BOOT_STACK,
    boot_stack_size = const BOOT_STACK_SIZE,
    cpus = sym crate::percpu::CPUS,
    sctlr_mmu_off = const mmu::SCTLR_MMU_OFF,
    sctlr = const mmu::SCTLR_VALUE,
    mair = const mmu::MAIR_VALUE,
    tcr = const mmu::TCR_BASE,
    normal_block = const mmu::BOOT_NORMAL_BLOCK,
    device_block = const mmu::BOOT_DEVICE_BLOCK,
    direct_map = const DIRECT_MAP_BASE,
);
