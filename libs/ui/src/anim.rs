//! [`Anim`]: a tiny time-based tween of a `0..=255` value.
//!
//! Values are a pure function of the start time and the current time, so a repaint at the
//! same time always produces the same pixels (incremental and full repaints agree), and an
//! animation needs no work at all once `now >= start + duration`.

/// A value animating from `from` to `to` over `dur` milliseconds with ease-out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Anim {
    from: u8,
    to: u8,
    dur: u16,
    start: u64,
}

impl Anim {
    /// A value resting at `v`.
    pub const fn new(v: u8) -> Anim {
        Anim { from: v, to: v, dur: 0, start: 0 }
    }

    /// The target value.
    pub fn target(&self) -> u8 {
        self.to
    }

    /// The value at time `now`.
    pub fn value(&self, now: u64) -> u8 {
        if self.dur == 0 || now >= self.start + self.dur as u64 || self.from == self.to {
            return self.to;
        }
        let t = (now.saturating_sub(self.start)) as f32 / self.dur as f32;
        // Cubic ease-out: quick start, gentle landing.
        let u = 1.0 - t;
        let e = 1.0 - u * u * u;
        let v = self.from as f32 + (self.to as f32 - self.from as f32) * e;
        (v + 0.5) as u8
    }

    /// Starts animating from the current value towards `to`. Returns true if an animation
    /// is now running (false if already at `to`).
    pub fn set(&mut self, to: u8, now: u64, dur: u16) -> bool {
        if self.to == to {
            return self.running(now);
        }
        let cur = self.value(now);
        *self = Anim { from: cur, to, dur, start: now };
        cur != to && dur > 0
    }

    /// Jumps to `v` without animating.
    pub fn snap(&mut self, v: u8) {
        *self = Anim::new(v);
    }

    /// True while the value still changes.
    pub fn running(&self, now: u64) -> bool {
        self.dur > 0 && self.from != self.to && now < self.start + self.dur as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tween() {
        let mut a = Anim::new(0);
        assert!(!a.running(0));
        assert!(a.set(255, 1000, 100));
        assert_eq!(a.value(1000), 0);
        let mid = a.value(1050);
        assert!(mid > 128 && mid < 255, "{mid}");
        assert_eq!(a.value(1100), 255);
        assert!(!a.running(1100));
        // Reversing mid-way starts from the current value.
        a.set(255, 2000, 100);
        assert!(a.set(0, 1050, 100));
        assert_eq!(a.value(1050), mid);
        a.snap(7);
        assert_eq!(a.value(0), 7);
    }
}
