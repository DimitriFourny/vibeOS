//! PCI interrupts: legacy INTx on shared, level-triggered GIC lines, and MSI(-X) vectors from a
//! GICv2m frame (edge-triggered SPIs, one per vector, never shared).
//!
//! What QEMU `virt` (11.x) offers: INTA..INTD of the root bus swizzled onto 4 SPIs through
//! `interrupt-map` everywhere; for MSIs a GICv2m frame with GICv2 (TCG), and also with GICv3
//! when there is no ITS (HVF: QEMU does not emulate an ITS there); a GICv3 ITS under TCG with
//! GICv3 (the default `its=on`), which needs an LPI-capable driver we do not have: INTx then.

use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::dtb::{IrqSpec, Trigger};
use crate::irq::{self, Handler};
use crate::sync::SpinLock;

use super::host::MsiFrame;

/// Handlers sharing one INTx line (a few devices per line on a small VM).
const SHARE: usize = 8;

struct Line {
    intid: u32,
    handlers: [(AtomicUsize, AtomicUsize); SHARE],
}

static LINES: SpinLock<Vec<&'static Line>> = SpinLock::new(Vec::new());

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IrqError {
    /// No interrupt line / vector available.
    Unavailable,
    /// More devices on one INTx line than this kernel shares.
    LineFull,
    Controller,
}

/// Every handler on a shared line runs; each must check its device's status and return
/// quietly when the interrupt was not its own (the line stays asserted until all are served).
fn line_irq(intid: u32, ctx: usize) {
    // SAFETY: `ctx` is a leaked `Line` (see `register_intx`).
    let line = unsafe { &*(ctx as *const Line) };
    for (h, c) in &line.handlers {
        let f = h.load(Ordering::Acquire);
        if f != 0 {
            // SAFETY: non-zero slots only ever hold a `Handler` stored below.
            let f: Handler = unsafe { core::mem::transmute::<usize, Handler>(f) };
            f(intid, c.load(Ordering::Relaxed));
        }
    }
}

/// Adds `handler` to the (possibly shared) level-triggered INTx line `spec`, enabling the line
/// on first use.
pub fn register_intx(spec: IrqSpec, handler: Handler, ctx: usize) -> Result<(), IrqError> {
    // Registration is rare (boot): the list lock also serialises filling a slot.
    let mut lines = LINES.lock();
    let (line, new) = match lines.iter().find(|l| l.intid == spec.intid) {
        Some(l) => (*l, false),
        None => {
            let l: &'static Line = Box::leak(Box::new(Line {
                intid: spec.intid,
                handlers: [const { (AtomicUsize::new(0), AtomicUsize::new(0)) }; SHARE],
            }));
            lines.push(l);
            (l, true)
        }
    };
    let (h, c) = line
        .handlers
        .iter()
        .find(|(h, _)| h.load(Ordering::Relaxed) == 0)
        .ok_or(IrqError::LineFull)?;
    c.store(ctx, Ordering::Relaxed);
    h.store(handler as usize, Ordering::Release);
    if new {
        let level = IrqSpec {
            intid: spec.intid,
            trigger: Trigger::Level,
        };
        irq::register_spec(level, line_irq, line as *const Line as usize)
            .map_err(|_| IrqError::Controller)?;
    }
    Ok(())
}

/// SPIs of an MSI frame handed out so far.
pub struct MsiAlloc {
    pub frame: MsiFrame,
    used: AtomicU32,
}

impl MsiAlloc {
    pub fn new(frame: MsiFrame) -> MsiAlloc {
        MsiAlloc {
            frame,
            used: AtomicU32::new(0),
        }
    }

    /// `n` consecutive SPIs, configured edge-triggered (a v2m write is a pulse) and disabled
    /// until a handler is registered with [`register_msi`]. Returns the first INTID.
    pub fn alloc(&self, n: u32) -> Option<u32> {
        let first = self
            .used
            .try_update(Ordering::AcqRel, Ordering::Acquire, |u| {
                (u + n <= self.frame.count).then_some(u + n)
            })
            .ok()?;
        let base = self.frame.base + first;
        for i in base..base + n {
            irq::set_trigger(i, Trigger::Edge);
        }
        Some(base)
    }
}

/// Installs and enables the handler of an MSI vector.
pub fn register_msi(intid: u32, handler: Handler, ctx: usize) -> Result<(), IrqError> {
    irq::register(intid, handler, ctx).map_err(|_| IrqError::Controller)?;
    irq::enable(intid);
    Ok(())
}
