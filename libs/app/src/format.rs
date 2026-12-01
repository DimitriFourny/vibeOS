//! Human formatting shared by the desktop's apps (Files, the file dialogs): sizes, counts
//! and file dates relative to today in the desktop's time zone and 12/24-hour clock. Pure
//! (no syscalls): the caller passes the current time and the settings.

use alloc::format;
use alloc::string::String;

const UNITS: [&str; 5] = ["KB", "MB", "GB", "TB", "PB"];

/// `0 bytes`, `1 byte`, `999 bytes`, `1.5 KB`, `12 KB`, `3.4 MB` (binary units: 1 KB =
/// 1024 bytes; one decimal below 10, rounded to the nearest).
pub fn size(bytes: u64) -> String {
    if bytes < 1024 {
        return if bytes == 1 {
            String::from("1 byte")
        } else {
            format!("{bytes} bytes")
        };
    }
    let mut unit = 0;
    let mut scale: u64 = 1024;
    while unit + 1 < UNITS.len() && bytes / scale >= 1024 {
        scale *= 1024;
        unit += 1;
    }
    // Tenths of the unit, rounded (u128: no overflow near the top of u64).
    let tenths = ((bytes as u128 * 10 + scale as u128 / 2) / scale as u128) as u64;
    if tenths < 100 {
        format!("{}.{} {}", tenths / 10, tenths % 10, UNITS[unit])
    } else {
        format!("{} {}", (tenths + 5) / 10, UNITS[unit])
    }
}

/// `1,234,567` (exact byte counts in the properties dialog).
pub fn grouped(n: u64) -> String {
    let digits = format!("{n}");
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (k, c) in digits.chars().enumerate() {
        if k > 0 && (digits.len() - k).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `Empty`, `1 item`, `12 items` (the size column of a folder: its entry count).
pub fn items(n: u64) -> String {
    match n {
        0 => String::from("Empty"),
        1 => String::from("1 item"),
        n => format!("{n} items"),
    }
}

/// `1 file` / `3 files` style counts.
pub fn count(n: u64, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const MONTHS_LONG: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const DAYS: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];

/// (year, month 1..=12, day 1..=31) of a day number since 1970-01-01.
fn civil(days: i64) -> (i64, u32, u32) {
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// Turns file times (ns since the Unix epoch, UTC) into local, relative dates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Clock {
    /// Local offset from UTC in seconds.
    pub tz_s: i64,
    /// Today's local day number (days since 1970-01-01).
    pub today: i64,
    /// 24-hour times (`false`: 12-hour with AM/PM, the desktop's `clock_24h` setting).
    pub h24: bool,
}

impl Default for Clock {
    fn default() -> Clock {
        Clock::new(0, 0)
    }
}

impl Clock {
    /// `now_ns`: current UTC time (0 if unknown); `tz_minutes`: local offset east of UTC.
    /// 24-hour times (see [`Clock::with_24h`]).
    pub fn new(now_ns: u64, tz_minutes: i32) -> Clock {
        let tz_s = tz_minutes as i64 * 60;
        let today = if now_ns == 0 {
            i64::MIN / 2
        } else {
            (now_ns / 1_000_000_000) as i64 + tz_s
        }
        .div_euclid(86_400);
        Clock {
            tz_s,
            today,
            h24: true,
        }
    }

    /// The same clock with 24-hour (`true`) or 12-hour times.
    pub fn with_24h(mut self, on: bool) -> Clock {
        self.h24 = on;
        self
    }

    /// `14:03` or `2:03 PM` (`sec`: seconds into the day); with `:ss` if `secs`.
    fn time(&self, sec: i64, secs: bool) -> String {
        let (h, m, s) = (sec / 3600, sec / 60 % 60, sec % 60);
        if self.h24 {
            return if secs {
                format!("{h:02}:{m:02}:{s:02}")
            } else {
                format!("{h:02}:{m:02}")
            };
        }
        let (h12, ampm) = (
            if h % 12 == 0 { 12 } else { h % 12 },
            if h < 12 { "AM" } else { "PM" },
        );
        if secs {
            format!("{h12}:{m:02}:{s:02} {ampm}")
        } else {
            format!("{h12}:{m:02} {ampm}")
        }
    }

    /// The widest text [`Clock::short`] can produce (to size a column so it never elides).
    pub fn widest_short(&self) -> &'static str {
        if self.h24 {
            "Yesterday, 00:00"
        } else {
            "Yesterday, 12:00 PM"
        }
    }

    fn local(&self, ns: u64) -> (i64, i64) {
        let s = (ns / 1_000_000_000) as i64 + self.tz_s;
        (s.div_euclid(86_400), s.rem_euclid(86_400))
    }

    /// The list's date column: `Today, 14:03`, `Yesterday, 09:12`, `28 Nov, 14:03` (this
    /// year), `28 Nov 2025` (other years), `—` when unknown (the system image has no times).
    pub fn short(&self, ns: u64) -> String {
        if ns == 0 {
            return String::from("\u{2014}");
        }
        let (day, sec) = self.local(ns);
        if day == self.today {
            return format!("Today, {}", self.time(sec, false));
        }
        if day == self.today - 1 {
            return format!("Yesterday, {}", self.time(sec, false));
        }
        let (y, mo, d) = civil(day);
        let (ty, _, _) = civil(self.today);
        if y == ty {
            format!("{d} {}, {}", MONTHS[mo as usize - 1], self.time(sec, false))
        } else {
            format!("{d} {} {y}", MONTHS[mo as usize - 1])
        }
    }

    /// The properties dialog: `Monday 30 November 2026, 14:03:22`, or `Unknown`.
    pub fn long(&self, ns: u64) -> String {
        if ns == 0 {
            return String::from("Unknown");
        }
        let (day, sec) = self.local(ns);
        let (y, mo, d) = civil(day);
        let wd = (day + 3).rem_euclid(7) as usize; // 1970-01-01 was a Thursday
        format!(
            "{} {d} {} {y}, {}",
            DAYS[wd],
            MONTHS_LONG[mo as usize - 1],
            self.time(sec, true)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(size(0), "0 bytes");
        assert_eq!(size(1), "1 byte");
        assert_eq!(size(1023), "1023 bytes");
        assert_eq!(size(1024), "1.0 KB");
        assert_eq!(size(1536), "1.5 KB");
        assert_eq!(size(10 * 1024 - 1), "10 KB");
        assert_eq!(size(12_345), "12 KB");
        assert_eq!(size(64 << 20), "64 MB");
        assert_eq!(size(3_650_000), "3.5 MB");
        assert_eq!(size(5 << 30), "5.0 GB");
        assert_eq!(size(u64::MAX), "16384 PB");
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1234567), "1,234,567");
        assert_eq!(items(0), "Empty");
        assert_eq!(items(1), "1 item");
        assert_eq!(items(12), "12 items");
        assert_eq!(count(1, "file", "files"), "1 file");
        assert_eq!(count(2, "file", "files"), "2 files");
    }

    #[test]
    fn dates() {
        // 2026-11-30 12:00 UTC, a Monday.
        let now = 1_796_040_000u64 * 1_000_000_000;
        let c = Clock::new(now, 60);
        assert_eq!(c.long(now), "Monday 30 November 2026, 13:00:00");
        assert_eq!(c.short(now), "Today, 13:00");
        assert_eq!(c.short(now - 86_400 * 1_000_000_000), "Yesterday, 13:00");
        assert_eq!(c.short(now - 3 * 86_400 * 1_000_000_000), "27 Nov, 13:00");
        assert_eq!(c.short(now - 400 * 86_400 * 1_000_000_000), "26 Oct 2025");
        assert_eq!(c.short(0), "\u{2014}");
        assert_eq!(c.long(0), "Unknown");
        // 23:30 UTC is already tomorrow at UTC+1.
        let late = now + 11 * 3600 * 1_000_000_000 + 30 * 60 * 1_000_000_000;
        assert_eq!(c.short(late), "1 Dec, 00:30");
        // West of UTC, and an unknown "now" never says Today.
        let w = Clock::new(now, -300);
        assert_eq!(w.short(now), "Today, 07:00");
        assert_eq!(Clock::new(0, 0).short(now), "30 Nov 2026");
        assert_eq!(
            c.long(86_400 * 1_000_000_000 * 59),
            "Sunday 1 March 1970, 01:00:00"
        );
        // 12-hour clock.
        let c12 = c.with_24h(false);
        assert_eq!(c12.short(now), "Today, 1:00 PM");
        assert_eq!(c12.short(late), "1 Dec, 12:30 AM");
        assert_eq!(c12.long(now), "Monday 30 November 2026, 1:00:00 PM");
        assert_eq!(c12.short(now - 11 * 3600 * 1_000_000_000), "Today, 2:00 AM");
        assert!(c12.widest_short().len() >= c12.short(now - 86_400 * 1_000_000_000).len());
    }
}
