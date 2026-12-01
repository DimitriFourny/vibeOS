//! CPU load from successive idle-time samples, and timestamped sample history.

/// CPUs the kernel reports idle time for (`SysInfo::idle_ns`).
pub const MAX_CPUS: usize = 8;

/// Busy fraction (0..=1) of each CPU and of the machine over one sampling interval.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Load {
    /// Average over the online CPUs.
    pub total: f32,
    /// Per CPU (only the first `cpus` entries are meaningful).
    pub per_cpu: [f32; MAX_CPUS],
}

/// Turns cumulative `(uptime, idle time per CPU)` readings into loads.
#[derive(Clone, Debug, Default)]
pub struct CpuSampler {
    last: Option<(u64, [u64; MAX_CPUS])>,
    cpus: usize,
}

impl CpuSampler {
    /// A sampler for `cpus` CPUs (clamped to [`MAX_CPUS`]).
    pub fn new(cpus: usize) -> CpuSampler {
        CpuSampler {
            last: None,
            cpus: cpus.clamp(1, MAX_CPUS),
        }
    }

    /// Number of CPUs accounted.
    pub fn cpus(&self) -> usize {
        self.cpus
    }

    /// Forgets the previous reading (after a pause: the next interval would be an average
    /// over the pause).
    pub fn reset(&mut self) {
        self.last = None;
    }

    /// Feeds a reading; returns the load since the previous one (`None` for the first).
    pub fn sample(&mut self, uptime_ns: u64, idle_ns: &[u64; MAX_CPUS]) -> Option<Load> {
        let prev = self.last.replace((uptime_ns, *idle_ns));
        let (t0, idle0) = prev?;
        let dt = uptime_ns.checked_sub(t0).filter(|&d| d > 0)?;
        let mut load = Load::default();
        let mut sum = 0.0;
        for c in 0..self.cpus {
            let idle = idle_ns[c].saturating_sub(idle0[c]).min(dt);
            let busy = 1.0 - idle as f32 / dt as f32;
            load.per_cpu[c] = busy.clamp(0.0, 1.0);
            sum += load.per_cpu[c];
        }
        load.total = sum / self.cpus as f32;
        Some(load)
    }
}

/// Timestamped samples in a fixed ring (no allocation after creation).
#[derive(Clone, Debug)]
pub struct History {
    buf: [(u64, f32); History::CAPACITY],
    head: usize,
    len: usize,
}

impl Default for History {
    fn default() -> Self {
        History::new()
    }
}

impl History {
    /// Samples kept: 120 s at the fastest refresh (0.5 s).
    pub const CAPACITY: usize = 240;

    /// Empty.
    pub const fn new() -> History {
        History {
            buf: [(0, 0.0); History::CAPACITY],
            head: 0,
            len: 0,
        }
    }

    /// Appends `(time ms, value)`, dropping the oldest when full.
    pub fn push(&mut self, t_ms: u64, v: f32) {
        let i = (self.head + self.len) % Self::CAPACITY;
        self.buf[i] = (t_ms, v);
        if self.len < Self::CAPACITY {
            self.len += 1;
        } else {
            self.head = (self.head + 1) % Self::CAPACITY;
        }
    }

    /// Number of samples.
    pub fn len(&self) -> usize {
        self.len
    }

    /// True when empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Sample `i`, oldest first.
    pub fn get(&self, i: usize) -> Option<(u64, f32)> {
        (i < self.len).then(|| self.buf[(self.head + i) % Self::CAPACITY])
    }

    /// The newest sample.
    pub fn last(&self) -> Option<(u64, f32)> {
        self.len.checked_sub(1).and_then(|i| self.get(i))
    }

    /// Oldest-first iterator.
    pub fn iter(&self) -> impl Iterator<Item = (u64, f32)> + '_ {
        (0..self.len).filter_map(|i| self.get(i))
    }

    /// Removes everything.
    pub fn clear(&mut self) {
        self.len = 0;
        self.head = 0;
    }
}
