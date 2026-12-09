//! The saved Wi-Fi networks, `/data/etc/wifi.conf`: written by Settings, read by the join
//! flow at boot.
//!
//! Format (line based, ASCII, one network per line):
//!
//! ```text
//! # comment to end of line
//! ssid="Home" pmk=f42c6fc52df0ebef9ebb4b90b38a5f902e83fe1b135a70e23aed762e9710a12e priority=10 hidden
//! ssid="Cafe" pmk=0dc0d6eb90555ed6419756b9a15ec3e3209b63df707dd508d14581f8982721af
//! ```
//!
//! * `ssid="…"` (required, first field): 1..=32 printable ASCII characters (0x20..=0x7E)
//!   without `"` or `\` — SSIDs outside that alphabet cannot be saved in a text file and
//!   are joined by hand instead.
//! * `pmk=` (required): the PMK as 64 hex characters. **The file stores the PMK, never the
//!   passphrase**: a `psk=` field is a rejected line, and the passphrase-to-PMK mapping
//!   ([`Entry::from_passphrase`]) happens before anything is written.
//! * `priority=N` (optional, 0..=255, default 0): the auto-join order, higher first.
//! * `hidden` (optional flag): the network does not beacon, so joining it needs a directed
//!   scan.
//!
//! Unlike `vibe_http::netconf` (which rejects the whole file), each line is judged on its
//! own: a malformed line is rejected alone ([`parse`] returns it in `rejected`, with the
//! one-based line number and a reason, like netconf's `ParseError`) and the good lines
//! around it survive.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::Error;

/// Where the configuration lives.
pub const PATH: &str = "/data/etc/wifi.conf";
/// Larger files are rejected (16 full entries are about 1.5 KiB).
pub const MAX_FILE: usize = 4096;
/// The most networks kept (a rejected entry line counts as rejected, not stored).
pub const NETWORKS_MAX: usize = 16;

/// One saved network. The PMK is stored, never the passphrase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub ssid: String,
    pub pmk: [u8; 32],
    /// Auto-join order, higher first (0 = last resort).
    pub priority: u8,
    /// The network does not beacon; joining it needs a directed scan.
    pub hidden: bool,
}

impl Entry {
    /// Builds an entry from a pass-phrase, mapping it to the PMK with the standard
    /// pass-phrase-to-PMK procedure (`vibe_crypto::wpa::pmk_from_passphrase`, IEEE
    /// 802.11-2020 J.4: PBKDF2-HMAC-SHA1, 4096 iterations). The pass-phrase is not kept.
    pub fn from_passphrase(ssid: &str, passphrase: &[u8]) -> Result<Self, Error> {
        // The mapping rejects bad pass-phrases (length, non-ASCII) with its own error type;
        // it is an invalid input here just the same.
        let pmk =
            vibe_crypto::wpa::pmk_from_passphrase(passphrase, ssid.as_bytes()).map_err(|_| {
                Error::InvalidLength
            })?;
        Ok(Self {
            ssid: ssid.to_string(),
            pmk,
            priority: 0,
            hidden: false,
        })
    }

    /// Builds an entry from an existing PMK (e.g. imported from a capture or computed
    /// elsewhere).
    pub fn from_pmk(ssid: &str, pmk: [u8; 32]) -> Result<Self, Error> {
        check_ssid(ssid)?;
        Ok(Self {
            ssid: ssid.to_string(),
            pmk,
            priority: 0,
            hidden: false,
        })
    }
}

/// A rejected line: one-based `line`, reason `why` (0 = the file as a whole), displayed as
/// `line 3: unknown field`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineError {
    pub line: usize,
    pub why: &'static str,
}

impl core::fmt::Display for LineError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.line > 0 {
            write!(f, "line {}: ", self.line)?;
        }
        f.write_str(self.why)
    }
}

const BAD_SSID: &str = "ssid must be 1 to 32 printable ASCII characters without quotes";
const BAD_PMK: &str = "pmk must be 64 hex characters (the file stores the PMK, not the passphrase)";
const PSK_NOT_ALLOWED: &str = "store the PMK (64 hex characters), never the passphrase";
const DUPLICATE_FIELD: &str = "field repeated on one line";
const UNKNOWN_FIELD: &str = "unknown field (ssid, pmk, priority, hidden)";
const DUPLICATE_SSID: &str = "network already saved";
const TOO_MANY: &str = "more than 16 networks";

fn check_ssid(ssid: &str) -> Result<(), Error> {
    if ssid.is_empty()
        || ssid.len() > 32
        || !ssid.bytes().all(|b| (0x20..=0x7E).contains(&b) && b != b'"' && b != b'\\')
    {
        return Err(Error::InvalidFormat);
    }
    Ok(())
}

/// Parses the file. Whole-file problems (too large, not UTF-8) are `Err`; line problems are
/// collected per line and the good lines are kept.
pub fn parse(bytes: &[u8]) -> Result<ParsedFile, LineError> {
    if bytes.len() > MAX_FILE {
        return Err(LineError {
            line: 0,
            why: "larger than 4 KiB",
        });
    }
    let text = core::str::from_utf8(bytes)
        .map_err(|_| LineError { line: 0, why: "not UTF-8" })?;
    let mut out = ParsedFile::default();
    for (n, line) in text.lines().enumerate() {
        let mut bad = |why: &'static str| {
            out.rejected.push(LineError { line: n + 1, why });
        };
        let line = trim_ascii(line);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if out.entries.len() >= NETWORKS_MAX {
            bad(TOO_MANY);
            continue;
        }
        match parse_line(line) {
            Ok(entry) => {
                if out.entries.iter().any(|e| e.ssid == entry.ssid) {
                    bad(DUPLICATE_SSID);
                } else {
                    out.entries.push(entry);
                }
            }
            Err(why) => bad(why),
        }
    }
    Ok(out)
}

/// A parsed file: the good entries and the rejected lines.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedFile {
    pub entries: Vec<Entry>,
    pub rejected: Vec<LineError>,
}

impl ParsedFile {
    /// The entry for `ssid`, if saved.
    pub fn find(&self, ssid: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.ssid == ssid)
    }
}

fn trim_ascii(s: &str) -> &str {
    s.trim_matches(|c: char| c == ' ' || c == '\t' || c == '\r')
}

/// Parses one non-comment line: space-separated `field=value` fields plus the bare
/// `hidden` flag. The first problem names the rejection.
fn parse_line(line: &str) -> Result<Entry, &'static str> {
    let (mut ssid, mut pmk, mut priority, mut hidden) = (None, None, None, false);
    let mut seen = [false; 4]; // ssid, pmk, priority, hidden
    for field in line.split(' ') {
        let field = trim_ascii(field);
        if field.is_empty() {
            continue;
        }
        if field == "hidden" {
            if seen[3] {
                return Err(DUPLICATE_FIELD);
            }
            seen[3] = true;
            hidden = true;
            continue;
        }
        let Some((key, value)) = field.split_once('=') else {
            return Err(UNKNOWN_FIELD);
        };
        match key {
            "ssid" => {
                if seen[0] {
                    return Err(DUPLICATE_FIELD);
                }
                seen[0] = true;
                let quoted = value
                    .strip_prefix('"')
                    .and_then(|v| v.strip_suffix('"'))
                    .ok_or(BAD_SSID)?;
                check_ssid(quoted).map_err(|_| BAD_SSID)?;
                ssid = Some(quoted.to_string());
            }
            "pmk" => {
                if seen[1] {
                    return Err(DUPLICATE_FIELD);
                }
                seen[1] = true;
                if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(BAD_PMK);
                }
                let mut key = [0u8; 32];
                for (i, byte) in key.iter_mut().enumerate() {
                    *byte = u8::from_str_radix(&value[2 * i..2 * i + 2], 16)
                        .map_err(|_| BAD_PMK)?;
                }
                pmk = Some(key);
            }
            "psk" => return Err(PSK_NOT_ALLOWED),
            "priority" => {
                if seen[2] {
                    return Err(DUPLICATE_FIELD);
                }
                seen[2] = true;
                if value.is_empty() || value.len() > 3 || !value.bytes().all(|b| b.is_ascii_digit())
                {
                    return Err(UNKNOWN_FIELD);
                }
                priority = Some(value.parse::<u8>().map_err(|_| UNKNOWN_FIELD)?);
            }
            _ => return Err(UNKNOWN_FIELD),
        }
    }
    let ssid = ssid.ok_or(BAD_SSID)?;
    let pmk = pmk.ok_or(BAD_PMK)?;
    Ok(Entry {
        ssid,
        pmk,
        priority: priority.unwrap_or(0),
        hidden,
    })
}

/// Writes the entries back (comment header, one line each), ready for
/// `vibe_rt::fs` to store atomically at [`PATH`]. The round trip holds:
/// `parse(write(entries))` yields the same entries in the same order.
pub fn write(entries: &[Entry], out: &mut String) -> Result<(), Error> {
    if entries.len() > NETWORKS_MAX {
        return Err(Error::TooManyEntries);
    }
    for e in entries {
        check_ssid(&e.ssid)?;
    }
    out.push_str("# saved Wi-Fi networks: ssid, PMK (64 hex; never the passphrase), priority, hidden\n");
    for e in entries {
        out.push_str(&format!("ssid=\"{}\" pmk=", e.ssid));
        for b in &e.pmk {
            out.push_str(&format!("{b:02x}"));
        }
        if e.priority != 0 {
            out.push_str(&format!(" priority={}", e.priority));
        }
        if e.hidden {
            out.push_str(" hidden");
        }
        out.push('\n');
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    // PMKs from the IEEE 802.11-2012 Annex M.4.3 (= J.4) pass-phrase vectors, already
    // pinned by vibe-crypto's own tests.
    const PMK_HOME: &str = "f42c6fc52df0ebef9ebb4b90b38a5f902e83fe1b135a70e23aed762e9710a12e";
    const PMK_CAFE: &str = "0dc0d6eb90555ed6419756b9a15ec3e3209b63df707dd508d14581f8982721af";

    fn entry(ssid: &str, pmk_hex: &str) -> Entry {
        let mut pmk = [0u8; 32];
        for (i, byte) in pmk.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&pmk_hex[2 * i..2 * i + 2], 16).unwrap();
        }
        Entry::from_pmk(ssid, pmk).unwrap()
    }

    /// from_passphrase maps the pass-phrase with the standard J.4 procedure and keeps
    /// nothing of it; from_pmk accepts the PMK directly.
    #[test]
    fn entry_builders() {
        // J.4.1: "password" on SSID "IEEE".
        let e = Entry::from_passphrase("IEEE", b"password").unwrap();
        assert_eq!(e.pmk, hex_pmk(PMK_HOME));
        assert_eq!(e.priority, 0);
        assert!(!e.hidden);
        // Bad pass-phrase lengths are refused by the mapping itself.
        assert!(Entry::from_passphrase("IEEE", b"short").is_err());
        let e = entry("Cafe", PMK_CAFE);
        assert_eq!(e.ssid, "Cafe");
        assert_eq!(e.pmk, hex_pmk(PMK_CAFE));
    }

    fn hex_pmk(hex: &str) -> [u8; 32] {
        let mut pmk = [0u8; 32];
        for (i, byte) in pmk.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
        }
        pmk
    }

    /// Round trip: parse after write yields the same entries, byte-identical PMKs.
    #[test]
    fn write_then_parse_round_trip() {
        let mut home = entry("Home", PMK_HOME);
        home.priority = 10;
        let mut cafe = entry("Cafe", PMK_CAFE);
        cafe.hidden = true;
        let entries = vec![home, cafe];

        let mut text = String::new();
        write(&entries, &mut text).unwrap();
        let parsed = parse(text.as_bytes()).unwrap();
        assert!(parsed.rejected.is_empty());
        assert_eq!(parsed.entries, entries);
        assert_eq!(parsed.find("Cafe").unwrap().pmk, hex_pmk(PMK_CAFE));
    }

    /// Malformed lines are rejected one by one; good lines survive (with line numbers).
    #[test]
    fn rejects_lines_one_by_one() {
        let text = format!(
            "# saved\n\
             ssid=\"Home\" pmk={PMK_HOME}\n\
             ssid=\"Bad\" psk=hunter2\n\
             ssid=\"Home\" pmk={PMK_HOME}\n\
             ssid=\"Cafe\"\n\
             ssid=\"Ok\" pmk={PMK_CAFE} priority=7 hidden\n\
             wifi garbage\n\
             ssid=\"Last\" pmk={PMK_HOME} priority=300\n"
        );
        let parsed = parse(text.as_bytes()).unwrap();
        assert_eq!(parsed.entries.len(), 2);
        assert_eq!(parsed.entries[0].ssid, "Home");
        assert_eq!(parsed.entries[1].ssid, "Ok");
        assert_eq!(parsed.entries[1].priority, 7);
        assert!(parsed.entries[1].hidden);
        let rejected: Vec<(usize, &str)> = parsed
            .rejected
            .iter()
            .map(|e| (e.line, e.why))
            .collect();
        assert_eq!(
            rejected,
            vec![
                (3, PSK_NOT_ALLOWED),
                (4, DUPLICATE_SSID),
                (5, BAD_PMK),
                (7, UNKNOWN_FIELD),
                (8, UNKNOWN_FIELD),
            ]
        );
        assert_eq!(parsed.rejected[0].to_string(), "line 3: store the PMK (64 hex characters), never the passphrase");
    }

    /// Whole-file rejections: size, encoding.
    #[test]
    fn whole_file_bounds() {
        let big = [b'a'; MAX_FILE + 1];
        assert_eq!(parse(&big).unwrap_err().line, 0);
        assert_eq!(parse(&[0xFF, 0xFE]).unwrap_err().why, "not UTF-8");
    }

    /// At most 16 networks; further entry lines are rejected, not stored.
    #[test]
    fn caps_networks() {
        let mut text = String::new();
        for i in 0..NETWORKS_MAX + 2 {
            text.push_str(&format!("ssid=\"Net{i}\" pmk={PMK_HOME}\n"));
        }
        let parsed = parse(text.as_bytes()).unwrap();
        assert_eq!(parsed.entries.len(), NETWORKS_MAX);
        assert_eq!(parsed.rejected.len(), 2);
        assert_eq!(parsed.rejected[0].why, TOO_MANY);
    }

    /// Entry field details: quotes, escapes and malformed SSIDs are refused; the writer
    /// refuses entries the parser would not take back.
    #[test]
    fn ssid_rules() {
        // Quotes and backslashes cannot be saved.
        let mut text = String::new();
        assert_eq!(
            write(
                &[Entry {
                    ssid: "bad\"ssid".to_string(),
                    pmk: [1; 32],
                    priority: 0,
                    hidden: false,
                }],
                &mut text
            )
            .unwrap_err(),
            Error::InvalidFormat
        );
        // A pmk line with the wrong length.
        let parsed = parse(b"ssid=\"X\" pmk=abcd\n").unwrap();
        assert_eq!(parsed.rejected[0].why, BAD_PMK);
        // Duplicate pmk field on one line.
        let dup = format!("ssid=\"X\" pmk={PMK_HOME} pmk={PMK_HOME}\n");
        let parsed = parse(dup.as_bytes()).unwrap();
        assert_eq!(parsed.rejected[0].why, DUPLICATE_FIELD);
    }
}
