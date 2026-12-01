//! Shell builtins that are not file commands: `help`, `clear`, `history`, `uname`, `date`,
//! `uptime`; the `help` table and the builtin names for Tab completion.

use alloc::string::String;
use alloc::vec::Vec;

use vibe_rt::sysinfo;
use vibe_rt::time::DateTime;

use crate::Shell;

/// Every builtin (for Tab completion).
pub const NAMES: &[&str] = &[
    "cat", "cd", "clear", "cp", "date", "df", "echo", "exit", "help", "history", "jobs", "kill",
    "ls", "mem", "mkdir", "mv", "poweroff", "ps", "pwd", "reboot", "rm", "rmdir", "run", "stat",
    "sync", "threads", "touch", "uname", "uptime", "write",
];

/// `help`: (group, usage, description). New commands: add a row (and the name to `NAMES`).
const HELP: &[(&str, &str, &str)] = &[
    (
        "Files",
        "ls [-l] [path...]",
        "list directories (-l: kind, size, time)",
    ),
    ("", "cat <file>... [> f]", "print (or copy into f) files"),
    ("", "cd [dir], pwd", "change / print the working directory"),
    (
        "",
        "mkdir [-p] <dir>...",
        "create directories (-p: with parents)",
    ),
    (
        "",
        "rm [-r] [-f] <path>...",
        "remove files (-r: directories too)",
    ),
    ("", "rmdir <dir>...", "remove empty directories"),
    ("", "mv <src>... <dst>", "move or rename"),
    ("", "cp [-r] <src>... <dst>", "copy (-r: directories)"),
    ("", "touch <file>...", "create or update the time"),
    (
        "",
        "write <file> <text...>",
        "replace a file's content with a line",
    ),
    (
        "",
        "df [path], stat <path>",
        "filesystem usage; file details",
    ),
    ("", "sync", "commit /data to disk now"),
    (
        "Programs",
        "<prog> [args] [&]",
        "run /bin/<prog> (or a path); & = background",
    ),
    ("", "run <prog> [args] [&]", "the same"),
    ("", "jobs, kill <pid>", "list / stop background jobs"),
    ("System", "ps, threads", "processes, threads"),
    ("", "mem, uptime", "memory and CPU use; time since boot"),
    ("", "uname [-a], date", "system name; date and time"),
    ("", "poweroff, reboot", "turn the machine off / restart it"),
    (
        "Shell",
        "echo [-n] [-e] ... [> f]",
        "print arguments (-e: '\\e' '\\n' '\\xHH')",
    ),
    ("", "clear, history", "clear the screen; list the history"),
    ("", "help, exit", ""),
];

const NOTES: &[(&str, &str)] = &[
    (
        "Syntax",
        "\"a b\", 'a b' and \\ quote; > f, >> f redirect echo and cat",
    ),
    (
        "Keys",
        "Tab completes, Up/Down history, Ctrl-C interrupts, Ctrl-D exits",
    ),
    (
        "",
        "Ctrl-A/E start/end, Ctrl-W/K/U delete word/to end/to start",
    ),
    ("", "Ctrl-L clears the screen"),
];

pub fn unescape(s: &str) -> String {
    let mut out = String::new();
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('a') => out.push('\x07'),
            Some('e') => out.push('\x1b'),
            Some('x') => {
                let h: String = it
                    .clone()
                    .take(2)
                    .take_while(|c| c.is_ascii_hexdigit())
                    .collect();
                match u8::from_str_radix(&h, 16) {
                    Ok(v) => {
                        out.push(v as char);
                        for _ in 0..h.len() {
                            it.next();
                        }
                    }
                    Err(_) => out.push_str("\\x"),
                }
            }
            Some(o) => {
                out.push('\\');
                out.push(o);
            }
            None => out.push('\\'),
        }
    }
    out
}

impl Shell {
    /// SGR `code` in a terminal, nothing elsewhere (the serial log stays plain text).
    pub fn sgr<'a>(&self, code: &'a str) -> &'a str {
        if self.term.color { code } else { "" }
    }

    /// Runs `cmd` if it is one of these builtins; `false` if it is not.
    pub fn builtin(&mut self, cmd: &str, args: &[&str]) -> bool {
        match cmd {
            "help" => self.help(),
            "clear" => {
                let _ = self.out.write(b"\x1b[H\x1b[2J\x1b[3J");
            }
            "history" => {
                let h: Vec<String> = self.term.editor.history().to_vec();
                for (i, l) in h.iter().enumerate() {
                    out!(self, "{:>5}  {}\n", i + 1, l);
                }
            }
            "uname" => {
                if args.first() == Some(&"-a") {
                    let cpus = sysinfo::system().map_or(1, |s| s.cpu_count);
                    out!(
                        self,
                        "vibeOS {} arm64 QEMU virt ({} CPU{})\n",
                        env!("CARGO_PKG_VERSION"),
                        cpus,
                        if cpus == 1 { "" } else { "s" }
                    );
                } else {
                    out!(self, "vibeOS\n");
                }
            }
            "date" => self.date(),
            "uptime" => {
                if let Ok(s) = sysinfo::system() {
                    let t = s.uptime_ns / 1_000_000_000;
                    out!(
                        self,
                        "up {}:{:02}:{:02}, {} processes, {} threads\n",
                        t / 3600,
                        t / 60 % 60,
                        t % 60,
                        s.process_count,
                        s.thread_count
                    );
                }
            }
            _ => return false,
        }
        true
    }

    fn help(&mut self) {
        let (b, d, r) = (
            self.sgr("\x1b[1m"),
            self.sgr("\x1b[2m"),
            self.sgr("\x1b[0m"),
        );
        let uw = HELP.iter().map(|h| h.1.len()).max().unwrap_or(0);
        for (g, usage, desc) in HELP {
            out!(self, "{b}{:<10}{r}{:<uw$}  {d}{}{r}\n", g, usage, desc);
        }
        for (g, text) in NOTES {
            out!(self, "{b}{:<10}{r}{}\n", g, text);
        }
    }

    fn date(&mut self) {
        let Ok(ns) = vibe_rt::time::wall_clock_ns() else {
            return out!(self, "date: no real-time clock\n");
        };
        // The desktop's `tz=<minutes>` boot option, if any.
        let tz: i64 = sysinfo::cmdline()
            .ok()
            .and_then(|c| {
                c.split_whitespace()
                    .find_map(|a| a.strip_prefix("tz=").and_then(|v| v.parse().ok()))
            })
            .unwrap_or(0);
        let local = (ns as i64 + tz * 60_000_000_000).max(0) as u64;
        let d = DateTime::from_unix_ns(local);
        let zone = if tz == 0 {
            String::from("UTC")
        } else {
            alloc::format!(
                "UTC{}{:02}:{:02}",
                if tz < 0 { '-' } else { '+' },
                tz.abs() / 60,
                tz.abs() % 60
            )
        };
        out!(
            self,
            "{} {} {:>2} {:02}:{:02}:{:02} {} {}\n",
            d.weekday_name(),
            d.month_name(),
            d.day,
            d.hour,
            d.minute,
            d.second,
            zone,
            d.year
        );
    }
}
