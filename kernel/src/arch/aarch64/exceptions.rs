//! EL1 exception vectors and the [`TrapFrame`].
//!
//! Every exception saves a full `TrapFrame` on the current kernel stack (for exceptions from EL0
//! that is the top of the thread's kernel stack, so a user thread's saved user state always sits
//! at `kstack_top - size_of::<TrapFrame>()`).
//!
//! Routing:
//! * EL1 sync  -> [`el1_sync`]: kernel faults are fatal (register dump + panic).
//! * EL1 IRQ   -> GIC dispatch, then preemption check.
//! * EL0 sync  -> SVC goes to `crate::syscall::dispatch`, everything else to
//!   `crate::proc::user_fault` (both stubs owned by the process/syscall work).
//! * EL0 IRQ   -> GIC dispatch, preemption check, `crate::proc::return_to_user_hook`.
//! * EL0 SError -> the process is killed, unless the syndrome says the error is
//!   uncontainable (then fatal).
//! * Anything else (FIQ — masked at EL0 as in the kernel, nothing routes FIQs —, EL1 SError,
//!   SP_EL0 vectors, AArch32) -> fatal.
//!
//! Kernel stack overflow: stacks are 64 KiB aligned slots whose upper 32 KiB is the stack and
//! lower 32 KiB an unmapped guard, so every valid kernel SP has bit 15 set. EL1 entries test it
//! before touching memory and switch to a per-CPU overflow stack otherwise.

use core::arch::global_asm;
use core::fmt;

/// Register state saved on exception entry. Layout is shared with the assembly below.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct TrapFrame {
    /// x0..x30 (x30 = lr).
    pub x: [u64; 31],
    /// SP_EL0: the user stack pointer for exceptions from EL0.
    pub sp_el0: u64,
    /// Return address (ELR_EL1).
    pub elr: u64,
    /// Saved PSTATE (SPSR_EL1). Its M field tells which EL/stack the exception came from.
    pub spsr: u64,
    /// Syndrome and fault address at entry (informational; not restored).
    pub esr: u64,
    pub far: u64,
}

pub const TRAP_FRAME_SIZE: usize = core::mem::size_of::<TrapFrame>();
const _: () = assert!(TRAP_FRAME_SIZE == 288 && TRAP_FRAME_SIZE.is_multiple_of(16));

/// SPSR value for entering EL0t (AArch64): IRQs and SErrors unmasked, FIQs masked (nothing
/// routes FIQs to us; EL0 cannot unmask them since `SCTLR_EL1.UMA` is clear).
pub const SPSR_EL0T: u64 = 1 << 6;

impl TrapFrame {
    /// Builds a frame that `return_to_user` turns into a jump to `entry` at EL0 with stack `sp`
    /// and `x0 = arg`.
    pub fn new_user(entry: u64, sp: u64, arg: u64) -> Self {
        // Data-independent timing for user code where the CPU has it (crypto in userspace
        // relies on it for the multiply instructions); the thread keeps it across exceptions.
        let dit = if super::cpu::dit_on() {
            super::cpu::PSTATE_DIT
        } else {
            0
        };
        let fiq_mask = if super::cpu::fiq_enabled() {
            0
        } else {
            SPSR_EL0T
        };
        let mut tf = Self {
            elr: entry,
            sp_el0: sp,
            spsr: fiq_mask | dit,
            ..Default::default()
        };
        tf.x[0] = arg;
        tf
    }

    /// True if the exception was taken from EL0.
    pub fn is_from_user(&self) -> bool {
        self.spsr & 0xf == 0
    }
}

/// Exception classes (ESR_EL1.EC) we decode.
pub mod ec {
    pub const UNKNOWN: u64 = 0x00;
    pub const WFX: u64 = 0x01;
    pub const FP_ACCESS: u64 = 0x07;
    pub const ILLEGAL_STATE: u64 = 0x0e;
    pub const SVC64: u64 = 0x15;
    pub const SYSREG: u64 = 0x18;
    pub const IABT_LOWER: u64 = 0x20;
    pub const IABT_SAME: u64 = 0x21;
    pub const PC_ALIGN: u64 = 0x22;
    pub const DABT_LOWER: u64 = 0x24;
    pub const DABT_SAME: u64 = 0x25;
    pub const SP_ALIGN: u64 = 0x26;
    pub const SERROR: u64 = 0x2f;
    pub const BRK64: u64 = 0x3c;
}

pub fn ec_name(ec: u64) -> &'static str {
    match ec {
        ec::UNKNOWN => "unknown/undefined instruction",
        ec::WFX => "WFI/WFE trap",
        ec::FP_ACCESS => "FP/SIMD access trap",
        ec::ILLEGAL_STATE => "illegal execution state",
        ec::SVC64 => "SVC (AArch64)",
        ec::SYSREG => "MSR/MRS trap",
        ec::IABT_LOWER => "instruction abort from EL0",
        ec::IABT_SAME => "instruction abort from EL1",
        ec::PC_ALIGN => "PC alignment fault",
        ec::DABT_LOWER => "data abort from EL0",
        ec::DABT_SAME => "data abort from EL1",
        ec::SP_ALIGN => "SP alignment fault",
        ec::SERROR => "SError",
        ec::BRK64 => "BRK instruction",
        _ => "?",
    }
}

/// Decoded abort information for data/instruction aborts.
#[derive(Clone, Copy, Debug)]
pub struct FaultInfo {
    pub ec: u64,
    pub addr: u64,
    pub write: bool,
    /// Fault status code (DFSC/IFSC): 0b0001xx translation, 0b0010xx access flag,
    /// 0b0011xx permission; low 2 bits = level.
    pub status: u64,
}

impl FaultInfo {
    pub fn from_frame(tf: &TrapFrame) -> Self {
        let ec = tf.esr >> 26;
        let iss = tf.esr & 0x1ff_ffff;
        let is_data = ec == ec::DABT_LOWER || ec == ec::DABT_SAME;
        Self {
            ec,
            addr: tf.far,
            write: is_data && iss & (1 << 6) != 0,
            status: iss & 0x3f,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self.status >> 2 {
            0b0001 => "translation",
            0b0010 => "access flag",
            0b0011 => "permission",
            0b0000 => "address size",
            _ => "other",
        }
    }
}

impl fmt::Display for TrapFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ec = self.esr >> 26;
        writeln!(
            f,
            "  ESR {:#018x} (EC {:#04x}: {})",
            self.esr,
            ec,
            ec_name(ec)
        )?;
        writeln!(
            f,
            "  ELR {:#018x}  FAR {:#018x}  SPSR {:#010x}",
            self.elr, self.far, self.spsr
        )?;
        let sp = if self.is_from_user() {
            self.sp_el0
        } else {
            self as *const _ as u64 + TRAP_FRAME_SIZE as u64
        };
        for i in (0..30).step_by(3) {
            writeln!(
                f,
                "  x{:<2} {:#018x}  x{:<2} {:#018x}  x{:<2} {:#018x}",
                i,
                self.x[i],
                i + 1,
                self.x[i + 1],
                i + 2,
                self.x[i + 2]
            )?;
        }
        write!(
            f,
            "  x30 {:#018x}  sp  {:#018x}  sp_el0 {:#018x}",
            self.x[30], sp, self.sp_el0
        )
    }
}

global_asm!(
    r#"
.macro SAVE_REGS
    stp     x0, x1, [sp, #0]
    stp     x2, x3, [sp, #16]
    stp     x4, x5, [sp, #32]
    stp     x6, x7, [sp, #48]
    stp     x8, x9, [sp, #64]
    stp     x10, x11, [sp, #80]
    stp     x12, x13, [sp, #96]
    stp     x14, x15, [sp, #112]
    stp     x16, x17, [sp, #128]
    stp     x18, x19, [sp, #144]
    stp     x20, x21, [sp, #160]
    stp     x22, x23, [sp, #176]
    stp     x24, x25, [sp, #192]
    stp     x26, x27, [sp, #208]
    stp     x28, x29, [sp, #224]
    mrs     x9, sp_el0
    stp     x30, x9, [sp, #240]
    mrs     x10, elr_el1
    mrs     x11, spsr_el1
    stp     x10, x11, [sp, #256]
    mrs     x12, esr_el1
    mrs     x13, far_el1
    stp     x12, x13, [sp, #272]
.endm

// Entry from EL1 with SP_EL1: overflow check before the first store.
.macro KERNEL_ENTRY handler
    sub     sp, sp, #{frame}
    add     sp, sp, x0              // sp = sp' + x0
    sub     x0, sp, x0              // x0 = sp'
    tbz     x0, #15, el1_stack_overflow
    sub     x0, sp, x0              // x0 = original x0
    sub     sp, sp, x0              // sp = sp'
    SAVE_REGS
    mov     x0, sp
    bl      \handler
    b       exception_return
.endm

// Entry from EL0: SP_EL1 is the top of the thread's kernel stack.
.macro USER_ENTRY handler
    sub     sp, sp, #{frame}
    SAVE_REGS
    mov     x0, sp
    bl      \handler
    b       exception_return
.endm

.macro UNEXPECTED_ENTRY kind
    sub     sp, sp, #{frame}
    SAVE_REGS
    mov     x0, sp
    mov     x1, #\kind
    bl      exception_unexpected
    b       exception_return
.endm

.section .text
.balign 2048
.global exception_vectors
exception_vectors:
    .balign 128
    b       v_sp0_sync
    .balign 128
    b       v_sp0_irq
    .balign 128
    b       v_sp0_fiq
    .balign 128
    b       v_sp0_serror
    .balign 128
    b       v_el1_sync
    .balign 128
    b       v_el1_irq
    .balign 128
    b       v_el1_fiq
    .balign 128
    b       v_el1_serror
    .balign 128
    b       v_el0_sync
    .balign 128
    b       v_el0_irq
    .balign 128
    b       v_el0_fiq
    .balign 128
    b       v_el0_serror
    .balign 128
    b       v_el0_32
    .balign 128
    b       v_el0_32
    .balign 128
    b       v_el0_32
    .balign 128
    b       v_el0_32

v_sp0_sync:     UNEXPECTED_ENTRY 0
v_sp0_irq:      UNEXPECTED_ENTRY 1
v_sp0_fiq:      UNEXPECTED_ENTRY 2
v_sp0_serror:   UNEXPECTED_ENTRY 3
v_el1_sync:     KERNEL_ENTRY el1_sync
v_el1_irq:      KERNEL_ENTRY el1_irq
v_el1_fiq:      KERNEL_ENTRY el1_fiq
v_el1_serror:   UNEXPECTED_ENTRY 7
v_el0_sync:     USER_ENTRY el0_sync
v_el0_irq:      USER_ENTRY el0_irq
v_el0_fiq:      USER_ENTRY el0_fiq
v_el0_serror:   USER_ENTRY el0_serror
v_el0_32:       UNEXPECTED_ENTRY 12

.global exception_return
exception_return:
    ldp     x10, x11, [sp, #256]
    msr     elr_el1, x10
    msr     spsr_el1, x11
    ldp     x30, x9, [sp, #240]
    msr     sp_el0, x9
    ldp     x0, x1, [sp, #0]
    ldp     x2, x3, [sp, #16]
    ldp     x4, x5, [sp, #32]
    ldp     x6, x7, [sp, #48]
    ldp     x8, x9, [sp, #64]
    ldp     x10, x11, [sp, #80]
    ldp     x12, x13, [sp, #96]
    ldp     x14, x15, [sp, #112]
    ldp     x16, x17, [sp, #128]
    ldp     x18, x19, [sp, #144]
    ldp     x20, x21, [sp, #160]
    ldp     x22, x23, [sp, #176]
    ldp     x24, x25, [sp, #192]
    ldp     x26, x27, [sp, #208]
    ldp     x28, x29, [sp, #224]
    add     sp, sp, #{frame}
    eret

el1_stack_overflow:
    mrs     x0, tpidr_el1
    ldr     x0, [x0]                // PerCpu.overflow_stack_top
    mov     sp, x0
    sub     sp, sp, #{frame}
    SAVE_REGS
    mov     x0, sp
    bl      el1_stack_overflow_handler
1:  wfe
    b       1b

// return_to_user(frame): x0 = TrapFrame at the top of the current kernel stack.
.global return_to_user_asm
return_to_user_asm:
    msr     daifset, #0xf
    mov     sp, x0
    b       exception_return
"#,
    frame = const TRAP_FRAME_SIZE,
);

unsafe extern "C" {
    fn return_to_user_asm(tf: *const TrapFrame) -> !;
}

/// Restores `tf` and `eret`s to EL0.
///
/// # Safety
/// `tf` must live at the very top of the current thread's kernel stack (the next exception from
/// EL0 will reuse that memory) and describe a valid EL0 context (`spsr` EL0t, mapped `elr`).
pub unsafe fn return_to_user(tf: *const TrapFrame) -> ! {
    // SAFETY: guaranteed by the caller.
    unsafe { return_to_user_asm(tf) }
}

#[unsafe(no_mangle)]
extern "C" fn el1_sync(tf: &mut TrapFrame) {
    let info = FaultInfo::from_frame(tf);
    let ec = info.ec;
    if (ec == ec::DABT_SAME || ec == ec::IABT_SAME) && crate::proc::kernel_fault_fixup(tf, &info) {
        return;
    }
    if ec == ec::DABT_SAME || ec == ec::IABT_SAME {
        panic!(
            "kernel {} fault ({}, {}) at {:#x}, pc {:#x}\n{}",
            if ec == ec::DABT_SAME {
                "data"
            } else {
                "instruction"
            },
            info.kind(),
            if info.write { "write" } else { "read" },
            info.addr,
            tf.elr,
            tf
        );
    }
    panic!("unhandled kernel exception: {}\n{}", ec_name(ec), tf);
}

#[unsafe(no_mangle)]
extern "C" fn el1_irq(_tf: &mut TrapFrame) {
    crate::irq::dispatch();
    crate::sched::preempt_from_irq();
}

#[unsafe(no_mangle)]
extern "C" fn el1_fiq(tf: &mut TrapFrame) {
    if super::cpu::fiq_enabled() {
        // The timer FIQ is an interrupt like any other for the scheduler's accounting.
        crate::sched::irq_enter();
        crate::time::timer::handle_fiq();
        crate::sched::irq_exit();
        crate::sched::preempt_from_irq();
    } else {
        exception_unexpected(tf, 6);
    }
}

#[unsafe(no_mangle)]
extern "C" fn el0_sync(tf: &mut TrapFrame) {
    let ec = tf.esr >> 26;
    if ec == ec::SVC64 {
        super::cpu::irq_enable();
        crate::syscall::dispatch(tf);
    } else {
        let info = FaultInfo::from_frame(tf);
        crate::proc::user_fault(tf, &info);
    }
    super::cpu::irq_disable();
    crate::sched::preempt_from_irq();
    crate::proc::return_to_user_hook(tf);
}

#[unsafe(no_mangle)]
extern "C" fn el0_irq(tf: &mut TrapFrame) {
    crate::irq::dispatch();
    crate::sched::preempt_from_irq();
    crate::proc::return_to_user_hook(tf);
}

#[unsafe(no_mangle)]
extern "C" fn el0_fiq(tf: &mut TrapFrame) {
    if super::cpu::fiq_enabled() {
        // The timer FIQ is an interrupt like any other for the scheduler's accounting.
        crate::sched::irq_enter();
        crate::time::timer::handle_fiq();
        crate::sched::irq_exit();
        crate::sched::preempt_from_irq();
        crate::proc::return_to_user_hook(tf);
    } else {
        exception_unexpected(tf, 10);
    }
}

/// An SError while EL0 ran: blame the process (kill it) unless the RAS syndrome says the error
/// is uncontainable (`IDS == 0`, `AET == UC`), in which case nothing can be trusted any more.
#[unsafe(no_mangle)]
extern "C" fn el0_serror(tf: &mut TrapFrame) {
    let iss = tf.esr & 0x1ff_ffff;
    let ids = iss & (1 << 24) != 0;
    let aet = (iss >> 10) & 0b111;
    if !ids && aet == 0 && iss & 0x3f == 0b01_0001 {
        panic!("uncontainable SError from EL0\n{}", tf);
    }
    crate::proc::user_serror(tf);
    crate::sched::preempt_from_irq();
    crate::proc::return_to_user_hook(tf);
}

#[unsafe(no_mangle)]
extern "C" fn exception_unexpected(tf: &mut TrapFrame, kind: u64) {
    const NAMES: [&str; 13] = [
        "EL1t sync",
        "EL1t IRQ",
        "EL1t FIQ",
        "EL1t SError",
        "EL1h sync",
        "EL1h IRQ",
        "EL1h FIQ",
        "EL1h SError",
        "EL0 sync",
        "EL0 IRQ",
        "EL0 FIQ",
        "EL0 SError",
        "AArch32 EL0",
    ];
    let name = NAMES.get(kind as usize).copied().unwrap_or("?");
    panic!("unexpected exception: {}\n{}", name, tf);
}

#[unsafe(no_mangle)]
extern "C" fn el1_stack_overflow_handler(tf: &mut TrapFrame) -> ! {
    panic!(
        "kernel stack overflow (FAR {:#x}, pc {:#x})\n{}",
        tf.far, tf.elr, tf
    );
}
