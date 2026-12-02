//! `sshd`'s settings: `/data/etc/sshd.conf` and the `sshd=` boot argument.
//!
//! ```text
//! # /data/etc/sshd.conf
//! enabled = yes        # yes/no (also on/off, true/false); default no
//! port = 22            # 1..=65535; default 22
//! alive_interval = 60  # seconds without traffic before a keep-alive probe (5..=3600)
//! alive_count = 3      # unanswered probes before disconnecting (1..=10)
//! ```
//!
//! Precedence, as for the network configuration: defaults (off, port 22) < the file < the
//! kernel command line (`sshd=on`, `sshd=off`, `sshd=PORT`). A file with an unknown key or a
//! bad value is refused as a whole (sshd stays off and says which line): a typo in a security
//! setting must not be half-applied.

use core::fmt;

pub const PATH: &str = "/data/etc/sshd.conf";
pub const DEFAULT_PORT: u16 = 22;
/// Largest settings file read.
pub const MAX_LEN: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SshdConf {
    pub enabled: bool,
    pub port: u16,
    /// Keep-alive probe interval, seconds (see [`crate::Limits::alive_interval_ms`]).
    pub alive_interval: u32,
    pub alive_count: u32,
}

impl Default for SshdConf {
    fn default() -> Self {
        let l = crate::Limits::default();
        SshdConf {
            enabled: false,
            port: DEFAULT_PORT,
            alive_interval: (l.alive_interval_ms / 1000) as u32,
            alive_count: l.alive_max,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfError {
    /// 1-based line number (0: the boot argument).
    pub line: usize,
    pub what: &'static str,
}

impl fmt::Display for ConfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line == 0 {
            write!(f, "sshd= boot argument: {}", self.what)
        } else {
            write!(f, "line {}: {}", self.line, self.what)
        }
    }
}

fn boolean(v: &str) -> Option<bool> {
    match v {
        "yes" | "on" | "true" | "1" => Some(true),
        "no" | "off" | "false" | "0" => Some(false),
        _ => None,
    }
}

fn range(v: &str, lo: u32, hi: u32) -> Option<u32> {
    v.parse::<u32>().ok().filter(|n| (lo..=hi).contains(n))
}

fn port(v: &str) -> Option<u16> {
    v.parse::<u16>().ok().filter(|&p| p != 0)
}

impl SshdConf {
    /// The server limits these settings give.
    pub fn limits(&self) -> crate::Limits {
        crate::Limits {
            alive_interval_ms: self.alive_interval as u64 * 1000,
            alive_max: self.alive_count,
            ..crate::Limits::default()
        }
    }

    /// Applies a settings file over `self`.
    pub fn apply_file(&mut self, text: &str) -> Result<(), ConfError> {
        let mut c = *self;
        for (i, raw) in text.lines().enumerate() {
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let err = |what| ConfError { line: i + 1, what };
            let (k, v) = line.split_once('=').ok_or(err("expected key = value"))?;
            let v = v.trim();
            match k.trim() {
                "enabled" => c.enabled = boolean(v).ok_or(err("enabled: expected yes or no"))?,
                "port" => c.port = port(v).ok_or(err("port: expected 1..65535"))?,
                "alive_interval" => {
                    c.alive_interval = range(v, 5, 3600)
                        .ok_or(err("alive_interval: expected 5..3600 (seconds)"))?
                }
                "alive_count" => {
                    c.alive_count = range(v, 1, 10).ok_or(err("alive_count: expected 1..10"))?
                }
                _ => return Err(err("unknown key")),
            }
        }
        *self = c;
        Ok(())
    }

    /// Reads a settings file over the defaults (what `sshd` does before the boot argument).
    pub fn from_file(text: &str) -> Result<SshdConf, ConfError> {
        let mut c = SshdConf::default();
        c.apply_file(text)?;
        Ok(c)
    }

    /// Applies the `sshd=` boot argument (`on`, `off`, or a port, which also enables).
    pub fn apply_boot(&mut self, v: &str) -> Result<(), ConfError> {
        let err = ConfError {
            line: 0,
            what: "expected on, off or a port",
        };
        if v.is_empty() {
            self.enabled = true;
        } else if let Some(b) = boolean(v) {
            self.enabled = b;
        } else {
            self.port = port(v).ok_or(err)?;
            self.enabled = true;
        }
        Ok(())
    }
}

/// What [`edit`] changes: `None` leaves a setting as the file has it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Edit {
    pub enabled: Option<bool>,
    pub port: Option<u16>,
}

/// Rewrites a settings file with `e` applied (Settings → Remote Login): only the values of
/// the `enabled` and `port` lines change, every other byte stays (comments, other keys, blank
/// lines, line endings, inline comments, spacing); a missing key is appended in the file's
/// line ending. A file `sshd` would refuse is refused here too (the error names the line, as
/// `sshd` does), so the page never turns a broken file into a different broken file. The
/// result is checked to read back as asked and to fit [`MAX_LEN`].
pub fn edit(text: &str, e: Edit) -> Result<alloc::string::String, ConfError> {
    use alloc::string::String;
    let mut want = SshdConf::from_file(text)?;
    let mut out = String::with_capacity(text.len() + 32);
    let mut seen = (false, false);
    for line in text.split_inclusive('\n') {
        let body = line.strip_suffix('\n').unwrap_or(line);
        let body = body.strip_suffix('\r').unwrap_or(body);
        let eol = &line[body.len()..];
        let code_end = body.find('#').unwrap_or(body.len());
        let new_value = body[..code_end]
            .split_once('=')
            .and_then(|(k, _)| match k.trim() {
                "enabled" => {
                    seen.0 = true;
                    e.enabled
                        .map(|b| String::from(if b { "yes" } else { "no" }))
                }
                "port" => {
                    seen.1 = true;
                    e.port.map(|p| alloc::format!("{p}"))
                }
                _ => None,
            });
        match new_value {
            Some(v) => {
                // Replace the value's text only, keeping the spaces around it.
                let eq = body[..code_end].find('=').unwrap_or(0) + 1;
                let region = &body[eq..code_end];
                let lead = region.len() - region.trim_start().len();
                // Never blank: `from_file` refused value-less lines above.
                let trail = region.len() - region.trim_end().len();
                out.push_str(&body[..eq + lead]);
                out.push_str(&v);
                out.push_str(&body[code_end - trail..]);
                out.push_str(eol);
            }
            None => out.push_str(line),
        }
    }
    let crlf = text
        .split_once('\n')
        .is_some_and(|(l, _)| l.ends_with('\r'));
    let eol = if crlf { "\r\n" } else { "\n" };
    let mut append = |key: &str, v: &str| {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str(eol);
        }
        out.push_str(key);
        out.push_str(" = ");
        out.push_str(v);
        out.push_str(eol);
    };
    if let (Some(b), false) = (e.enabled, seen.0) {
        append("enabled", if b { "yes" } else { "no" });
    }
    if let (Some(p), false) = (e.port, seen.1) {
        append("port", &alloc::format!("{p}"));
    }
    if let Some(b) = e.enabled {
        want.enabled = b;
    }
    if let Some(p) = e.port {
        if p == 0 {
            return Err(ConfError {
                line: 0,
                what: "port: expected 1..65535",
            });
        }
        want.port = p;
    }
    let too_long = ConfError {
        line: 0,
        what: "the settings file would be too large",
    };
    if out.len() > MAX_LEN {
        return Err(too_long);
    }
    match SshdConf::from_file(&out) {
        Ok(c) if c == want => Ok(out),
        Ok(_) => Err(ConfError {
            line: 0,
            what: "the settings file did not read back as written",
        }),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_and_boot_precedence() {
        let mut c = SshdConf::default();
        assert!(!c.enabled);
        c.apply_file(
            "# remote shell\nenabled = yes\n port=2200 # comment\n\nalive_interval = 30\n",
        )
        .unwrap();
        assert_eq!(
            (c.enabled, c.port, c.alive_interval, c.alive_count),
            (true, 2200, 30, 3)
        );
        assert_eq!(c.limits().alive_interval_ms, 30_000);
        c.apply_boot("off").unwrap();
        assert!(!c.enabled);
        c.apply_boot("2222").unwrap();
        assert_eq!((c.enabled, c.port), (true, 2222));
        let mut c = SshdConf::default();
        c.apply_boot("").unwrap();
        assert_eq!((c.enabled, c.port), (true, 22));
        assert!(c.apply_boot("0").is_ok()); // "0" means off
        assert!(!c.enabled);
        assert!(c.apply_boot("70000").is_err());
        assert!(c.apply_boot("maybe").is_err());
    }

    #[test]
    fn bad_files_change_nothing() {
        for bad in [
            "alive_interval = 1",
            "alive_count = 0",
            "enabled = maybe",
            "port = 0",
            "port = 99999",
            "Port = 22",
            "permitrootlogin = yes",
            "enabled",
        ] {
            let mut c = SshdConf::default();
            let e = c
                .apply_file(&alloc::format!("enabled = yes\n{bad}\n"))
                .unwrap_err();
            assert_eq!(e.line, 2, "{bad}");
            assert_eq!(c, SshdConf::default(), "{bad}");
        }
    }

    fn on(port: Option<u16>) -> Edit {
        Edit {
            enabled: Some(true),
            port,
        }
    }

    #[test]
    fn edit_keeps_everything_else() {
        let text = "# remote shell\n  enabled=no   # off for now\n\nport = 22\nalive_interval = 30 # probes\nalive_count=5\n";
        let out = edit(text, on(Some(2222))).unwrap();
        assert_eq!(
            out,
            "# remote shell\n  enabled=yes   # off for now\n\nport = 2222\nalive_interval = 30 # probes\nalive_count=5\n"
        );
        let c = SshdConf::from_file(&out).unwrap();
        assert_eq!(
            (c.enabled, c.port, c.alive_interval, c.alive_count),
            (true, 2222, 30, 5)
        );
        // Nothing asked: byte-identical.
        assert_eq!(edit(text, Edit::default()).unwrap(), text);
        // Only the port.
        let out = edit(
            text,
            Edit {
                port: Some(8022),
                ..Edit::default()
            },
        )
        .unwrap();
        assert!(out.contains("enabled=no ") && out.contains("port = 8022\n"));
    }

    #[test]
    fn edit_appends_missing_keys() {
        assert_eq!(edit("", on(None)).unwrap(), "enabled = yes\n");
        assert_eq!(
            edit("", on(Some(2200))).unwrap(),
            "enabled = yes\nport = 2200\n"
        );
        // No trailing newline: one is added before the new line.
        assert_eq!(
            edit("alive_count = 2", on(None)).unwrap(),
            "alive_count = 2\nenabled = yes\n"
        );
        assert_eq!(
            edit("# only a comment", on(None)).unwrap(),
            "# only a comment\nenabled = yes\n"
        );
    }

    #[test]
    fn edit_keeps_crlf() {
        let text = "enabled = no\r\nalive_count = 2\r\n";
        let out = edit(text, on(Some(23))).unwrap();
        assert_eq!(out, "enabled = yes\r\nalive_count = 2\r\nport = 23\r\n");
        let out = edit("port = 22\r\nalive_count = 2", on(None)).unwrap();
        assert_eq!(out, "port = 22\r\nalive_count = 2\r\nenabled = yes\r\n");
        assert!(SshdConf::from_file(&out).unwrap().enabled);
    }

    #[test]
    fn edit_rewrites_every_occurrence() {
        // The last line wins in sshd: every occurrence gets the new value.
        let out = edit(
            "enabled = yes\nenabled = no\n",
            Edit {
                enabled: Some(false),
                port: None,
            },
        )
        .unwrap();
        assert_eq!(out, "enabled = no\nenabled = no\n");
    }

    #[test]
    fn edit_refuses_what_sshd_refuses() {
        for bad in [
            "enabled = yes\nPort = 22\n",
            "permitrootlogin = yes\n",
            "enabled\n",
            "alive_count = 0\n",
        ] {
            assert!(edit(bad, on(Some(22))).is_err(), "{bad:?}");
        }
        assert_eq!(edit("x = 1\n", on(None)).unwrap_err().line, 1);
        assert!(edit("", on(Some(0))).is_err());
        // Too large once written.
        let big = "#".repeat(MAX_LEN - 3) + "\n";
        assert!(edit(&big, on(None)).is_err());
        assert!(edit(&big, Edit::default()).is_ok());
    }

    #[test]
    fn edit_value_less_line() {
        // `enabled =` is refused by sshd; `port=` too: nothing to rewrite silently.
        assert!(edit("enabled =\n", on(None)).is_err());
    }
}
