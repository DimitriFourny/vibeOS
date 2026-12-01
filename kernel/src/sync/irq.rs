//! Local IRQ masking. Restoring IRQs to "enabled" is the kernel's preemption point: if a wakeup
//! asked this CPU to reschedule while IRQs were masked, the switch happens right here.

use crate::arch::cpu;

/// Masks IRQs on the local CPU until dropped (nests correctly).
pub struct IrqGuard(u64);

impl IrqGuard {
    #[inline]
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        IrqGuard(cpu::irq_save())
    }
}

impl Drop for IrqGuard {
    #[inline]
    fn drop(&mut self) {
        restore(self.0);
    }
}

/// Restores a DAIF value saved by [`cpu::irq_save`]. When this re-enables IRQs and a reschedule
/// is pending on this CPU, the scheduler runs first (with IRQs still masked).
#[inline]
pub fn restore(saved: u64) {
    if !cpu::daif_irqs_masked(saved) {
        crate::sched::preempt_point_irqs_off();
    }
    cpu::daif_write(saved);
}
