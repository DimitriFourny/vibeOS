//! Kernel thread context switch.
//!
//! Only callee-saved state is switched here (the switch is a function call); caller-saved and
//! exception state already lives on the thread's own stack. FP/SIMD state is NOT switched: the
//! kernel is soft-float. User threads must save/restore it around switches (process work).

use core::arch::global_asm;

/// Callee-saved registers of a switched-out thread. Layout shared with `cpu_switch_to`.
#[repr(C)]
#[derive(Default, Debug)]
pub struct Context {
    /// x19..x28
    pub x19_x28: [u64; 10],
    pub fp: u64,
    pub lr: u64,
    pub sp: u64,
    /// User TLS register, switched with the thread.
    pub tpidr_el0: u64,
}

impl Context {
    /// Context for a new thread: starts in `thread_trampoline`, which calls
    /// `thread_start(arg0, arg1)` on the given stack.
    pub fn new_thread(stack_top: usize, arg0: usize, arg1: usize) -> Self {
        let mut c = Self::default();
        c.x19_x28[0] = arg0 as u64;
        c.x19_x28[1] = arg1 as u64;
        c.lr = thread_trampoline as *const () as u64;
        c.sp = stack_top as u64;
        c
    }
}

global_asm!(
    r#"
.section .text
.global cpu_switch_to
cpu_switch_to:
    mov     x9, sp
    mrs     x10, tpidr_el0
    stp     x19, x20, [x0, #0]
    stp     x21, x22, [x0, #16]
    stp     x23, x24, [x0, #32]
    stp     x25, x26, [x0, #48]
    stp     x27, x28, [x0, #64]
    stp     x29, x30, [x0, #80]
    stp     x9, x10, [x0, #96]
    ldp     x19, x20, [x1, #0]
    ldp     x21, x22, [x1, #16]
    ldp     x23, x24, [x1, #32]
    ldp     x25, x26, [x1, #48]
    ldp     x27, x28, [x1, #64]
    ldp     x29, x30, [x1, #80]
    ldp     x9, x10, [x1, #96]
    mov     sp, x9
    msr     tpidr_el0, x10
    ret

.global thread_trampoline
thread_trampoline:
    mov     x0, x19
    mov     x1, x20
    mov     x29, #0                 // terminate frame-pointer chains
    mov     x30, #0
    bl      thread_start
    brk     #0
"#
);

unsafe extern "C" {
    fn cpu_switch_to(prev: *mut Context, next: *const Context);
    fn thread_trampoline();
}

/// Saves the current callee-saved state into `prev` and resumes `next`.
///
/// # Safety
/// IRQs must be masked; `prev` must be the running thread's context and `next` a context that
/// was saved by this function or built with [`Context::new_thread`], whose stack is still alive.
#[inline(always)]
pub unsafe fn switch(prev: *mut Context, next: *const Context) {
    // SAFETY: guaranteed by the caller.
    unsafe { cpu_switch_to(prev, next) }
}
