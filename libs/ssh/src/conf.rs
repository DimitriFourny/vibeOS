//! `sshd`'s settings: `/data/etc/sshd.conf` and the `sshd=` boot argument.
//!
//! ```text
//! # /data/etc/sshd.conf
//! enabled = yes        # yes/no (also on/off, true/false); default no
//! port = 22            # 1..=65535; default 22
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
}

impl Default for SshdConf {
    fn default() -> Self {
        SshdConf {
            enabled: false,
            port: DEFAULT_PORT,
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

fn port(v: &str) -> Option<u16> {
    v.parse::<u16>().ok().filter(|&p| p != 0)
}

impl SshdConf {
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
                _ => return Err(err("unknown key")),
            }
        }
        *self = c;
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_and_boot_precedence() {
        let mut c = SshdConf::default();
        assert!(!c.enabled);
        c.apply_file("# remote shell\nenabled = yes\n port=2200 # comment\n\n")
            .unwrap();
        assert_eq!(
            c,
            SshdConf {
                enabled: true,
                port: 2200
            }
        );
        c.apply_boot("off").unwrap();
        assert!(!c.enabled);
        c.apply_boot("2222").unwrap();
        assert_eq!(
            c,
            SshdConf {
                enabled: true,
                port: 2222
            }
        );
        let mut c = SshdConf::default();
        c.apply_boot("").unwrap();
        assert_eq!(
            c,
            SshdConf {
                enabled: true,
                port: 22
            }
        );
        assert!(c.apply_boot("0").is_ok()); // "0" means off
        assert!(!c.enabled);
        assert!(c.apply_boot("70000").is_err());
        assert!(c.apply_boot("maybe").is_err());
    }

    #[test]
    fn bad_files_change_nothing() {
        for bad in [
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
}
