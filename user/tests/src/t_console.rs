//! The serial console's transmit path, end to end: what is queued when the machine powers off
//! still reaches the serial line, whole and in order (`cargo xtask test` checks the lines:
//! `xtask/src/consolecheck.rs`).

use vibe_rt::abi::limits;
use vibe_rt::sys;

use crate::{Test, check};

pub static TESTS: &[Test] = &[Test {
    // Listed last of the whole suite on purpose: the summary lines and the power off follow
    // within a few milliseconds, while the console's ring still holds most of this output.
    name: "console::full_ring_at_power_off",
    f: full_ring_at_power_off,
}];

/// Lines written: more than the kernel's 16 KiB transmit ring, so the last write returns with
/// the ring at the userspace limit (12 KiB).
const LINES: usize = 320;
/// `CONSOLE-FILL nnnnn ` + payload + newline.
const LINE: usize = 19 + 48 + 1;

/// Line `n`: its number, then a payload derived from it (the same rule as `xtask`'s), so a
/// lost, repeated, cut or reordered line shows on the host.
fn line(n: usize, out: &mut [u8; LINE]) {
    out[..13].copy_from_slice(b"CONSOLE-FILL ");
    for (i, d) in [10000, 1000, 100, 10, 1].into_iter().enumerate() {
        out[13 + i] = b'0' + ((n / d) % 10) as u8;
    }
    out[18] = b' ';
    for i in 0..48 {
        out[19 + i] = b'a' + ((31 + n * 7 + i) % 26) as u8;
    }
    out[LINE - 1] = b'\n';
}

fn full_ring_at_power_off() {
    let mut buf = alloc::vec::Vec::with_capacity(limits::DEBUG_WRITE_MAX);
    let mut l = [0u8; LINE];
    for n in 0..LINES {
        line(n, &mut l);
        if buf.len() + LINE > limits::DEBUG_WRITE_MAX {
            check!(sys::debug_write(&buf).is_ok());
            buf.clear();
        }
        buf.extend_from_slice(&l);
    }
    check!(sys::debug_write(&buf).is_ok());
    check!(sys::debug_write(b"CONSOLE-FILL END 320\n").is_ok());
}
