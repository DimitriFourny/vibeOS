//! Number formatting into reusable `String`s (no allocation once they have grown).

use alloc::string::String;
use core::fmt::Write;

/// `1.5 MiB`, `640 KiB`, `12 B`; one decimal below 100 units. Integer arithmetic only
/// (float formatting would pull in a lot of code).
pub fn bytes(out: &mut String, b: u64) {
    out.clear();
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut u = 0;
    let mut div = 1u64;
    while b / div >= 1024 && u < UNITS.len() - 1 {
        div *= 1024;
        u += 1;
    }
    if u == 0 {
        let _ = write!(out, "{b} B");
        return;
    }
    let tenths = (b as u128 * 10 + div as u128 / 2) / div as u128;
    if tenths < 1000 {
        let _ = write!(out, "{}.{} {}", tenths / 10, tenths % 10, UNITS[u]);
    } else {
        let _ = write!(out, "{} {}", (tenths + 5) / 10, UNITS[u]);
    }
}

/// A rate in bytes per second: `0 B/s`, `640 B/s`, `1.5 MiB/s` (as [`bytes`]).
pub fn rate(out: &mut String, bytes_per_s: f32) {
    bytes(out, bytes_per_s.max(0.0) as u64);
    out.push_str("/s");
}

/// A graph scale from [`crate::net::scale_for`] (`m × 1024ⁿ`): `500 KiB/s`, `2 MiB/s`.
pub fn scale(out: &mut String, bytes_per_s: u64) {
    out.clear();
    const UNITS: [&str; 5] = ["B/s", "KiB/s", "MiB/s", "GiB/s", "TiB/s"];
    let (mut v, mut u) = (bytes_per_s, 0);
    while v >= 1024 && v % 1024 == 0 && u < UNITS.len() - 1 {
        v /= 1024;
        u += 1;
    }
    let _ = write!(out, "{v} {}", UNITS[u]);
}

/// A 0..=1 fraction as `12.3 %` (`0.0 %` for nothing, `<0.1 %` for traces).
pub fn percent(out: &mut String, f: f32) {
    out.clear();
    let tenths = (f.clamp(0.0, 10.0) * 1000.0 + 0.5) as u32;
    if tenths == 0 && f > 0.0 {
        out.push_str("<0.1 %");
    } else {
        let _ = write!(out, "{}.{} %", tenths / 10, tenths % 10);
    }
}

/// A 0..=1 fraction as a whole percentage, `23 %`.
pub fn percent0(out: &mut String, f: f32) {
    out.clear();
    let _ = write!(out, "{} %", (f.clamp(0.0, 1.0) * 100.0 + 0.5) as u32);
}

/// A duration: `45 s`, `3 min 07 s`, `2 h 05 min`, `3 d 4 h`.
pub fn duration(out: &mut String, ns: u64) {
    out.clear();
    let s = ns / 1_000_000_000;
    let _ = match (s / 86_400, s / 3600 % 24, s / 60 % 60, s % 60) {
        (0, 0, 0, s) => write!(out, "{s} s"),
        (0, 0, m, s) => write!(out, "{m} min {s:02} s"),
        (0, h, m, _) => write!(out, "{h} h {m:02} min"),
        (d, h, _, _) => write!(out, "{d} d {h} h"),
    };
}

/// CPU time: `0.42 s`, `12.3 s`, `4 min 05 s`.
pub fn cpu_time(out: &mut String, ns: u64) {
    out.clear();
    let ms = ns / 1_000_000;
    if ms < 10_000 {
        let _ = write!(out, "{}.{:02} s", ms / 1000, ms % 1000 / 10);
    } else if ms < 60_000 {
        let _ = write!(out, "{}.{} s", ms / 1000, ms % 1000 / 100);
    } else {
        duration(out, ns);
    }
}

/// Plain integer.
pub fn int(out: &mut String, v: u64) {
    out.clear();
    let _ = write!(out, "{v}");
}

/// Formats with `f` into `scratch`; if the text differs from `cell`, swaps it in and returns
/// true (so callers repaint only what changed).
pub fn set_if_changed(
    cell: &mut String,
    scratch: &mut String,
    f: impl FnOnce(&mut String),
) -> bool {
    scratch.clear();
    f(scratch);
    if *cell == *scratch {
        false
    } else {
        core::mem::swap(cell, scratch);
        true
    }
}
