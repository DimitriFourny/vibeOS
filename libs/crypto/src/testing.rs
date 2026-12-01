//! Test support (hidden from the docs): reading the dead stack, to check that secrets do not
//! survive there (`tests/stack_residue.rs`, the target suite, the `stack_depth` unit test).

/// Copies the `out.len()` bytes of stack directly below this function's own frame into `out`.
/// Those bytes belong to frames that have returned. The read happens in assembly, so Rust
/// never reads memory it considers uninitialized; the caller's thread must have that much
/// stack below its current frame (test threads have megabytes).
#[cfg(target_arch = "aarch64")]
#[inline(never)]
pub fn copy_dead_stack(out: &mut [u8]) {
    let n = out.len();
    if n == 0 {
        return;
    }
    // SAFETY: the loop reads the `n` bytes just below `sp` — mapped stack of this thread,
    // below every live frame, not memory any Rust object owns — and writes them to `out`,
    // which is valid for `n` bytes. It uses no stack itself (`nostack`), so it cannot clobber
    // what it reads.
    unsafe {
        core::arch::asm!(
            "mov {src}, sp",
            "sub {src}, {src}, {n}",
            "2:",
            "ldrb {t:w}, [{src}], #1",
            "strb {t:w}, [{dst}], #1",
            "subs {cnt}, {cnt}, #1",
            "b.ne 2b",
            src = out(reg) _,
            n = in(reg) n,
            t = out(reg) _,
            dst = inout(reg) out.as_mut_ptr() => _,
            cnt = inout(reg) n => _,
            options(nostack),
        );
    }
}

/// Fills `N` bytes of stack below the caller with `byte` (volatile stores in an ordinary
/// array), to clear or mark the region before a measurement.
#[inline(never)]
pub fn paint_stack<const N: usize>(byte: u8) {
    let mut buf = [0u8; N];
    for b in buf.iter_mut() {
        // SAFETY: a valid, exclusive reference to a local byte.
        unsafe { core::ptr::write_volatile(b, byte) };
    }
    core::hint::black_box(&buf);
}
