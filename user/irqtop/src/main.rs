//! irqtop: live per-interrupt and CPU wake-up view (`info::IRQ_STATS`), formatted for a
//! 40-column phone terminal.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use core::fmt::{self, Write};
use core::mem::size_of;

use vibe_rt::abi::{IRQ_CPUS_MAX, IRQ_NAME_MAX, IRQ_STATS_MAX, IrqEntry, IrqStats, info};
use vibe_rt::cli::{Io, Out};
use vibe_rt::time::Duration;
use vibe_rt::{process, sys, time};

vibe_rt::entry!(main);

const INTERVAL: Duration = Duration::from_secs(2);
const USAGE: &str = "usage: irqtop [-1 | -n COUNT]\n";

fn main() -> i32 {
    let mut io = Io::take();
    let args: Vec<&str> = process::args().skip(1).collect();
    let count = match parse_args(&args) {
        Ok(Some(c)) => c,
        Ok(None) => {
            let _ = io.out.write_str(USAGE);
            io.out.flush();
            return 0;
        }
        Err(()) => {
            let _ = io.err().write_str(USAGE);
            return 2;
        }
    };

    let mut prev: Option<IrqStats> = None;
    let mut shown = 0u64;
    loop {
        let mut cur = IrqStats::zeroed();
        if let Err(e) = sys::sys_info(
            info::IRQ_STATS,
            (&mut cur as *mut IrqStats).cast::<u8>(),
            size_of::<IrqStats>(),
        ) {
            let _ = writeln!(io.err(), "irqtop: sys_info failed: {e:?}");
            return 1;
        }
        if shown > 0 {
            let _ = io.out.write_str("\n");
        }
        render(&mut io.out, &cur, prev.as_ref());
        io.out.flush();
        prev = Some(cur);
        shown += 1;
        if let Some(limit) = count
            && shown >= limit
        {
            return 0;
        }
        time::sleep(INTERVAL);
    }
}

/// `Ok(Some(Some(1)))` for `-1`, `Ok(Some(None))` for infinite, `Ok(None)` for `-h`.
fn parse_args(args: &[&str]) -> Result<Option<Option<u64>>, ()> {
    match args {
        [] => Ok(Some(None)),
        ["-1"] => Ok(Some(Some(1))),
        ["-h"] | ["--help"] => Ok(None),
        ["-n", n] => {
            let v: u64 = n.parse().map_err(|_| ())?;
            if v == 0 {
                return Err(());
            }
            Ok(Some(Some(v)))
        }
        [a] if a.starts_with("-n") && a.len() > 2 => {
            let v: u64 = a[2..].parse().map_err(|_| ())?;
            if v == 0 {
                return Err(());
            }
            Ok(Some(Some(v)))
        }
        _ => Err(()),
    }
}

fn render(out: &mut Out, cur: &IrqStats, prev: Option<&IrqStats>) {
    let dt_ns = prev
        .map(|p| cur.uptime_ns.saturating_sub(p.uptime_ns))
        .unwrap_or(cur.uptime_ns)
        .max(1);
    let secs = cur.uptime_ns / 1_000_000_000;
    let cpus = (cur.cpu_count as usize).min(IRQ_CPUS_MAX);
    let _ = writeln!(
        out,
        "irqtop up {secs}s ({cpus} cpu{})",
        if cpus == 1 { "" } else { "s" }
    );
    let _ = writeln!(out, "CPU   WFI/s   TMR/s   IPI/s");
    for idx in 0..cpus {
        let c = &cur.cpus[idx];
        let (wfi, tmr, ipi) = match prev {
            Some(p) if idx < (p.cpu_count as usize).min(IRQ_CPUS_MAX) => (
                c.wfi_wakeups.saturating_sub(p.cpus[idx].wfi_wakeups),
                c.timer_irqs.saturating_sub(p.cpus[idx].timer_irqs),
                c.ipis.saturating_sub(p.cpus[idx].ipis),
            ),
            _ => (c.wfi_wakeups, c.timer_irqs, c.ipis),
        };
        let _ = writeln!(
            out,
            "{:>3} {} {} {}",
            idx,
            Rate(wfi, dt_ns),
            Rate(tmr, dt_ns),
            Rate(ipi, dt_ns)
        );
    }

    let n = (cur.irq_count as usize).min(IRQ_STATS_MAX);
    let mut rows = [(0usize, 0u64); IRQ_STATS_MAX];
    for (i, slot) in rows[..n].iter_mut().enumerate() {
        let entry = &cur.irqs[i];
        let delta = prev.map_or(entry.count, |p| {
            let pn = (p.irq_count as usize).min(IRQ_STATS_MAX);
            match p.irqs[..pn].iter().find(|e| e.intid == entry.intid) {
                Some(pe) => entry.count.saturating_sub(pe.count),
                None => entry.count,
            }
        });
        *slot = (i, delta);
    }
    rows[..n].sort_unstable_by(|&(ia, da), &(ib, db)| {
        let (a, b) = (&cur.irqs[ia], &cur.irqs[ib]);
        db.cmp(&da)
            .then(b.count.cmp(&a.count))
            .then(a.intid.cmp(&b.intid))
    });

    let _ = writeln!(out, "IRQ  NAME          RATE/s        TOTAL");
    for &(idx, delta) in &rows[..n] {
        let e = &cur.irqs[idx];
        let _ = writeln!(
            out,
            "{:>4} {:<12} {} {}",
            e.intid,
            entry_name(e),
            Rate(delta, dt_ns),
            Total(e.count),
        );
    }
    if cur.overflow_irqs > 0 {
        let _ = writeln!(out, "(+{} more irqs)", cur.overflow_irqs);
    }
}

fn entry_name(e: &IrqEntry) -> &str {
    let n = (e.name_len as usize).min(IRQ_NAME_MAX);
    if n == 0 {
        return "-";
    }
    let s = core::str::from_utf8(&e.name[..n]).unwrap_or("?");
    let mut cap = s.len().min(12);
    while !s.is_char_boundary(cap) {
        cap -= 1;
    }
    &s[..cap]
}

struct Rate(u64, u64);

impl fmt::Display for Rate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tenths = (self.0 as u128 * 10_000_000_000u128 / (self.1.max(1) as u128)) as u64;
        if tenths < 1_000_000 {
            let whole = tenths / 10;
            let frac = tenths % 10;
            // Fixed width 7: up to 5 digits + '.' + 1 digit ("99999.9").
            let mut buf = [b' '; 7];
            buf[6] = b'0' + frac as u8;
            buf[5] = b'.';
            let mut pos = 5;
            let mut v = whole;
            loop {
                pos -= 1;
                buf[pos] = b'0' + (v % 10) as u8;
                v /= 10;
                if v == 0 || pos == 0 {
                    break;
                }
            }
            let s = core::str::from_utf8(&buf).unwrap();
            f.write_str(s)
        } else {
            let per_sec = tenths / 10;
            if per_sec <= 9_999_999 {
                write!(f, "{per_sec:>7}")
            } else {
                write!(f, "{:>6}M", per_sec / 1_000_000)
            }
        }
    }
}

struct Total(u64);

impl fmt::Display for Total {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 <= 999_999_999_999 {
            write!(f, "{:>12}", self.0)
        } else {
            write!(f, "{:>11}G", self.0 / 1_000_000_000)
        }
    }
}
