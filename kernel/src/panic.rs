//! Panic handler: report, stop the other CPUs, power off.

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::arch::{cpu, psci};
use crate::console::panic_write;
use crate::irq::{self, Ipi};
use crate::percpu;

const NONE: usize = usize::MAX;
static PANIC_CPU: AtomicUsize = AtomicUsize::new(NONE);

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    cpu::irq_disable();
    let me = percpu::id();
    if let Err(owner) = PANIC_CPU.compare_exchange(NONE, me, Ordering::AcqRel, Ordering::Acquire) {
        if owner == me {
            panic_write(format_args!(
                "\nnested panic: {}\nVIBEOS-PANIC\n",
                info.message()
            ));
            psci::system_off();
        }
        // Another CPU is already reporting; get out of its way.
        cpu::halt();
    }
    if crate::arch::gic::try_get().is_some() {
        for c in percpu::online_cpus().filter(|c| c.id() != me) {
            irq::send_ipi(c.id(), Ipi::Stop);
        }
    }
    panic_write(format_args!("\n!!! KERNEL PANIC on cpu{me}"));
    if let Some(loc) = info.location() {
        panic_write(format_args!(
            " at {}:{}:{}",
            loc.file(),
            loc.line(),
            loc.column()
        ));
    }
    panic_write(format_args!("\n{}\n", info.message()));
    crate::test::on_panic();
    panic_write(format_args!("VIBEOS-PANIC\n"));
    psci::system_off()
}
