//! In-kernel self-tests, run at boot with the `test` boot argument (`test=<substring>` filters
//! by name). Output is machine-parsable: one `test <name> ... ok` line per test, then
//! `VIBEOS-TEST: PASS (n/n)`; a failing test panics and the panic handler prints
//! `VIBEOS-TEST: FAIL ...`. The machine powers off afterwards — unless `utest` is given too:
//! then the line reads `VIBEOS-KTEST: PASS` and boot continues into the userspace suite.
//!
//! Adding a test anywhere in the kernel:
//! ```ignore
//! crate::ktest!(fn my_feature_works() {
//!     assert_eq!(1 + 1, 2);
//! });
//! ```
//! Tests are collected through the `.ktests` linker section, so no central list needs editing.
//!
//! All of this (and every `ktest!`) is compiled only with the `selftest` cargo feature
//! (`cargo xtask test` / `e2e` / `fstest`); a production kernel ignores `test` with one line.

#[cfg(feature = "selftest")]
mod heap;
#[cfg(feature = "selftest")]
mod irq;
#[cfg(feature = "selftest")]
mod irqoff;
#[cfg(feature = "selftest")]
mod mm;
#[cfg(feature = "selftest")]
mod sched;
#[cfg(feature = "selftest")]
mod sync;
#[cfg(feature = "selftest")]
mod time;

#[cfg(feature = "selftest")]
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[cfg(feature = "selftest")]
use crate::arch::psci;
#[cfg(feature = "selftest")]
use crate::console::panic_write;
#[cfg(feature = "selftest")]
use crate::sync::irqwatch;
#[cfg(feature = "selftest")]
use crate::time::Instant;
#[cfg(feature = "selftest")]
use crate::{bootargs, kprint};

#[cfg(feature = "selftest")]
#[repr(C)]
pub struct KernelTest {
    pub name: &'static str,
    pub func: fn(),
}

/// Registers a kernel self-test. See the module docs.
#[cfg(feature = "selftest")]
#[macro_export]
macro_rules! ktest {
    (fn $name:ident() $body:block) => {
        fn $name() $body
        const _: () = {
            #[used]
            #[unsafe(link_section = ".ktests")]
            static TEST: $crate::test::KernelTest =
                $crate::test::KernelTest { name: concat!(module_path!(), "::", stringify!($name)), func: $name };
        };
    };
}

/// Without `selftest`, tests compile to nothing.
#[cfg(not(feature = "selftest"))]
#[macro_export]
macro_rules! ktest {
    (fn $name:ident() $body:block) => {};
}

#[cfg(feature = "selftest")]
unsafe extern "C" {
    safe static __ktests_start: u8;
    safe static __ktests_end: u8;
}

#[cfg(feature = "selftest")]
static RUNNING: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "selftest")]
static CURRENT: AtomicUsize = AtomicUsize::new(usize::MAX);

#[cfg(feature = "selftest")]
pub fn all() -> &'static [KernelTest] {
    let start = &raw const __ktests_start as usize;
    let end = &raw const __ktests_end as usize;
    let n = (end - start) / core::mem::size_of::<KernelTest>();
    // SAFETY: the linker collects only `KernelTest` statics (8-byte aligned, repr(C)) between
    // these symbols.
    unsafe { core::slice::from_raw_parts(start as *const KernelTest, n) }
}

#[cfg(feature = "selftest")]
fn short(name: &str) -> &str {
    name.strip_prefix("vibe_kernel::").unwrap_or(name)
}

/// Runs the selected tests and prints the verdict. Then powers off, unless the `utest` boot
/// argument asks for the userspace suite to follow (init runs it and prints the final
/// `VIBEOS-TEST:` verdict; the kernel's own line is then `VIBEOS-KTEST:`).
#[cfg(feature = "selftest")]
pub fn run_all() {
    RUNNING.store(true, Ordering::Release);
    let filter = bootargs::value("test");
    let tests = all();
    let selected = tests
        .iter()
        .filter(|t| filter.is_none_or(|f| t.name.contains(f)))
        .count();
    kprint!("VIBEOS-TEST: BEGIN {} tests\n", selected);
    let bound = irq_off_bound_ns();
    irqwatch::arm(bound);
    let start = Instant::now();
    let mut passed = 0;

    for (i, t) in tests.iter().enumerate() {
        if filter.is_some_and(|f| !t.name.contains(f)) {
            continue;
        }
        CURRENT.store(i, Ordering::Release);
        let unwatched = MASKS_IRQS_ON_PURPOSE.contains(&short(t.name));
        irqwatch::pause(unwatched);
        let t0 = Instant::now();
        (t.func)();
        irqwatch::pause(false);
        kprint!(
            "test {} ... ok ({} us)\n",
            short(t.name),
            t0.elapsed().as_micros()
        );
        passed += 1;
    }
    CURRENT.store(usize::MAX, Ordering::Release);
    if let (ns, Some(at)) = irqwatch::worst() {
        kprint!(
            "  IRQs masked at most {} us (bound {} us, 0: none), from {}:{}\n",
            ns / 1000,
            if bound == u64::MAX { 0 } else { bound / 1000 },
            at.file(),
            at.line()
        );
    }
    let user = bootargs::has("utest");
    kprint!(
        "{}: PASS ({}/{}) in {} ms\n",
        if user { "VIBEOS-KTEST" } else { "VIBEOS-TEST" },
        passed,
        selected,
        start.elapsed().as_millis()
    );
    RUNNING.store(false, Ordering::Release);
    if !user {
        psci::system_off()
    }
}

/// Tests that keep IRQs masked at length on purpose (or in test-only code); the watchdog does
/// not measure while they run.
#[cfg(feature = "selftest")]
const MASKS_IRQS_ON_PURPOSE: &[&str] = &[
    // Its callback spins 5 ms under the observer slot's lock, to check that `set` waits.
    "drivers::observer::observer_slot_set_waits_for_running_notification",
];

/// Whether the guest runs on QEMU's software emulation (`-cpu cortex-a72`) rather than HVF/KVM.
/// Under TCG every wall-clock figure also contains whatever the host takes (QEMU's thread
/// descheduled, a concurrent build or test run), so performance bounds are widened there;
/// functional checks (ordering, fairness, completion) are not.
#[cfg(feature = "selftest")]
pub fn emulated() -> bool {
    const CORTEX_A72: u64 = 0x410f_d080;
    crate::arch::cpu::midr() & 0xff0f_fff0 == CORTEX_A72
}

/// Longest a `SpinLock` or `IrqGuard` section may keep IRQs masked during the self-tests (the
/// kernel's and the userspace suite after them), with one CPU: `irqoff=US` on the command line,
/// else 10 ms on HVF and 60 ms under TCG (QEMU's `-cpu cortex-a72` here). Generous on purpose:
/// see `sync::irqwatch`. Longest sections measured on healthy runs (1 CPU): `proc::vm`
/// unmapping hundreds of regions at once, 2.2-2.7 ms under TCG; a device exit to QEMU (RTC
/// read, UART write) up to 3.9 ms on a loaded HVF host. Dropping an OOM-killed process's heap
/// used to keep IRQs masked 1.2-3 ms (HVF) and 20-34 ms (TCG; the lower figures are release
/// builds). The TCG bound was 15 ms, which a host running other suites at the same time
/// exceeded in a healthy run (a stalled vCPU counts as masked time); 60 ms still catches
/// work that grows without limit, and the tight checks of particular paths live in
/// `test::irqoff`.
///
/// With several CPUs sections are only logged: there a section includes the wait for its lock,
/// and the host may stop the vCPU holding it, or the whole VM (8 CPUs on HVF: several CPUs masked
/// for the same 1.1-1.4 ms at once, and once 8.9 ms in the handle-table lock).
#[cfg(feature = "selftest")]
fn irq_off_bound_ns() -> u64 {
    if let Some(us) = bootargs::value("irqoff").and_then(|v| v.parse::<u64>().ok()) {
        return us.max(1) * 1000;
    }
    if crate::percpu::online_count() > 1 {
        u64::MAX
    } else if emulated() {
        60_000_000
    } else {
        10_000_000
    }
}

/// Free memory in bytes counting the kernel heap at what it hands out (its caches and the free
/// space of its slabs come and go without a leak): leak checks compare this figure.
#[cfg(feature = "selftest")]
pub fn free_bytes_exact() -> usize {
    let h = crate::mm::heap::stats();
    crate::mm::free_pages() * crate::mm::PAGE_SIZE + h.footprint() - h.in_use
}

/// Every online CPU gives its heap cache back to the slabs; running a thread on each CPU also
/// makes it reap the threads that exited there.
#[cfg(feature = "selftest")]
pub fn drain_all_cpus() {
    let cpus: alloc::vec::Vec<usize> = crate::percpu::online_cpus().map(|c| c.id()).collect();
    for c in cpus {
        crate::sched::spawn_on(c, "heap-drain", crate::mm::heap::drain_this_cpu)
            .expect("spawn_on")
            .join();
    }
}

/// [`free_bytes_exact`] once the system has settled (a short sleep, then every CPU reaps its
/// exited threads and drains its heap cache, repeated until two readings in a row agree, at
/// most 20 rounds: under a loaded TCG host an exited thread can be reaped a round late): take
/// leak-check baselines with this, so memory an earlier test still held cannot come back during
/// the check and hide a leak. If it never stabilises, the last reading is returned and the
/// check that uses it reports the difference.
#[cfg(feature = "selftest")]
pub fn settled_free_bytes() -> usize {
    let mut last = usize::MAX;
    for _ in 0..20 {
        crate::sched::sleep(core::time::Duration::from_millis(2));
        drain_all_cpus();
        let now = free_bytes_exact();
        if now == last {
            break;
        }
        last = now;
    }
    *HEAP_BASELINE.lock() = crate::mm::heap::objects_in_use();
    free_bytes_exact()
}

/// Heap objects per class at the last [`settled_free_bytes`]: a failed [`expect_free_back`]
/// names the classes that moved since its baseline.
#[cfg(feature = "selftest")]
static HEAP_BASELINE: crate::sync::SpinLock<[(u16, i64); crate::mm::heap::CLASSES]> =
    crate::sync::SpinLock::new([(0, 0); crate::mm::heap::CLASSES]);

/// The heap classes whose object counts differ between two snapshots (` 160B:+1`...).
#[cfg(feature = "selftest")]
struct Moved<'a>(&'a [(u16, i64)], &'a [(u16, i64)]);

#[cfg(feature = "selftest")]
impl core::fmt::Display for Moved<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        let mut any = false;
        for (&(size, a), &(_, b)) in self.0.iter().zip(self.1) {
            if a != b {
                write!(f, " {size}B:{:+}", b - a)?;
                any = true;
            }
        }
        if !any {
            f.write_str(" none (the difference is not in slab objects)")?;
        }
        Ok(())
    }
}

/// Waits (up to ~100 ms, settling between tries) for [`free_bytes_exact`] to come back within
/// `slack` bytes of `base` (from [`settled_free_bytes`]), either way; panics with both figures
/// if it does not: memory leaked, or freed twice.
#[cfg(feature = "selftest")]
pub fn expect_free_back(base: usize, slack: usize, what: &str) {
    let classes = *HEAP_BASELINE.lock();
    let mut now = free_bytes_exact();
    for _ in 0..30 {
        if now.abs_diff(base) <= slack {
            return;
        }
        now = settled_free_bytes();
    }
    panic!(
        "{what}: free memory {base} -> {now} bytes ({} bytes off, {slack} allowed); heap objects moved since the baseline:{}",
        now as isize - base as isize,
        Moved(&classes, &crate::mm::heap::objects_in_use())
    );
}

/// Production kernel: the `test` boot argument is ignored.
#[cfg(not(feature = "selftest"))]
pub fn run_all() {
    crate::warn!("test: this kernel has no self-tests (built without the `selftest` feature)");
}

#[cfg(not(feature = "selftest"))]
pub fn on_panic() {}

/// Called by the panic handler.
#[cfg(feature = "selftest")]
pub fn on_panic() {
    if !RUNNING.load(Ordering::Acquire) {
        return;
    }
    match all().get(CURRENT.load(Ordering::Acquire)) {
        Some(t) => panic_write(format_args!(
            "VIBEOS-TEST: FAIL (panic in {})\n",
            short(t.name)
        )),
        None => panic_write(format_args!("VIBEOS-TEST: FAIL (panic)\n")),
    }
}
