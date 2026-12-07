//! Boot sequence hook points.
//!
//! `kmain` (main.rs) does the fixed early bring-up on the boot CPU: console, device tree,
//! memory, interrupts, timer, PSCI, scheduler. Everything after that runs on the `init` kernel
//! thread, in the order of [`LATE_INIT`] — add your subsystem there (one line, no other edits
//! to the boot path needed). Stages run in thread context: they may sleep, spawn threads,
//! register IRQs and allocate.

use crate::time::Instant;
use crate::{bootargs, info, test};

pub struct InitStage {
    pub name: &'static str,
    pub run: fn(),
}

/// Ordered late-init stages.
pub static LATE_INIT: &[InitStage] = &[
    InitStage {
        name: "smp",
        run: crate::smp::init,
    },
    InitStage {
        name: "pci",
        run: crate::drivers::pci::init,
    },
    InitStage {
        name: "virtio",
        run: crate::drivers::virtio::init,
    },
    InitStage {
        name: "partitions",
        run: crate::drivers::partition::init,
    },
    InitStage {
        name: "display",
        run: crate::drivers::display::init,
    },
    InitStage {
        name: "rtc",
        run: crate::drivers::rtc::init,
    },
    InitStage {
        name: "apple",
        run: crate::drivers::apple::init_early,
    },
    InitStage {
        name: "net",
        run: crate::net::init,
    },
    InitStage {
        name: "proc",
        run: crate::proc::init,
    },
    InitStage {
        name: "apple-touch",
        run: crate::drivers::apple::init_late,
    },
];

/// Body of the `init` kernel thread.
pub fn init_thread_main() {
    for stage in LATE_INIT {
        let t = Instant::now();
        (stage.run)();
        crate::debug!(
            "init: stage '{}' done in {} us",
            stage.name,
            t.elapsed().as_micros()
        );
    }
    info!(
        "init: boot complete at {} ms",
        Instant::now().as_nanos() / 1_000_000
    );
    crate::fs::klogdump::init();
    if bootargs::has("test") {
        test::run_all();
    }
    crate::proc::start_init();
}
