//! FP/SIMD register file save/restore for user threads.
//!
//! The kernel is built soft-float and never touches FP/SIMD registers, so the registers keep
//! the state of the last *user* thread that ran on a CPU while kernel code runs. The scheduler
//! saves a user thread's registers when it is switched out and restores them only when a
//! different user thread runs next on that CPU, or when the thread last ran on another CPU
//! (it migrated: this CPU's registers are stale). Kernel threads pay nothing.

use core::arch::global_asm;

/// V0..V31, FPCR, FPSR (528 bytes).
#[repr(C, align(16))]
pub struct FpState {
    pub v: [u128; 32],
    pub fpcr: u64,
    pub fpsr: u64,
}

impl FpState {
    pub const fn new() -> Self {
        Self {
            v: [0; 32],
            fpcr: 0,
            fpsr: 0,
        }
    }
}

impl Default for FpState {
    fn default() -> Self {
        Self::new()
    }
}

const _: () = assert!(core::mem::size_of::<FpState>() == 528);

global_asm!(
    r#"
.arch_extension fp
.arch_extension simd
.section .text
.global fpu_save_asm
fpu_save_asm:
    stp     q0, q1, [x0, #0]
    stp     q2, q3, [x0, #32]
    stp     q4, q5, [x0, #64]
    stp     q6, q7, [x0, #96]
    stp     q8, q9, [x0, #128]
    stp     q10, q11, [x0, #160]
    stp     q12, q13, [x0, #192]
    stp     q14, q15, [x0, #224]
    stp     q16, q17, [x0, #256]
    stp     q18, q19, [x0, #288]
    stp     q20, q21, [x0, #320]
    stp     q22, q23, [x0, #352]
    stp     q24, q25, [x0, #384]
    stp     q26, q27, [x0, #416]
    stp     q28, q29, [x0, #448]
    stp     q30, q31, [x0, #480]
    mrs     x1, fpcr
    mrs     x2, fpsr
    str     x1, [x0, #512]
    str     x2, [x0, #520]
    ret

.global fpu_restore_asm
fpu_restore_asm:
    ldp     q0, q1, [x0, #0]
    ldp     q2, q3, [x0, #32]
    ldp     q4, q5, [x0, #64]
    ldp     q6, q7, [x0, #96]
    ldp     q8, q9, [x0, #128]
    ldp     q10, q11, [x0, #160]
    ldp     q12, q13, [x0, #192]
    ldp     q14, q15, [x0, #224]
    ldp     q16, q17, [x0, #256]
    ldp     q18, q19, [x0, #288]
    ldp     q20, q21, [x0, #320]
    ldp     q22, q23, [x0, #352]
    ldp     q24, q25, [x0, #384]
    ldp     q26, q27, [x0, #416]
    ldp     q28, q29, [x0, #448]
    ldp     q30, q31, [x0, #480]
    ldr     x1, [x0, #512]
    ldr     x2, [x0, #520]
    msr     fpcr, x1
    msr     fpsr, x2
    ret
"#
);

unsafe extern "C" {
    fn fpu_save_asm(state: *mut FpState);
    fn fpu_restore_asm(state: *const FpState);
}

/// Stores this CPU's FP/SIMD registers into `state`.
///
/// # Safety
/// `state` must be valid for writes and not accessed concurrently.
#[inline]
pub unsafe fn save(state: *mut FpState) {
    // SAFETY: guaranteed by the caller; the routine only writes 528 bytes at `state`.
    unsafe { fpu_save_asm(state) }
}

/// Loads this CPU's FP/SIMD registers from `state`.
///
/// # Safety
/// `state` must be valid for reads and not written concurrently.
#[inline]
pub unsafe fn restore(state: *const FpState) {
    // SAFETY: guaranteed by the caller; the routine only reads 528 bytes at `state`.
    unsafe { fpu_restore_asm(state) }
}
