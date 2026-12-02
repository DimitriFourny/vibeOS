//! Local IRQ masking. Restoring IRQs to "enabled" is the kernel's preemption point: if a wakeup
//! asked this CPU to reschedule while IRQs were masked, the switch happens right here.

use crate::arch::cpu;

/// Masks IRQs on the local CPU until dropped (nests correctly).
pub struct IrqGuard(u64, Mark);

impl IrqGuard {
    #[inline]
    #[cfg_attr(feature = "selftest", track_caller)]
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        let saved = cpu::irq_save();
        IrqGuard(saved, Mark::now(saved))
    }
}

impl Drop for IrqGuard {
    #[inline]
    fn drop(&mut self) {
        restore_marked(self.0, self.1);
    }
}

/// Where and when a guard masked IRQs, for the self-test watchdog ([`super::irqwatch`]);
/// nothing in other builds.
#[derive(Clone, Copy)]
pub struct Mark(#[cfg(feature = "selftest")] super::irqwatch::Mark);

impl Mark {
    /// The mark of a section whose guard just saved `saved` (and masked IRQs).
    #[inline]
    #[cfg_attr(feature = "selftest", track_caller)]
    pub fn now(saved: u64) -> Self {
        let _ = saved;
        Mark(
            #[cfg(feature = "selftest")]
            super::irqwatch::Mark::now(!cpu::daif_irqs_masked(saved)),
        )
    }
}

/// [`restore`] ending a section begun at `mark`: when this re-enables IRQs, self-test builds
/// measure how long they were masked.
#[inline]
pub fn restore_marked(saved: u64, mark: Mark) {
    #[cfg(feature = "selftest")]
    if !cpu::daif_irqs_masked(saved) {
        super::irqwatch::ended(mark.0);
    }
    #[cfg(not(feature = "selftest"))]
    let _ = mark;
    restore(saved);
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
