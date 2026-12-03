//! Pure helpers of the small builtins: path components and durations.

use core::time::Duration;

/// `basename`'s rule: the last component, trailing slashes ignored (`/` stays `/`).
pub fn basename(p: &str) -> &str {
    let t = p.trim_end_matches('/');
    if t.is_empty() {
        return if p.is_empty() { "" } else { "/" };
    }
    t.rsplit('/').next().unwrap_or(t)
}

/// `dirname`'s rule: everything before the last component (`.` if none, `/` at the root).
pub fn dirname(p: &str) -> &str {
    let t = p.trim_end_matches('/');
    if t.is_empty() {
        return if p.starts_with('/') { "/" } else { "." };
    }
    match t.rfind('/') {
        None => ".",
        Some(i) => {
            let d = t[..i].trim_end_matches('/');
            if d.is_empty() { "/" } else { d }
        }
    }
}

/// `1`, `0.25`, `2m`, `1.5h`.
pub fn duration(a: &str) -> Option<Duration> {
    let (num, unit) = match a.as_bytes().last()? {
        b's' => (&a[..a.len() - 1], 1),
        b'm' => (&a[..a.len() - 1], 60),
        b'h' => (&a[..a.len() - 1], 3600),
        b'd' => (&a[..a.len() - 1], 86400),
        _ => (a, 1),
    };
    let (int, frac) = num.split_once('.').unwrap_or((num, ""));
    if (int.is_empty() && frac.is_empty())
        || !int.bytes().all(|b| b.is_ascii_digit())
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let secs: u64 = if int.is_empty() { 0 } else { int.parse().ok()? };
    let mut nanos: u64 = 0;
    for (i, d) in frac.bytes().take(9).enumerate() {
        nanos += (d - b'0') as u64 * 10u64.pow(8 - i as u32);
    }
    let total = Duration::new(secs, nanos as u32);
    total.checked_mul(unit)
}
