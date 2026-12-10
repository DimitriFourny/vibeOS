//! PL031 real-time clock (QEMU `virt` has one): wall-clock time for `CLOCK_WALL`.
//!
//! The PL031 counts whole seconds since the Unix epoch (QEMU seeds it with the host's UTC
//! time). Sub-second resolution comes from the monotonic clock: wall = monotonic + `offset`.
//! Every read also samples the RTC and nudges `offset` so the estimate stays inside the second
//! the RTC reports; starting from the beginning of the first observed second, corrections only
//! move it forward, so after a few reads it converges to the true second boundary.
//!
//! Optional: with no PL031 in the device tree [`wall_ns`] returns `None`.

use crate::mm::mmio::MmioRegion;
use crate::sync::{Once, SpinLock};
use crate::{bootargs, dtb, info, mm, time, warn};

const RTCDR: usize = 0x000;
const RTCCR: usize = 0x00c;
const PERIPH_ID0: usize = 0xfe0;

const NS: i64 = 1_000_000_000;

struct Rtc {
    regs: Option<MmioRegion>,
    /// Wall-clock ns minus monotonic ns.
    offset: SpinLock<i64>,
}

static RTC: Once<Rtc> = Once::new();

/// `LATE_INIT` stage: finds and maps the PL031, or seeds wall-clock time from `wall=<secs>`.
pub fn init() {
    let fdt = dtb::get();
    let Some(node) = fdt.find_compatible("arm,pl031").next() else {
        if let Some(secs) = bootargs::value("wall").and_then(|v| v.parse::<u64>().ok()) {
            let mono = time::now_ns() as i64;
            let _ = RTC.set(Rtc {
                regs: None,
                offset: SpinLock::new(secs as i64 * NS - mono),
            });
            let (y, mo, d, h, mi, s) = civil(secs);
            info!(
                "rtc: seeded from bootargs wall={}, {:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
                secs, y, mo, d, h, mi, s
            );
        } else {
            info!("rtc: no PL031, wall clock unavailable");
        }
        return;
    };
    let Some((pa, len)) = node.reg().next() else {
        warn!("rtc: PL031 node without reg");
        return;
    };
    let regs = match mm::ioremap(pa as usize, (len as usize).max(0x1000)) {
        Ok(r) => r,
        Err(_) => {
            warn!("rtc: cannot map PL031 at {:#x}", pa);
            return;
        }
    };
    if regs.read32(PERIPH_ID0) & 0xff != 0x31 {
        warn!("rtc: device at {:#x} is not a PL031", pa);
        return;
    }
    if regs.read32(RTCCR) & 1 == 0 {
        regs.write32(RTCCR, 1);
    }
    let secs = regs.read32(RTCDR) as i64;
    let mono = time::now_ns() as i64;
    let _ = RTC.set(Rtc {
        regs: Some(regs),
        offset: SpinLock::new(secs * NS - mono),
    });
    let (y, mo, d, h, mi, s) = civil(secs as u64);
    info!(
        "rtc: PL031 at {:#x}, {:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
        pa, y, mo, d, h, mi, s
    );
}

/// Seeds the wall clock from an external RTC (e.g. Apple PMIC RTC) when neither
/// PL031 nor `wall=` has already initialized it. Returns `false` if already set or
/// if `wall_ns` overflows `i64`.
pub fn seed_wall_ns(wall_ns: u64, source: &str) -> bool {
    let Ok(wall_i64) = i64::try_from(wall_ns) else {
        warn!("rtc: {} timestamp {} ns out of i64 range", source, wall_ns);
        return false;
    };
    let mono = time::now_ns() as i64;
    let Some(offset) = wall_i64.checked_sub(mono) else {
        warn!("rtc: {} offset overflow", source);
        return false;
    };
    if RTC
        .set(Rtc {
            regs: None,
            offset: SpinLock::new(offset),
        })
        .is_err()
    {
        return false;
    }
    let (y, mo, d, h, mi, s) = civil(wall_ns / NS as u64);
    info!(
        "rtc: seeded from {}, {:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
        source, y, mo, d, h, mi, s
    );
    true
}

/// Nanoseconds since the Unix epoch (UTC), or `None` without an RTC.
pub fn wall_ns() -> Option<u64> {
    let r = RTC.get()?;
    let mut off = r.offset.lock();
    let mono = time::now_ns() as i64;
    if let Some(regs) = r.regs {
        let lo = regs.read32(RTCDR) as i64 * NS;
        let hi = lo + NS - 1;
        let est = mono + *off;
        if est < lo {
            *off = lo - mono;
        } else if est > hi {
            *off = hi - mono;
        }
    }
    Some((mono + *off) as u64)
}

pub fn available() -> bool {
    RTC.get().is_some()
}

/// `(year, month, day, hour, minute, second)` of a Unix time (proleptic Gregorian, UTC).
pub fn civil(secs: u64) -> (u32, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Howard Hinnant's days_from_civil inverse.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (
        y as u32,
        m as u32,
        d as u32,
        (rem / 3600) as u32,
        (rem / 60 % 60) as u32,
        (rem % 60) as u32,
    )
}

crate::ktest!(
    fn rtc_civil_and_wall_clock() {
        assert_eq!(civil(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(civil(951_782_400), (2000, 2, 29, 0, 0, 0));
        assert_eq!(civil(1_700_000_000), (2023, 11, 14, 22, 13, 20));
        assert_eq!(civil(4_102_444_799), (2099, 12, 31, 23, 59, 59));
        let Some(a) = wall_ns() else {
            crate::kprint!("  no RTC, skipped\n");
            return;
        };
        // After 2020-01-01 and before 2100.
        assert!(a > 1_577_836_800 * NS as u64 && a < 4_102_444_800 * NS as u64);
        crate::sched::sleep(core::time::Duration::from_millis(5));
        let b = wall_ns().unwrap();
        let d = b.saturating_sub(a);
        assert!(
            (4_000_000..1_100_000_000).contains(&d),
            "wall clock advanced {} ns in 5 ms",
            d
        );
    }
);
