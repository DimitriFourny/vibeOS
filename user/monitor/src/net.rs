//! Network throughput from the interface's cumulative byte counters, and the graph's scale.

use crate::cpu::History;

/// Turns successive `(time, received, sent)` counter readings into bytes per second.
#[derive(Clone, Debug, Default)]
pub struct Rates {
    last: Option<(u64, u64, u64)>,
}

impl Rates {
    pub const fn new() -> Rates {
        Rates { last: None }
    }

    /// Forgets the previous reading (after a pause, or when the interface went away).
    pub fn reset(&mut self) {
        self.last = None;
    }

    /// Feeds a reading (`t_ns` monotonic); returns `(received, sent)` bytes per second since
    /// the previous one. `None` for the first reading, when no time passed, or when a counter
    /// went backwards (a new interface): that reading starts afresh.
    pub fn sample(&mut self, t_ns: u64, rx: u64, tx: u64) -> Option<(f32, f32)> {
        let (t0, rx0, tx0) = self.last.replace((t_ns, rx, tx))?;
        let dt = t_ns.checked_sub(t0).filter(|&d| d > 0)?;
        let (drx, dtx) = (rx.checked_sub(rx0)?, tx.checked_sub(tx0)?);
        let per_s = |d: u64| (d as f64 * 1e9 / dt as f64) as f32;
        Some((per_s(drx), per_s(dtx)))
    }
}

/// The largest value of `h` within the last `span_ms` before `now_ms`.
pub fn peak(h: &History, now_ms: u64, span_ms: u64) -> f32 {
    let from = now_ms.saturating_sub(span_ms);
    h.iter()
        .filter(|s| s.0 >= from)
        .map(|s| s.1)
        .fold(0.0, f32::max)
}

/// The graph's top value for a peak rate (bytes/s): the next 1, 2 or 5 × 10ⁿ of KiB/s,
/// MiB/s, GiB/s at or above it, at least 1 KiB/s, so the axis reads `500 KiB/s`, `2 MiB/s`.
pub fn scale_for(peak: f32) -> u64 {
    let mut unit: u64 = 1024;
    loop {
        for m in [1, 2, 5, 10, 20, 50, 100, 200, 500] {
            if (unit * m) as f32 >= peak {
                return unit * m;
            }
        }
        if unit >= 1 << 40 {
            return unit * 1000;
        }
        unit *= 1024;
    }
}
