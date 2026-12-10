//! The desktop preferences file and where settings come from.
//!
//! **File** ([`PATH`], on the persistent `/data` volume): small and human-readable, one
//! `key = value` per line, `#` starts a comment line, blank lines are kept. Known keys:
//!
//! | key | values | default |
//! |---|---|---|
//! | `theme` | `light`, `dark` | `light` |
//! | `keyboard` | `us`, `fr` (also `qwerty`, `azerty`) | `us` |
//! | `timezone` | offset from UTC: `+01:00`, `-05:30` or minutes (`60`) | `+00:00` |
//! | `reduce_motion` | `true`/`false` (`yes`/`no`, `on`/`off`, `1`/`0`) | `false` |
//! | `clock_24h` | the same booleans | `true` |
//! | `scale` | UI scale in percent: `100`, `125`, `150`, `175`, `200` | `100` |
//! | `resolution` | screen mode `WIDTHxHEIGHT` (`1920x1200`) | the mode the display booted in |
//! | `orientation` | clockwise rotation: `0`, `90`, `180`, `270` | `0` |
//!
//! Parsing is total and tolerant: garbage (binary bytes, lines without `=`, bad values, a file
//! larger than [`MAX_FILE`]) is skipped with a warning and the setting keeps its default, so
//! a corrupt file can never stop the desktop. Rewriting ([`Prefs::set`] + [`Prefs::to_text`])
//! keeps comments, blank lines and unknown keys in place and drops only unreadable lines.
//!
//! **Precedence** ([`resolve`]): built-in defaults < `hosttz=` on the command line (the host's
//! zone, a default only) < the file < explicit command-line options (`theme=`, `kbd=`, `tz=`,
//! `reducemotion`, `clock=`, `scale=`, `res=`, `orientation=`/`rotate=`/`rot=`). Command-line values apply to that boot only: the host persists
//! only settings the user changes ([`crate::HostAction::SettingChanged`] → [`store`]).

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use vibe_proto::{Resolution, Setting, Settings, MAX_MODE_SIDE, ROTATIONS, SCALES, TZ_MAX_MINUTES, TZ_MIN_MINUTES};

use crate::keymap::Layout;

/// Where the desktop preferences live.
pub const PATH: &str = "/data/etc/desktop.conf";
/// Larger files are ignored (with a warning): the real file is a few hundred bytes.
pub const MAX_FILE: usize = 16 * 1024;
/// Longer lines are unreadable.
const MAX_LINE: usize = 512;

/// Key of the theme.
pub const KEY_THEME: &str = "theme";
/// Key of the keyboard layout.
pub const KEY_KEYBOARD: &str = "keyboard";
/// Key of the time zone.
pub const KEY_TIMEZONE: &str = "timezone";
/// Key of reduce motion.
pub const KEY_REDUCE_MOTION: &str = "reduce_motion";
/// Key of the 24-hour clock.
pub const KEY_CLOCK_24H: &str = "clock_24h";
/// Key of the UI scale.
pub const KEY_SCALE: &str = "scale";
/// Key of the screen resolution.
pub const KEY_RESOLUTION: &str = "resolution";
/// Key of the screen orientation (rotation in degrees).
pub const KEY_ORIENTATION: &str = "orientation";

const HEADER: &str =
    "# vibeOS desktop preferences (written by the Settings app; edits are kept).\n";

#[derive(Clone, Debug, PartialEq, Eq)]
enum Line {
    /// Comment or blank line, kept verbatim.
    Text(String),
    Entry {
        key: String,
        value: String,
    },
}

/// A parsed preferences file: its lines in order (unknown keys and comments included).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Prefs {
    lines: Vec<Line>,
}

fn valid_key(k: &str) -> bool {
    !k.is_empty()
        && k.len() <= 64
        && k.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

impl Prefs {
    /// An empty document.
    pub fn new() -> Prefs {
        Prefs::default()
    }

    /// Parses a file. Never fails: unreadable lines are dropped and described in `warnings`
    /// (`"line 3: ..."`).
    pub fn parse(bytes: &[u8], warnings: &mut Vec<String>) -> Prefs {
        let mut p = Prefs::new();
        if bytes.len() > MAX_FILE {
            warnings.push(format!(
                "{} bytes, larger than {}: ignored",
                bytes.len(),
                MAX_FILE
            ));
            return p;
        }
        if bytes.is_empty() {
            return p;
        }
        for (n, raw) in bytes.split(|&b| b == b'\n').enumerate() {
            let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
            let bad = |why: &str, w: &mut Vec<String>| w.push(format!("line {}: {}", n + 1, why));
            let Ok(line) = core::str::from_utf8(raw) else {
                bad("not UTF-8", warnings);
                continue;
            };
            if line.len() > MAX_LINE || line.chars().any(|c| c.is_control() && c != '\t') {
                bad("unreadable", warnings);
                continue;
            }
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') {
                p.lines.push(Line::Text(t.to_string()));
                continue;
            }
            let Some((k, v)) = t.split_once('=') else {
                bad("expected 'key = value'", warnings);
                continue;
            };
            // "key = value # note": an inline comment needs a blank before '#'.
            let v = v.trim();
            let v = if v.starts_with('#') {
                ""
            } else {
                v.split(" #").next().unwrap_or("").trim_end()
            };
            let k = k.trim();
            if !valid_key(k) {
                bad("bad key", warnings);
                continue;
            }
            p.lines.push(Line::Entry {
                key: k.to_string(),
                value: v.to_string(),
            });
        }
        // The split yields an empty last piece for a final newline: not a blank line.
        if bytes.ends_with(b"\n") && p.lines.last() == Some(&Line::Text(String::new())) {
            p.lines.pop();
        }
        p
    }

    /// The value of `key` (the last occurrence wins).
    pub fn get(&self, key: &str) -> Option<&str> {
        self.lines.iter().rev().find_map(|l| match l {
            Line::Entry { key: k, value } if k == key => Some(value.as_str()),
            _ => None,
        })
    }

    /// Sets `key` in place (the last occurrence; earlier duplicates are removed), or appends
    /// it. `key` must be a plain identifier and `value` a single line.
    pub fn set(&mut self, key: &str, value: &str) {
        debug_assert!(valid_key(key) && !value.contains('\n'));
        let value: String = value.chars().filter(|c| !c.is_control()).collect();
        let last = self
            .lines
            .iter()
            .rposition(|l| matches!(l, Line::Entry { key: k, .. } if k == key));
        match last {
            Some(i) => {
                self.lines[i] = Line::Entry {
                    key: key.to_string(),
                    value,
                };
                let mut j = 0;
                self.lines.retain(|l| {
                    let keep = j >= i || !matches!(l, Line::Entry { key: k, .. } if k == key);
                    j += 1;
                    keep
                });
            }
            None => {
                if self.lines.is_empty() {
                    self.lines.push(Line::Text(HEADER.trim_end().to_string()));
                }
                self.lines.push(Line::Entry {
                    key: key.to_string(),
                    value,
                });
            }
        }
    }

    /// The file contents.
    pub fn to_text(&self) -> String {
        let mut s = String::new();
        for l in &self.lines {
            match l {
                Line::Text(t) => s.push_str(t),
                Line::Entry { key, value } => {
                    s.push_str(key);
                    s.push_str(" = ");
                    s.push_str(value);
                }
            }
            s.push('\n');
        }
        s
    }
}

// ---------------------------------------------------------------------------------------------
// Values

/// Parses a boolean (`true/false`, `yes/no`, `on/off`, `1/0`, any case).
pub fn parse_bool(v: &str) -> Option<bool> {
    const T: [&str; 4] = ["true", "yes", "on", "1"];
    const F: [&str; 4] = ["false", "no", "off", "0"];
    let v = v.trim();
    if T.iter().any(|t| v.eq_ignore_ascii_case(t)) {
        Some(true)
    } else if F.iter().any(|f| v.eq_ignore_ascii_case(f)) {
        Some(false)
    } else {
        None
    }
}

fn parse_int(s: &str) -> Option<i32> {
    let (neg, d) = match s.as_bytes().first()? {
        b'-' => (true, &s[1..]),
        b'+' => (false, &s[1..]),
        _ => (false, s),
    };
    if d.is_empty() || d.len() > 6 || !d.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let v: i32 = d.parse().ok()?;
    Some(if neg { -v } else { v })
}

/// Parses a UTC offset: `+05:30`, `-8:00`, `UTC+1`, `UTC-03:30` or plain minutes (`330`).
/// Returns minutes east of UTC (not range-checked).
pub fn parse_offset(v: &str) -> Option<i32> {
    let v = v.trim();
    let named = ["UTC", "utc", "GMT", "gmt"]
        .iter()
        .find_map(|p| v.strip_prefix(p));
    if named == Some("") {
        return Some(0);
    }
    let v = named.unwrap_or(v);
    let Some((h, m)) = v.split_once(':') else {
        // "UTC+1" means hours; a bare number means minutes.
        let n = parse_int(v)?;
        return if named.is_some() {
            n.checked_mul(60)
        } else {
            Some(n)
        };
    };
    let hours = parse_int(h)?;
    let mins = parse_int(m)?;
    if !(0..60).contains(&mins) || m.starts_with(['+', '-']) || m.len() != 2 {
        return None;
    }
    let neg = h.starts_with('-');
    let total = hours.abs() * 60 + mins;
    Some(if neg { -total } else { total })
}

/// Formats minutes east of UTC as `+05:30` / `-08:00`.
pub fn format_offset(minutes: i32) -> String {
    let sign = if minutes < 0 { '-' } else { '+' };
    let a = minutes.unsigned_abs();
    format!("{}{:02}:{:02}", sign, a / 60, a % 60)
}

/// The file key and value text for a setting.
pub fn entry(s: &Setting) -> (&'static str, String) {
    let b = |v: bool| String::from(if v { "true" } else { "false" });
    match s {
        Setting::Dark(d) => (KEY_THEME, String::from(if *d { "dark" } else { "light" })),
        Setting::Layout(l) => (KEY_KEYBOARD, l.to_ascii_lowercase()),
        Setting::TzMinutes(m) => (KEY_TIMEZONE, format_offset(*m)),
        Setting::ReduceMotion(v) => (KEY_REDUCE_MOTION, b(*v)),
        Setting::Clock24h(v) => (KEY_CLOCK_24H, b(*v)),
        Setting::Scale(v) => (KEY_SCALE, format!("{}", v)),
        Setting::Resolution { w, h } => (KEY_RESOLUTION, format!("{}x{}", w, h)),
        Setting::Rotation(deg) => (KEY_ORIENTATION, format!("{}", deg)),
    }
}

/// Records a changed setting in the document (to be written back).
pub fn store(p: &mut Prefs, s: &Setting) {
    let (k, v) = entry(s);
    p.set(k, &v);
}

/// Applies the file's known keys over `s`; bad values are described in `warnings` and leave
/// the setting unchanged.
pub fn apply_file(p: &Prefs, s: &mut Settings, warnings: &mut Vec<String>) {
    let mut bad = |k: &str, v: &str| warnings.push(format!("bad value '{}' for '{}'", v, k));
    if let Some(v) = p.get(KEY_THEME) {
        match v.to_ascii_lowercase().as_str() {
            "dark" => s.dark = true,
            "light" => s.dark = false,
            _ => bad(KEY_THEME, v),
        }
    }
    if let Some(v) = p.get(KEY_KEYBOARD) {
        match Layout::from_code(v) {
            Some(l) => s.layout = l.code().to_string(),
            None => bad(KEY_KEYBOARD, v),
        }
    }
    if let Some(v) = p.get(KEY_TIMEZONE) {
        match parse_offset(v) {
            Some(m) if (TZ_MIN_MINUTES..=TZ_MAX_MINUTES).contains(&m) => s.tz_minutes = m,
            _ => bad(KEY_TIMEZONE, v),
        }
    }
    if let Some(v) = p.get(KEY_REDUCE_MOTION) {
        match parse_bool(v) {
            Some(b) => s.reduce_motion = b,
            None => bad(KEY_REDUCE_MOTION, v),
        }
    }
    if let Some(v) = p.get(KEY_CLOCK_24H) {
        match parse_bool(v) {
            Some(b) => s.clock_24h = b,
            None => bad(KEY_CLOCK_24H, v),
        }
    }
    if let Some(v) = p.get(KEY_SCALE) {
        match parse_scale(v) {
            Some(k) => s.scale = k,
            None => bad(KEY_SCALE, v),
        }
    }
    if let Some(v) = p.get(KEY_RESOLUTION) {
        match parse_resolution(v) {
            Some(r) => s.resolution = r,
            None => bad(KEY_RESOLUTION, v),
        }
    }
    if let Some(v) = p.get(KEY_ORIENTATION) {
        match parse_rotation(v) {
            Some(r) => s.rotation = r,
            None => bad(KEY_ORIENTATION, v),
        }
    }
}

/// Parses a clockwise rotation in degrees (`0`, `90`, `180`, `270`), with an optional `°`.
pub fn parse_rotation(v: &str) -> Option<u16> {
    let v = v.trim();
    let v = v.strip_suffix('°').unwrap_or(v).trim_end();
    let n = parse_int(v)?;
    ROTATIONS.iter().copied().find(|&r| r as i32 == n)
}

/// Parses a UI scale: one of [`vibe_proto::SCALES`], with an optional `%`.
pub fn parse_scale(v: &str) -> Option<u16> {
    let v = v.trim();
    let v = v.strip_suffix('%').unwrap_or(v).trim_end();
    let n = parse_int(v)?;
    SCALES.iter().copied().find(|&s| s as i32 == n)
}

/// Parses a screen mode `WIDTHxHEIGHT` within the protocol's limits (at least 320x240, at
/// most [`vibe_proto::MAX_MODE_SIDE`] a side).
pub fn parse_resolution(v: &str) -> Option<Resolution> {
    Resolution::parse(v).filter(|r| r.width >= 320 && r.height >= 240 && r.width <= MAX_MODE_SIDE && r.height <= MAX_MODE_SIDE)
}

// ---------------------------------------------------------------------------------------------
// Command line

/// Settings given on the kernel command line (`None`: not given).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Overrides {
    /// `theme=light|dark`.
    pub dark: Option<bool>,
    /// `kbd=us|fr`.
    pub layout: Option<Layout>,
    /// `tz=<minutes>`: explicit zone (wins over the file).
    pub tz_minutes: Option<i32>,
    /// `hosttz=<minutes>`: the host's zone, used only when the file sets none.
    pub host_tz_minutes: Option<i32>,
    /// `reducemotion` (or `reducemotion=on|off`).
    pub reduce_motion: Option<bool>,
    /// `clock=24|12`.
    pub clock_24h: Option<bool>,
    /// `scale=150`.
    pub scale: Option<u16>,
    /// `res=1920x1200`.
    pub resolution: Option<Resolution>,
    /// `orientation=90` / `rotate=90` / `rot=90`.
    pub rotation: Option<u16>,
}

impl Overrides {
    /// Picks the settings tokens out of the command line (others are ignored); malformed
    /// ones are described in `warnings`.
    pub fn parse<'a>(args: impl Iterator<Item = &'a str>, warnings: &mut Vec<String>) -> Overrides {
        let mut o = Overrides::default();
        let tz = |v: &str, w: &mut Vec<String>, k: &str| match parse_offset(v) {
            Some(m) if (-24 * 60..=24 * 60).contains(&m) => Some(m),
            _ => {
                w.push(format!("bad {}={} (minutes east of UTC)", k, v));
                None
            }
        };
        for a in args {
            match a.split_once('=') {
                Some(("kbd", v)) => match Layout::from_code(v) {
                    Some(l) => o.layout = Some(l),
                    None => warnings.push(format!("unknown keyboard layout '{}'", v)),
                },
                Some(("theme", v)) => match v {
                    "dark" => o.dark = Some(true),
                    "light" => o.dark = Some(false),
                    _ => warnings.push(format!("unknown theme '{}'", v)),
                },
                Some(("tz", v)) => o.tz_minutes = tz(v, warnings, "tz").or(o.tz_minutes),
                Some(("hosttz", v)) => {
                    o.host_tz_minutes = tz(v, warnings, "hosttz").or(o.host_tz_minutes)
                }
                Some(("reducemotion" | "reduce_motion", v)) => match parse_bool(v) {
                    Some(b) => o.reduce_motion = Some(b),
                    None => warnings.push(format!("bad reducemotion={}", v)),
                },
                Some(("clock", v)) => match v {
                    "24" | "24h" => o.clock_24h = Some(true),
                    "12" | "12h" => o.clock_24h = Some(false),
                    _ => warnings.push(format!("bad clock={} (12 or 24)", v)),
                },
                Some(("scale", v)) => match parse_scale(v) {
                    Some(k) => o.scale = Some(k),
                    None => warnings.push(format!("bad scale={} (100, 125, 150, 175 or 200)", v)),
                },
                Some(("res", v)) => match parse_resolution(v) {
                    Some(r) => o.resolution = Some(r),
                    None => warnings.push(format!("bad res={} (WIDTHxHEIGHT)", v)),
                },
                Some((k @ ("orientation" | "rotate" | "rot"), v)) => match parse_rotation(v) {
                    Some(r) => o.rotation = Some(r),
                    None => warnings.push(format!("bad {}={} (0, 90, 180 or 270)", k, v)),
                },
                _ if a == "reducemotion" || a == "reduce_motion" => o.reduce_motion = Some(true),
                _ => {}
            }
        }
        o
    }
}

/// Where the desktop's settings came from at startup.
#[derive(Clone, Debug)]
pub struct Resolved {
    /// The effective settings.
    pub settings: Settings,
    /// The file as read (to be updated and written back on changes).
    pub prefs: Prefs,
    /// Problems with the file (the command line's are not included).
    pub file_warnings: Vec<String>,
}

/// Resolves the startup settings: defaults < `hosttz=` < `file` (its bytes, `None` if there
/// is none) < explicit overrides.
pub fn resolve(file: Option<&[u8]>, o: &Overrides) -> Resolved {
    let mut s = Settings::default();
    if let Some(m) = o.host_tz_minutes {
        s.tz_minutes = m;
    }
    let mut warnings = Vec::new();
    let prefs = file
        .map(|b| Prefs::parse(b, &mut warnings))
        .unwrap_or_default();
    apply_file(&prefs, &mut s, &mut warnings);
    if let Some(d) = o.dark {
        s.dark = d;
    }
    if let Some(l) = o.layout {
        s.layout = l.code().to_string();
    }
    if let Some(m) = o.tz_minutes {
        s.tz_minutes = m;
    }
    if let Some(r) = o.reduce_motion {
        s.reduce_motion = r;
    }
    if let Some(c) = o.clock_24h {
        s.clock_24h = c;
    }
    if let Some(k) = o.scale {
        s.scale = k;
    }
    if let Some(r) = o.resolution {
        s.resolution = r;
    }
    if let Some(r) = o.rotation {
        s.rotation = r;
    }
    Resolved {
        settings: s,
        prefs,
        file_warnings: warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn parse(t: &str) -> (Prefs, Vec<String>) {
        let mut w = Vec::new();
        (Prefs::parse(t.as_bytes(), &mut w), w)
    }

    #[test]
    fn round_trip_keeps_comments_and_unknown_keys() {
        let text = "# mine\n\ntheme = dark\nwallpaper = waves\n  keyboard=fr  \n# end\n";
        let (mut p, w) = parse(text);
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(p.get("theme"), Some("dark"));
        assert_eq!(p.get("keyboard"), Some("fr"));
        assert_eq!(p.get("wallpaper"), Some("waves"));
        assert_eq!(
            p.to_text(),
            "# mine\n\ntheme = dark\nwallpaper = waves\nkeyboard = fr\n# end\n"
        );
        store(&mut p, &Setting::Dark(false));
        store(&mut p, &Setting::TzMinutes(-330));
        assert_eq!(
            p.to_text(),
            "# mine\n\ntheme = light\nwallpaper = waves\nkeyboard = fr\n# end\ntimezone = -05:30\n"
        );
        // Idempotent: parsing what we wrote gives the same document.
        let (q, w) = parse(&p.to_text());
        assert!(w.is_empty());
        assert_eq!(q, p);
    }

    #[test]
    fn new_file_gets_a_header_and_duplicates_collapse() {
        let mut p = Prefs::new();
        store(&mut p, &Setting::Layout("fr".into()));
        assert_eq!(p.to_text(), format!("{}keyboard = fr\n", HEADER));
        let (mut p, _) = parse("theme = dark\nx = 1\ntheme = light\n");
        assert_eq!(p.get("theme"), Some("light"));
        p.set("theme", "dark");
        assert_eq!(p.to_text(), "x = 1\ntheme = dark\n");
    }

    #[test]
    fn values_and_precedence() {
        let file = b"theme = dark\nkeyboard = AZERTY\ntimezone = +05:30\nreduce_motion = yes\nclock_24h = off\n";
        let r = resolve(Some(file), &Overrides::default());
        assert!(r.file_warnings.is_empty(), "{:?}", r.file_warnings);
        assert_eq!(
            r.settings,
            Settings {
                dark: true,
                layout: "fr".into(),
                tz_minutes: 330,
                reduce_motion: true,
                clock_24h: false,
                ..Settings::default()
            }
        );
        // No file: defaults (host zone as the default zone).
        let o = Overrides {
            host_tz_minutes: Some(60),
            ..Overrides::default()
        };
        assert_eq!(
            resolve(None, &o).settings,
            Settings {
                tz_minutes: 60,
                ..Settings::default()
            }
        );
        // The file beats the host zone; explicit options beat the file.
        assert_eq!(resolve(Some(file), &o).settings.tz_minutes, 330);
        let mut w = Vec::new();
        let o = Overrides::parse(
            "console=ttyAMA0 theme=light kbd=us tz=-300 hosttz=60 clock=24 wmlog".split(' '),
            &mut w,
        );
        assert!(w.is_empty(), "{w:?}");
        let r = resolve(Some(file), &o);
        assert_eq!(
            r.settings,
            Settings {
                dark: false,
                layout: "us".into(),
                tz_minutes: -300,
                reduce_motion: true,
                clock_24h: true,
                ..Settings::default()
            }
        );
        // ... without touching the document that will be written back.
        assert_eq!(r.prefs.get("theme"), Some("dark"));
        let o = Overrides::parse(["reducemotion"].into_iter(), &mut w);
        assert_eq!(o.reduce_motion, Some(true));
        let o = Overrides::parse(
            ["theme=blue", "kbd=de", "tz=x", "clock=13"].into_iter(),
            &mut w,
        );
        assert_eq!(o, Overrides::default());
        assert_eq!(w.len(), 4);
    }

    #[test]
    fn display_keys() {
        let file = b"scale = 150\nresolution = 1920x1200\n";
        let r = resolve(Some(file), &Overrides::default());
        assert!(r.file_warnings.is_empty(), "{:?}", r.file_warnings);
        assert_eq!(r.settings.scale, 150);
        assert_eq!(r.settings.resolution, Resolution::new(1920, 1200));
        // Absent resolution: unknown (keep the boot mode).
        let r = resolve(Some(b"scale=125%\n"), &Overrides::default());
        assert_eq!((r.settings.scale, r.settings.resolution), (125, Resolution::default()));
        // The command line wins.
        let mut w = Vec::new();
        let o = Overrides::parse("scale=200 res=2560x1600".split(' '), &mut w);
        assert!(w.is_empty(), "{w:?}");
        let r = resolve(Some(file), &o);
        assert_eq!((r.settings.scale, r.settings.resolution), (200, Resolution::new(2560, 1600)));
        assert_eq!(r.prefs.get(KEY_SCALE), Some("150"));
        // Bad values: warnings, defaults kept.
        let r = resolve(Some(b"scale = 110\nresolution = big\n"), &Overrides::default());
        assert_eq!(r.file_warnings.len(), 2);
        assert_eq!((r.settings.scale, r.settings.resolution), (100, Resolution::default()));
        let o = Overrides::parse(["scale=0", "res=10x10", "res=1920"].into_iter(), &mut w);
        assert_eq!((o.scale, o.resolution), (None, None));
        assert_eq!(w.len(), 3);
        // Storing writes canonical values that read back.
        let mut p = Prefs::new();
        store(&mut p, &Setting::Scale(175));
        store(&mut p, &Setting::Resolution { w: 1440, h: 900 });
        store(&mut p, &Setting::Rotation(90));
        assert!(p.to_text().ends_with("scale = 175\nresolution = 1440x900\norientation = 90\n"));
        let r = resolve(Some(p.to_text().as_bytes()), &Overrides::default());
        assert_eq!((r.settings.scale, r.settings.resolution, r.settings.rotation), (175, Resolution::new(1440, 900), 90));
    }

    #[test]
    fn offsets() {
        for (t, m) in [
            ("+05:30", 330),
            ("-08:00", -480),
            ("UTC+1", 60),
            ("UTC-03:30", -210),
            ("60", 60),
            ("-0:30", -30),
            ("UTC", 0),
            ("+0", 0),
            ("-345", -345),
        ] {
            assert_eq!(parse_offset(t), Some(m), "{t}");
        }
        for t in [
            "", "+5:60", "abc", "+05:3", "1:-30", "++1", "99999999", "UTC+", ":30",
        ] {
            assert_eq!(parse_offset(t), None, "{t}");
        }
        for m in [-720, -210, 0, 345, 840] {
            assert_eq!(parse_offset(&format_offset(m)), Some(m));
        }
        assert_eq!(format_offset(-30), "-00:30");
    }

    #[test]
    fn bad_values_keep_defaults_with_warnings() {
        let r = resolve(Some(b"theme = purple\ntimezone = +25:00\nclock_24h = maybe\nkeyboard = dvorak\nreduce_motion=\n"), &Overrides::default());
        assert_eq!(r.settings, Settings::default());
        assert_eq!(r.file_warnings.len(), 5, "{:?}", r.file_warnings);
    }

    /// Random bytes and mutations of a valid file: never a panic, the result always round-trips
    /// and only valid settings come out.
    #[test]
    fn garbage_is_tolerated() {
        let mut seed = 0x1234_5678u32;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let valid = b"# prefs\ntheme = dark\nkeyboard = fr\ntimezone = +01:00\nreduce_motion = true\nclock_24h = false\nother = x\n".to_vec();
        for i in 0..20_000 {
            let bytes: Vec<u8> = if i % 2 == 0 {
                (0..rnd() % 300).map(|_| rnd() as u8).collect()
            } else {
                let mut b = valid.clone();
                for _ in 0..1 + rnd() % 6 {
                    let k = rnd() as usize % b.len();
                    b[k] = match rnd() % 4 {
                        0 => rnd() as u8,
                        1 => b'\n',
                        2 => b'=',
                        _ => b[k] ^ 0x20,
                    };
                }
                b
            };
            let r = resolve(Some(&bytes), &Overrides::default());
            let s = &r.settings;
            assert!(Layout::from_code(&s.layout).is_some());
            assert!((TZ_MIN_MINUTES..=TZ_MAX_MINUTES).contains(&s.tz_minutes));
            let text = r.prefs.to_text();
            let mut w = Vec::new();
            let again = Prefs::parse(text.as_bytes(), &mut w);
            assert!(w.is_empty(), "{w:?} from {text:?}");
            assert_eq!(again, r.prefs);
            // Storing a setting into a garbage-derived document still yields a valid file.
            let mut p = r.prefs.clone();
            store(&mut p, &Setting::Dark(true));
            let r2 = resolve(Some(p.to_text().as_bytes()), &Overrides::default());
            assert!(r2.settings.dark);
        }
        // Oversized: ignored entirely, one warning.
        let big = vec![b'#'; MAX_FILE + 1];
        let r = resolve(Some(&big), &Overrides::default());
        assert_eq!(r.file_warnings.len(), 1);
        assert_eq!(r.settings, Settings::default());
    }
}
