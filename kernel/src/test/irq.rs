//! Interrupt controller self-tests.

use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;

use crate::arch::gic;
use crate::dtb::Trigger;
use crate::sync::Event;
use crate::{irq, ktest, percpu, sched};

static EVENT: Event = Event::new();
static HANDLED_ON: AtomicUsize = AtomicUsize::new(usize::MAX);

fn handler(_intid: u32, ctx: usize) {
    HANDLED_ON.store(percpu::id(), Ordering::Relaxed);
    // SAFETY: `ctx` is the address of the static EVENT passed at registration.
    unsafe { &*(ctx as *const Event) }.set();
}

ktest!(
    fn spi_register_trigger_route() {
        let g = gic::get();
        let intid = g.num_irqs() - 1; // highest SPI: never used by QEMU virt devices
        irq::register(intid, handler, &EVENT as *const Event as usize).expect("register");
        assert_eq!(
            irq::register(intid, handler, 0),
            Err(irq::IrqError::AlreadyRegistered)
        );
        irq::set_trigger(intid, Trigger::Edge);
        irq::enable(intid);
        for cpu in percpu::online_cpus().map(|c| c.id()) {
            EVENT.reset();
            irq::set_affinity(intid, cpu);
            g.set_pending(intid);
            assert!(
                EVENT.wait_timeout(Duration::from_millis(500)),
                "SPI {intid} not delivered to cpu{cpu}"
            );
            assert_eq!(
                HANDLED_ON.load(Ordering::Relaxed),
                cpu,
                "SPI handled on the wrong CPU"
            );
        }
        irq::set_affinity(intid, 0);
        irq::unregister(intid);
        sched::yield_now();
    }
);
