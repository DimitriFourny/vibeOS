//! PSCI (power state coordination): power off, reset, secondary CPU start.
//! The conduit (HVC or SMC) comes from the `/psci` DTB node.

use core::arch::asm;
use core::sync::atomic::{AtomicU8, Ordering};

use crate::dtb::Fdt;

const PSCI_VERSION: u64 = 0x8400_0000;
const CPU_ON_64: u64 = 0xc400_0003;
const SYSTEM_OFF: u64 = 0x8400_0008;
const SYSTEM_RESET: u64 = 0x8400_0009;

const CONDUIT_NONE: u8 = 0;
const CONDUIT_HVC: u8 = 1;
const CONDUIT_SMC: u8 = 2;

static CONDUIT: AtomicU8 = AtomicU8::new(CONDUIT_NONE);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PsciError {
    NotSupported,
    InvalidParameters,
    Denied,
    AlreadyOn,
    OnPending,
    InternalFailure,
    NotPresent,
    Disabled,
    InvalidAddress,
    NoConduit,
    Unknown(i64),
}

fn error(code: i64) -> PsciError {
    match code {
        -1 => PsciError::NotSupported,
        -2 => PsciError::InvalidParameters,
        -3 => PsciError::Denied,
        -4 => PsciError::AlreadyOn,
        -5 => PsciError::OnPending,
        -6 => PsciError::InternalFailure,
        -7 => PsciError::NotPresent,
        -8 => PsciError::Disabled,
        -9 => PsciError::InvalidAddress,
        c => PsciError::Unknown(c),
    }
}

/// Reads the conduit from the device tree. Returns false if there is no PSCI node.
pub fn init(fdt: &Fdt) -> bool {
    let node = fdt
        .find_compatible("arm,psci-1.0")
        .next()
        .or_else(|| fdt.find_compatible("arm,psci-0.2").next())
        .or_else(|| fdt.find_compatible("arm,psci").next());
    let Some(node) = node else { return false };
    let conduit = match node.prop_str("method") {
        Some("smc") => CONDUIT_SMC,
        _ => CONDUIT_HVC,
    };
    CONDUIT.store(conduit, Ordering::Relaxed);
    true
}

pub fn conduit_name() -> &'static str {
    match CONDUIT.load(Ordering::Relaxed) {
        CONDUIT_HVC => "hvc",
        CONDUIT_SMC => "smc",
        _ => "none",
    }
}

fn call(func: u64, a1: u64, a2: u64, a3: u64) -> Result<i64, PsciError> {
    let mut r0 = func;
    match CONDUIT.load(Ordering::Relaxed) {
        // SAFETY: SMCCC call into the hypervisor/firmware; x0-x17 may be clobbered by the
        // callee per SMCCC v1.0, so declare them all.
        CONDUIT_HVC => unsafe {
            asm!("hvc #0", inout("x0") r0, inout("x1") a1 => _, inout("x2") a2 => _, inout("x3") a3 => _,
                 out("x4") _, out("x5") _, out("x6") _, out("x7") _, out("x8") _, out("x9") _, out("x10") _,
                 out("x11") _, out("x12") _, out("x13") _, out("x14") _, out("x15") _, out("x16") _, out("x17") _,
                 options(nostack))
        },
        // SAFETY: as above, via the secure monitor.
        CONDUIT_SMC => unsafe {
            asm!("smc #0", inout("x0") r0, inout("x1") a1 => _, inout("x2") a2 => _, inout("x3") a3 => _,
                 out("x4") _, out("x5") _, out("x6") _, out("x7") _, out("x8") _, out("x9") _, out("x10") _,
                 out("x11") _, out("x12") _, out("x13") _, out("x14") _, out("x15") _, out("x16") _, out("x17") _,
                 options(nostack))
        },
        _ => return Err(PsciError::NoConduit),
    }
    let r = r0 as i64;
    if r < 0 { Err(error(r)) } else { Ok(r) }
}

/// (major, minor)
pub fn version() -> Result<(u16, u16), PsciError> {
    let v = call(PSCI_VERSION, 0, 0, 0)?;
    Ok(((v >> 16) as u16, v as u16))
}

/// Starts the CPU with affinity `mpidr` at physical address `entry`, MMU off, `x0 = context`.
pub fn cpu_on(mpidr: u64, entry: u64, context: u64) -> Result<(), PsciError> {
    call(CPU_ON_64, mpidr, entry, context).map(|_| ())
}

/// Powers the machine off (QEMU exits). Falls back to halting this CPU.
pub fn system_off() -> ! {
    // Queued console output must not be lost.
    crate::console::flush();
    let _ = call(SYSTEM_OFF, 0, 0, 0);
    super::cpu::halt()
}

pub fn system_reset() -> ! {
    crate::console::flush();
    let _ = call(SYSTEM_RESET, 0, 0, 0);
    crate::drivers::apple::wdt::reboot();
    super::cpu::halt()
}
