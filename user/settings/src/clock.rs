//! Time zone presets and the texts of the live clock.

use alloc::format;
use alloc::string::String;

use vibe_rt::time::DateTime;

/// Named fixed offsets offered in the zone dropdown (minutes east of UTC). There is no zone
/// database: daylight-saving time is not applied.
pub const ZONES: [(i32, &str); 12] = [
    (-480, "Los Angeles"),
    (-300, "New York"),
    (-180, "S\u{e3}o Paulo"),
    (0, "London, UTC"),
    (60, "Paris, Berlin"),
    (120, "Athens, Cairo"),
    (180, "Moscow, Istanbul"),
    (330, "Mumbai"),
    (480, "Singapore, Beijing"),
    (540, "Tokyo"),
    (600, "Sydney"),
    (720, "Auckland"),
];

/// Index of the "Custom offset" entry (after the presets).
pub const CUSTOM: usize = ZONES.len();

/// Smallest / largest offset of the custom slider (the compositor's accepted range).
pub const MIN_OFFSET: i32 = -12 * 60;
pub const MAX_OFFSET: i32 = 14 * 60;

/// `UTC+05:30` (with a real minus sign).
pub fn offset_text(minutes: i32) -> String {
    let a = minutes.unsigned_abs();
    let sign = if minutes < 0 { '\u{2212}' } else { '+' };
    format!("UTC{}{:02}:{:02}", sign, a / 60, a % 60)
}

/// Dropdown entries: "Paris, Berlin (UTC+01:00)", ..., "Custom offset".
pub fn zone_items() -> [String; ZONES.len() + 1] {
    core::array::from_fn(|i| match ZONES.get(i) {
        Some((m, name)) => format!("{} ({})", name, offset_text(*m)),
        None => String::from("Custom offset"),
    })
}

/// The dropdown entry for an offset.
pub fn zone_index(minutes: i32) -> usize {
    ZONES
        .iter()
        .position(|(m, _)| *m == minutes)
        .unwrap_or(CUSTOM)
}

/// The zone caption under the clock: "Paris, Berlin · UTC+01:00".
pub fn zone_caption(minutes: i32) -> String {
    match ZONES.iter().find(|(m, _)| *m == minutes) {
        Some((_, name)) => format!("{} \u{b7} {}", name, offset_text(minutes)),
        None => offset_text(minutes),
    }
}

/// Local broken-down time for a UTC wall clock (ns) and a zone.
pub fn local(wall_ns: u64, tz_minutes: i32) -> DateTime {
    let ns = wall_ns as i128 + tz_minutes as i128 * 60_000_000_000;
    DateTime::from_unix_ns(ns.max(0) as u64)
}

/// "14:05:09" or "2:05:09 PM".
pub fn time_text(t: &DateTime, h24: bool) -> String {
    if h24 {
        format!("{:02}:{:02}:{:02}", t.hour, t.minute, t.second)
    } else {
        let h = (t.hour + 11) % 12 + 1;
        let ampm = if t.hour < 12 { "AM" } else { "PM" };
        format!("{}:{:02}:{:02} {}", h, t.minute, t.second, ampm)
    }
}

/// "Monday 30 November 2026".
pub fn date_text(t: &DateTime) -> String {
    const DAYS: [&str; 7] = [
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
    ];
    const MONTHS: [&str; 12] = [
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
    format!(
        "{} {} {} {}",
        DAYS[t.weekday as usize % 7],
        t.day,
        MONTHS[(t.month as usize + 11) % 12],
        t.year
    )
}
