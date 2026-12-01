//! The process table and the thread table of the selected process: CPU shares from CPU-time
//! deltas, sorting, filtering, and rows that remember their text so a refresh reports exactly
//! the rows that changed (the list repaints only those).

use alloc::string::String;
use alloc::vec::Vec;
use core::cmp::Ordering;

use vibe_ui::{Icon, ListModel, Row, Tone};

use crate::fmt;

/// Columns of the process table, in display order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Col {
    Name,
    Pid,
    State,
    Cpu,
    Memory,
    Threads,
}

impl Col {
    /// All columns, in display order.
    pub const ALL: [Col; 6] = [
        Col::Name,
        Col::Pid,
        Col::State,
        Col::Cpu,
        Col::Memory,
        Col::Threads,
    ];

    /// The column at display index `i`.
    pub fn from_index(i: usize) -> Option<Col> {
        Col::ALL.get(i).copied()
    }

    /// Display index.
    pub fn index(self) -> usize {
        self as usize
    }

    /// Numbers start with the biggest first; names in alphabetical order.
    pub fn descending_first(self) -> bool {
        matches!(self, Col::Cpu | Col::Memory | Col::Threads)
    }
}

/// Process / thread states (`vibe_abi::state`), mirrored so the library has no ABI dependency.
pub mod state {
    pub const RUNNING: u32 = 1;
    pub const BLOCKED: u32 = 2;
    pub const READY: u32 = 3;
    pub const EXITED: u32 = 4;
}

/// Display name of a state.
pub fn state_name(s: u32) -> &'static str {
    match s {
        state::RUNNING => "Running",
        state::READY => "Ready",
        state::BLOCKED => "Sleeping",
        state::EXITED => "Exited",
        _ => "?",
    }
}

fn state_rank(s: u32) -> u32 {
    match s {
        state::RUNNING => 0,
        state::READY => 1,
        state::BLOCKED => 2,
        _ => 3,
    }
}

/// One process as read from the kernel.
#[derive(Clone, Copy, Debug)]
pub struct ProcSample<'a> {
    pub pid: u64,
    pub parent: u64,
    pub name: &'a str,
    pub state: u32,
    pub threads: u32,
    /// Cumulative CPU time of all its threads.
    pub cpu_ns: u64,
    pub mem: u64,
    pub handles: u32,
    /// Creation time, ns since boot.
    pub start_ns: u64,
}

/// A process with its CPU share over the last interval.
#[derive(Clone, Debug, Default)]
pub struct Proc {
    pub pid: u64,
    pub parent: u64,
    pub name: String,
    pub state: u32,
    pub threads: u32,
    pub cpu_ns: u64,
    pub mem: u64,
    pub handles: u32,
    pub start_ns: u64,
    /// Share of the whole machine (0..=1) since the previous sample.
    pub cpu: f32,
}

/// One displayed row: its key (pid or tid), icon and cell texts.
#[derive(Clone, Debug)]
pub struct Line<const N: usize> {
    pub key: u64,
    pub icon: Option<(Icon, Tone)>,
    pub cells: [String; N],
    pub tones: [Tone; N],
}

impl<const N: usize> Default for Line<N> {
    fn default() -> Self {
        Line {
            key: u64::MAX,
            icon: None,
            cells: core::array::from_fn(|_| String::new()),
            tones: [Tone::Dim; N],
        }
    }
}

/// Rows that remember their text.
#[derive(Debug)]
pub struct Lines<const N: usize> {
    pub rows: Vec<Line<N>>,
    scratch: String,
}

impl<const N: usize> Default for Lines<N> {
    fn default() -> Self {
        Lines {
            rows: Vec::new(),
            scratch: String::new(),
        }
    }
}

impl<const N: usize> Lines<N> {
    /// Sets row `k` (growing the list as needed); true if anything visible changed.
    pub fn set(
        &mut self,
        k: usize,
        key: u64,
        icon: Option<(Icon, Tone)>,
        tones: [Tone; N],
        mut cell: impl FnMut(usize, &mut String),
    ) -> bool {
        if self.rows.len() <= k {
            self.rows.resize_with(k + 1, Line::default);
        }
        let row = &mut self.rows[k];
        let mut changed = row.key != key || row.icon != icon || row.tones != tones;
        row.key = key;
        row.icon = icon;
        row.tones = tones;
        for (i, c) in row.cells.iter_mut().enumerate() {
            changed |= fmt::set_if_changed(c, &mut self.scratch, |s| cell(i, s));
        }
        changed
    }

    fn row_cells<'a>(&'a self, index: usize, row: &mut Row<'a>) {
        let l = &self.rows[index];
        if let Some((i, t)) = l.icon {
            row.icon(i, t);
        }
        for (c, t) in l.cells.iter().zip(l.tones) {
            row.cell_tone(c, t);
        }
    }
}

/// The icon shown before a process name.
pub fn icon_for(name: &str) -> Icon {
    match name {
        "init" => Icon::Power,
        "compositor" => Icon::Grid,
        "sh" | "term" | "terminal" => Icon::Terminal,
        "monitor" => Icon::Cpu,
        "calc" => Icon::Calculator,
        "about" => Icon::Info,
        "widgets" => Icon::Grid,
        "tests" => Icon::Check,
        _ => Icon::Play,
    }
}

/// CPU share of `delta_ns` of CPU time over `elapsed_ns` on `cpus` CPUs.
pub fn share(delta_ns: u64, elapsed_ns: u64, cpus: usize) -> f32 {
    if elapsed_ns == 0 {
        return 0.0;
    }
    (delta_ns as f64 / (elapsed_ns as f64 * cpus.max(1) as f64)).clamp(0.0, 1.0) as f32
}

/// The process table: the latest snapshot, its displayed rows (filtered and sorted) and the
/// sort/filter settings. Implements [`ListModel`] for the toolkit's list.
#[derive(Debug)]
pub struct Table {
    /// Latest snapshot, by pid.
    procs: Vec<Proc>,
    spare: Vec<Proc>,
    order: Vec<usize>,
    last_ns: u64,
    sort: (Col, bool),
    filter: String,
    lines: Lines<6>,
}

impl Default for Table {
    fn default() -> Self {
        Table::new()
    }
}

impl Table {
    /// Empty, sorted by CPU (busiest first).
    pub fn new() -> Table {
        Table {
            procs: Vec::new(),
            spare: Vec::new(),
            order: Vec::new(),
            last_ns: 0,
            sort: (Col::Cpu, true),
            filter: String::new(),
            lines: Lines::default(),
        }
    }

    /// Takes a new snapshot taken at `uptime_ns` on `cpus` CPUs; CPU shares are computed
    /// from the previous one. A process that appeared since then is charged all its CPU time
    /// (it started within the interval).
    pub fn update<'a>(
        &mut self,
        samples: impl Iterator<Item = ProcSample<'a>>,
        uptime_ns: u64,
        cpus: usize,
    ) {
        let elapsed = if self.last_ns == 0 {
            0
        } else {
            uptime_ns.saturating_sub(self.last_ns)
        };
        let mut next = core::mem::take(&mut self.spare);
        next.clear();
        for s in samples {
            let prev = self
                .procs
                .binary_search_by_key(&s.pid, |p| p.pid)
                .ok()
                .map(|i| &self.procs[i]);
            let delta = match prev {
                Some(p) => s.cpu_ns.saturating_sub(p.cpu_ns),
                None if s.start_ns >= self.last_ns => s.cpu_ns,
                None => 0,
            };
            let name = match prev {
                Some(p) if p.name == s.name => p.name.clone(),
                _ => String::from(s.name),
            };
            next.push(Proc {
                pid: s.pid,
                parent: s.parent,
                name,
                state: s.state,
                threads: s.threads,
                cpu_ns: s.cpu_ns,
                mem: s.mem,
                handles: s.handles,
                start_ns: s.start_ns,
                cpu: share(delta, elapsed, cpus),
            });
        }
        next.sort_unstable_by_key(|p| p.pid);
        self.spare = core::mem::replace(&mut self.procs, next);
        self.last_ns = uptime_ns;
    }

    /// Every process of the snapshot, by pid.
    pub fn procs(&self) -> &[Proc] {
        &self.procs
    }

    /// A process of the snapshot.
    pub fn find(&self, pid: u64) -> Option<&Proc> {
        self.procs
            .binary_search_by_key(&pid, |p| p.pid)
            .ok()
            .map(|i| &self.procs[i])
    }

    /// Current sort column and direction (`true` = descending).
    pub fn sort(&self) -> (Col, bool) {
        self.sort
    }

    /// Sorts by `col`; the same column again flips the direction.
    pub fn click_column(&mut self, col: Col) {
        self.sort = if self.sort.0 == col {
            (col, !self.sort.1)
        } else {
            (col, col.descending_first())
        };
    }

    /// Sets the sort directly.
    pub fn set_sort(&mut self, col: Col, descending: bool) {
        self.sort = (col, descending);
    }

    /// Shows only processes whose name contains `f` (case-insensitive) or whose pid starts
    /// with it.
    pub fn set_filter(&mut self, f: &str) {
        self.filter.clear();
        self.filter
            .extend(f.trim().chars().map(|c| c.to_ascii_lowercase()));
    }

    fn matches(&self, p: &Proc) -> bool {
        if self.filter.is_empty() {
            return true;
        }
        let name_hit = p.name.len() >= self.filter.len()
            && p.name
                .as_bytes()
                .windows(self.filter.len())
                .any(|w| w.eq_ignore_ascii_case(self.filter.as_bytes()));
        name_hit || pid_starts_with(p.pid, &self.filter)
    }

    fn compare(&self, a: &Proc, b: &Proc) -> Ordering {
        let (col, desc) = self.sort;
        let o = match col {
            Col::Name => cmp_ignore_case(&a.name, &b.name),
            Col::Pid => a.pid.cmp(&b.pid),
            Col::State => state_rank(a.state).cmp(&state_rank(b.state)),
            Col::Cpu => a.cpu.partial_cmp(&b.cpu).unwrap_or(Ordering::Equal),
            Col::Memory => a.mem.cmp(&b.mem),
            Col::Threads => a.threads.cmp(&b.threads),
        };
        let o = if desc { o.reverse() } else { o };
        // Ties keep a fixed order so rows do not shuffle between samples.
        o.then(a.pid.cmp(&b.pid))
    }

    /// Rebuilds the displayed rows from the snapshot (filter, sort); appends to `changed` the
    /// rows whose content differs from what was shown. A change of the row count is left to
    /// the list to notice.
    pub fn refresh(&mut self, changed: &mut Vec<usize>) {
        let mut order = core::mem::take(&mut self.order);
        order.clear();
        order.extend((0..self.procs.len()).filter(|&i| self.matches(&self.procs[i])));
        order.sort_by(|&a, &b| self.compare(&self.procs[a], &self.procs[b]));
        for (k, &i) in order.iter().enumerate() {
            let p = &self.procs[i];
            let hot = p.cpu >= 0.01;
            let tones = [
                Tone::Normal,
                Tone::Dim,
                if p.state == state::RUNNING {
                    Tone::Accent
                } else {
                    Tone::Dim
                },
                if hot { Tone::Normal } else { Tone::Dim },
                Tone::Dim,
                Tone::Dim,
            ];
            let icon = Some((
                icon_for(&p.name),
                if hot { Tone::Accent } else { Tone::Dim },
            ));
            let c = self.lines.set(k, p.pid, icon, tones, |col, s| match col {
                0 => s.push_str(&p.name),
                1 => fmt::int(s, p.pid),
                2 => s.push_str(state_name(p.state)),
                3 => fmt::percent(s, p.cpu),
                4 => fmt::bytes(s, p.mem),
                _ => fmt::int(s, p.threads as u64),
            });
            if c {
                changed.push(k);
            }
        }
        self.lines.rows.truncate(order.len());
        self.order = order;
    }

    /// Displayed row of `pid`.
    pub fn row_of(&self, pid: u64) -> Option<usize> {
        self.lines.rows.iter().position(|l| l.key == pid)
    }

    /// Pid shown in row `k`.
    pub fn pid_at(&self, k: usize) -> Option<u64> {
        self.lines.rows.get(k).map(|l| l.key)
    }

    /// Displayed rows.
    pub fn lines(&self) -> &[Line<6>] {
        &self.lines.rows
    }
}

fn pid_starts_with(pid: u64, f: &str) -> bool {
    let mut b = [0u8; 20];
    let mut n = 0;
    let mut v = pid;
    loop {
        b[19 - n] = b'0' + (v % 10) as u8;
        n += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    b[20 - n..].starts_with(f.as_bytes())
}

fn cmp_ignore_case(a: &str, b: &str) -> Ordering {
    a.bytes()
        .map(|c| c.to_ascii_lowercase())
        .cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
}

impl ListModel for Table {
    fn len(&self) -> usize {
        self.lines.rows.len()
    }
    fn row<'a>(&'a self, index: usize, row: &mut Row<'a>) {
        self.lines.row_cells(index, row);
    }
}

/// One thread as read from the kernel.
#[derive(Clone, Copy, Debug)]
pub struct ThreadSample<'a> {
    pub tid: u64,
    pub name: &'a str,
    pub state: u32,
    pub cpu: u32,
    pub cpu_ns: u64,
}

/// The threads of one process: name, state, CPU share, CPU time.
#[derive(Debug, Default)]
pub struct Threads {
    pid: u64,
    prev: Vec<(u64, u64)>,
    next: Vec<(u64, u64)>,
    last_ns: u64,
    lines: Lines<4>,
}

impl Threads {
    /// Replaces the rows with the threads of `pid` (samples of other processes must be
    /// filtered out by the caller); appends the rows that changed to `changed`.
    pub fn update<'a>(
        &mut self,
        pid: u64,
        samples: impl Iterator<Item = ThreadSample<'a>>,
        uptime_ns: u64,
        cpus: usize,
        changed: &mut Vec<usize>,
    ) {
        if pid != self.pid {
            self.pid = pid;
            self.prev.clear();
            self.last_ns = 0;
        }
        let elapsed = if self.last_ns == 0 {
            0
        } else {
            uptime_ns.saturating_sub(self.last_ns)
        };
        self.next.clear();
        let mut k = 0;
        for t in samples {
            let delta = match self.prev.binary_search_by_key(&t.tid, |p| p.0) {
                Ok(i) => t.cpu_ns.saturating_sub(self.prev[i].1),
                Err(_) => 0,
            };
            self.next.push((t.tid, t.cpu_ns));
            let share = share(delta, elapsed, cpus);
            let tones = [
                Tone::Normal,
                if t.state == state::RUNNING {
                    Tone::Accent
                } else {
                    Tone::Dim
                },
                if share >= 0.01 {
                    Tone::Normal
                } else {
                    Tone::Dim
                },
                Tone::Dim,
            ];
            let c = self.lines.set(k, t.tid, None, tones, |col, s| match col {
                0 => {
                    s.push_str(if t.name.is_empty() { "thread" } else { t.name });
                }
                1 => s.push_str(state_name(t.state)),
                2 => fmt::percent(s, share),
                _ => fmt::cpu_time(s, t.cpu_ns),
            });
            if c {
                changed.push(k);
            }
            k += 1;
        }
        self.lines.rows.truncate(k);
        self.next.sort_unstable_by_key(|p| p.0);
        core::mem::swap(&mut self.prev, &mut self.next);
        self.last_ns = uptime_ns;
    }

    /// Displayed rows.
    pub fn lines(&self) -> &[Line<4>] {
        &self.lines.rows
    }
}

impl ListModel for Threads {
    fn len(&self) -> usize {
        self.lines.rows.len()
    }
    fn row<'a>(&'a self, index: usize, row: &mut Row<'a>) {
        self.lines.row_cells(index, row);
    }
}
