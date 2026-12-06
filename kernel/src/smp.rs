//! Secondary CPU bring-up through PSCI CPU_ON, or the arm64 spin-table method (Apple SoCs).
//!
//! Each secondary enters `secondary_entry` (boot.rs) with the MMU off, switches to the final
//! kernel page tables, then runs [`secondary_main`]: GIC CPU interface, timer, idle thread.
//! Spin-table CPUs have no argument registers: they enter `spin_entry` and read their boot block
//! from `SPIN_MAILBOX` (one CPU at a time). Disable with the `nosmp` boot argument.

use alloc::boxed::Box;
use core::sync::atomic::Ordering;
use core::time::Duration;

use crate::arch::boot::{SPIN_MAILBOX, SecondaryBoot};
use crate::arch::{cpu, mmu, psci};
use crate::mm::kstack::KernelStack;
use crate::mm::{self, layout::DIRECT_MAP_BASE, vm};
use crate::percpu::{self, MAX_CPUS};
use crate::sync::{Semaphore, SpinLock};
use crate::{bootargs, dtb, info, irq, sched, time, warn};

unsafe extern "C" {
    fn secondary_entry();
    fn spin_entry();
}

/// Stack handed to each secondary (becomes its idle thread's stack).
static STACKS: SpinLock<[Option<KernelStack>; MAX_CPUS]> =
    SpinLock::new([const { None }; MAX_CPUS]);
static ONLINE_SIGNAL: Semaphore = Semaphore::new(0);

pub fn init() {
    if bootargs::has("nosmp") {
        return;
    }
    let fdt = dtb::get();
    let Some(cpus) = fdt.find_path("/cpus") else {
        return;
    };
    let me = cpu::mpidr_affinity(cpu::mpidr());
    let mut index = 1;
    for node in cpus
        .children()
        .filter(|n| n.prop_str("device_type") == Some("cpu"))
    {
        let Some((mpidr, _)) = node.reg().next() else {
            continue;
        };
        if mpidr == me {
            continue;
        }
        if index >= MAX_CPUS {
            warn!("smp: more than {} CPUs, ignoring the rest", MAX_CPUS);
            break;
        }
        let method = match node.prop_str("enable-method") {
            Some("psci") => Method::Psci,
            Some("spin-table") => match node.prop_u64("cpu-release-addr") {
                // m1n1 fills the address in at boot; the static .dtb has 0.
                Some(addr) if addr != 0 => Method::SpinTable(addr),
                _ => {
                    warn!("smp: {} has no cpu-release-addr", node.name());
                    continue;
                }
            },
            _ => {
                warn!("smp: {} has no supported enable-method", node.name());
                continue;
            }
        };
        if start_cpu(index, mpidr, method) {
            index += 1;
        } else if matches!(method, Method::SpinTable(_)) && SPIN_STALLED.load(Ordering::Relaxed) {
            // A released CPU may still read the mailbox: never reuse it.
            break;
        }
    }
    if percpu::online_count() > 1 {
        info!("smp: {} CPUs online", percpu::online_count());
    }
}

#[derive(Clone, Copy)]
enum Method {
    Psci,
    /// Physical address of the CPU's `cpu-release-addr` word.
    SpinTable(u64),
}

static SPIN_STALLED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Stores `entry` at the spin-table release address and wakes the waiting CPU.
fn release_spin_cpu(release_pa: u64, entry: u64) -> bool {
    let pa = release_pa as usize;
    let in_ram = dtb::get()
        .memory_regions()
        .any(|(s, l)| (pa as u64) >= s && (pa as u64) + 8 <= s + l);
    if !pa.is_multiple_of(8) {
        return false;
    }
    if in_ram {
        // The waiting CPU reads with its MMU and caches off: write through the cacheable direct
        // map, then clean and invalidate the line to the point of coherency.
        let va = DIRECT_MAP_BASE + pa;
        // SAFETY: `va` is an aligned word inside direct-mapped RAM, owned by the firmware's
        // spin loop, which only reads it.
        unsafe { core::ptr::write_volatile(va as *mut u64, entry.to_le()) };
        // SAFETY: cache maintenance by VA on mapped memory; no effect on contents.
        unsafe {
            core::arch::asm!("dc civac, {0}", in(reg) va, options(nostack, preserves_flags))
        };
    } else {
        // Outside RAM (the direct map does not cover it): a device mapping writes straight through.
        let Ok(region) = vm::ioremap(pa, 8) else {
            return false;
        };
        region.write64(0, entry.to_le());
    }
    // SAFETY: barriers and an event signal only.
    unsafe { core::arch::asm!("dsb sy", "sev", options(nostack, preserves_flags)) };
    true
}

fn start_cpu(index: usize, mpidr: u64, method: Method) -> bool {
    let Some(stack) = KernelStack::new() else {
        return false;
    };
    let c = percpu::init_slot(index, mpidr);
    let boot = Box::new(SecondaryBoot {
        ttbr1: mm::kernel_space().ttbr(),
        stack_top: stack.top() as u64,
        percpu: c as *const _ as u64,
        cpu_index: index as u64,
    });
    STACKS.lock()[index] = Some(stack);
    let boot_va = &*boot as *const SecondaryBoot as usize;
    // The secondary reads this with its MMU (and caches) off.
    cpu::dcache_clean_poc(boot_va, core::mem::size_of::<SecondaryBoot>());
    let boot_pa = (boot_va - DIRECT_MAP_BASE) as u64;
    match method {
        Method::Psci => {
            let entry = mm::kernel_virt_to_phys(secondary_entry as *const () as usize);
            if let Err(e) = psci::cpu_on(mpidr, entry as u64, boot_pa) {
                warn!("smp: CPU_ON({:#x}) failed: {:?}", mpidr, e);
                STACKS.lock()[index] = None;
                return false;
            }
        }
        Method::SpinTable(release_pa) => {
            SPIN_MAILBOX.store(boot_pa, Ordering::Release);
            cpu::dcache_clean_poc(
                &SPIN_MAILBOX as *const _ as usize,
                core::mem::size_of_val(&SPIN_MAILBOX),
            );
            let entry = mm::kernel_virt_to_phys(spin_entry as *const () as usize);
            if !release_spin_cpu(release_pa, entry as u64) {
                warn!("smp: cannot write cpu-release-addr {:#x}", release_pa);
                STACKS.lock()[index] = None;
                return false;
            }
        }
    }
    if !ONLINE_SIGNAL.acquire_timeout(Duration::from_secs(1)) {
        SPIN_STALLED.store(matches!(method, Method::SpinTable(_)), Ordering::Relaxed);
        // The CPU may still come up and use `boot`; leak it rather than free it under its feet.
        core::mem::forget(boot);
        warn!("smp: cpu{} ({:#x}) did not come online", index, mpidr);
        return false;
    }
    true
}

#[unsafe(no_mangle)]
extern "C" fn secondary_main(index: usize) -> ! {
    let c = percpu::get(index);
    crate::arch::cpu::enable_dit(!crate::arch::cpu::dit_on());
    mmu::set_ttbr0(mm::vm::kernel_only_ttbr0());
    irq::init_cpu();
    time::timer::init_cpu();
    let stack = STACKS.lock()[index].take();
    sched::init_cpu(c, stack);
    percpu::mark_online(c);
    ONLINE_SIGNAL.release();
    crate::debug!("smp: cpu{} online (mpidr {:#x})", index, c.mpidr());
    sched::idle_loop()
}
