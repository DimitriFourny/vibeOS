//! `cargo xtask screenshot`: boot headless with a QMP socket, optionally drive the machine with
//! a small input script, dump the screen to a PNG and exit. [`Session`] is also the engine of
//! `cargo xtask e2e`.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ExitCode, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::qemu::Display;
use crate::qmp::{Qmp, quote};

pub const HELP: &str = "\
usage: cargo xtask screenshot OUT.png [--script SCRIPT] [--wait SECS] [--ready TEXT]
                              [--serial FILE] [--quiet] [common options]

Boots headless (virtio-gpu present, no window), waits until the serial console prints the
ready text (default \"init: boot complete\"), sleeps --wait seconds (default 0.3), runs the
script, writes the screen to OUT.png and powers QEMU off. The serial console is echoed to
stdout (unless --quiet) and saved with --serial FILE. Common options (--release, --tcg,
--smp N, --append ARGS, --disk FILE, --timeout SECS, ...) work as for `run`; --timeout bounds
the whole session (default 60 s). Use `--append gfxdemo` for the kernel test card,
`--append ugfx --ready \"ugfx: ready\"` for the userspace demo (`ugfx=bench`: benchmarks).

Script: commands separated by ';' or newlines; coordinates are physical screen pixels (at
any --res / --scale; the PNG has the screen's current size, also after a mode switch).
  move X Y        move the pointer (virtio tablet, absolute) to X,Y
  click [BTN]     press and release BTN: left (default), right, middle, wheel-up, wheel-down
  down [BTN]      press BTN          up [BTN]     release BTN
  key KEYS        press and release a key or a chord of QEMU qcodes joined by '+':
                  a, ret, esc, spc, tab, backspace, up, f1, shift+a, ctrl+alt+delete, ...
  press KEYS      press (and hold) keys joined by '+'   release KEYS   release them
  serial TEXT     type TEXT + newline on the serial console (the shell)
  type TEXT       type ASCII text (rest of the command; \"quote\" it to include ';')
  sleep MS        pause MS milliseconds
  wait TEXT       wait (10 s max) until the serial console prints TEXT after the previous
                  wait's match (quote it to include ';')
  shot FILE       take an extra screenshot now (PNG; .ppm for PPM)

Examples:
  cargo xtask screenshot target/desk.png
  cargo xtask screenshot target/demo.png --append gfxdemo --ready \"gfxdemo: ready\" \\
      --script \"move 640 400; click; key a; type Hi!; wait gfxdemo: key 23; sleep 100\"
";

/// Kernel display drivers, as they prefix their `display WxH` / `mode set to WxH` log lines.
const DRIVERS: [&str; 3] = ["virtio-gpu", "ramfb", "simplefb"];

/// Serial console capture shared with the reader thread.
#[derive(Default)]
struct SerialLog {
    lines: Mutex<Vec<String>>,
    cond: Condvar,
}

/// A headless QEMU with QMP and captured serial console.
pub struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    qmp: Qmp,
    serial: Arc<SerialLog>,
    sock: PathBuf,
    /// Serial line index after the last `wait` match.
    cursor: usize,
    pub screen: (u32, u32),
    /// Last pointer position (pixels), for button events.
    pointer: (u32, u32),
    deadline: Instant,
}

/// Options of the screenshot/e2e commands on top of the common ones.
pub(crate) struct SessionOpts {
    pub common: crate::Opts,
    pub ready: String,
    pub quiet: bool,
    pub append: String,
}

/// Splits our own options out of `args`; the rest goes to the common parser.
pub fn split_args(
    args: &[String],
    own_flags: &[&str],
    own_values: &[&str],
) -> (Vec<String>, Vec<(String, String)>, Vec<String>) {
    let mut positional = Vec::new();
    let mut own = Vec::new();
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if own_values.contains(&a.as_str()) {
            own.push((a.clone(), it.next().cloned().unwrap_or_default()));
        } else if own_flags.contains(&a.as_str()) {
            own.push((a.clone(), String::new()));
        } else if a == "--" {
            rest.push(a.clone());
            rest.extend(it.by_ref().cloned());
        } else if a.starts_with('-') {
            rest.push(a.clone());
            if crate_value_opt(a)
                && let Some(v) = it.next()
            {
                rest.push(v.clone());
            }
        } else {
            positional.push(a.clone());
        }
    }
    (positional, own, rest)
}

/// Common options that take a value (see `crate::parse`).
fn crate_value_opt(a: &str) -> bool {
    matches!(
        a,
        "--smp"
            | "--mem"
            | "--gic"
            | "--append"
            | "--timeout"
            | "--qemu-log"
            | "--disk"
            | "--kbd"
            | "--theme"
            | "--tz"
            | "--res"
            | "--scale"
            | "--gpu"
            | "--bus"
            | "--ssh-key"
    )
}

impl Session {
    pub fn start(so: &SessionOpts) -> Result<Session, String> {
        let o = &so.common;
        let kernel = crate::build(o)?;
        let mut cfg = crate::qemu_config(o, kernel, Display::Headless, &so.append);
        let dir = crate::root().join("target").join("vibeos");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let mut sock = dir.join(format!("qmp-{}.sock", std::process::id()));
        // sun_path is 104 bytes on macOS; WSL's DrvFs (/mnt/<drive>) cannot hold sockets at all.
        if sock.as_os_str().len() > 100 || !crate::qmp::can_bind(&sock) {
            sock = std::env::temp_dir().join(format!("vibeos-qmp-{}.sock", std::process::id()));
        }
        let _ = std::fs::remove_file(&sock);
        cfg.extra.extend([
            "-qmp".into(),
            format!("unix:{},server=on,wait=off", sock.display()),
        ]);
        let timeout = Duration::from_secs(o.timeout.unwrap_or(60));
        let deadline = Instant::now() + timeout;
        eprintln!(
            "xtask: {:?} accel, {} CPU(s), headless with QMP, timeout {}s",
            cfg.accel,
            cfg.smp,
            timeout.as_secs()
        );
        let mut child = cfg
            .command()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| format!("qemu-system-aarch64: {e}"))?;
        let stdin = child.stdin.take();
        let serial = Arc::new(SerialLog::default());
        let stdout = child.stdout.take().unwrap();
        let log = serial.clone();
        let quiet = so.quiet;
        std::thread::spawn(move || {
            let mut out = std::io::stdout();
            for line in BufReader::new(stdout).split(b'\n') {
                let Ok(l) = line else { break };
                let l = String::from_utf8_lossy(&l)
                    .trim_end_matches('\r')
                    .to_string();
                if !quiet {
                    let _ = writeln!(out, "{l}");
                }
                log.lines.lock().unwrap().push(l);
                log.cond.notify_all();
            }
            // EOF: wake waiters so they notice QEMU is gone.
            log.lines.lock().unwrap().push(String::from("\u{0}EOF"));
            log.cond.notify_all();
        });
        let qmp = match Qmp::connect(&sock, Duration::from_secs(10)) {
            Ok(q) => q,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };
        let mut s = Session {
            child,
            stdin,
            qmp,
            serial,
            sock,
            cursor: 0,
            screen: o.screen,
            pointer: (0, 0),
            deadline,
        };
        if let Err(e) = s.wait_serial(&so.ready, timeout) {
            s.kill();
            return Err(e);
        }
        // "... virtio-gpu: display 1280x800 (stride ..." (or ramfb:, simplefb:)
        let found = DRIVERS.iter().find_map(|d| {
            let key = format!("{d}: display ");
            let m = s.find_serial(&key)?;
            let dims = m.split(key.as_str()).nth(1)?.split_whitespace().next()?;
            let (w, h) = dims.split_once('x')?;
            Some((w.parse().ok()?, h.parse().ok()?))
        });
        if let Some(wh) = found {
            s.screen = wh;
        }
        Ok(s)
    }

    /// Follows runtime mode switches (`virtio-gpu: mode set to WxH`, `ramfb: ...`): pointer
    /// coordinates map to the current mode.
    pub fn refresh_screen(&mut self) {
        let last = self
            .serial
            .lines
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|l| {
                DRIVERS
                    .iter()
                    .any(|d| l.contains(&format!("{d}: mode set to ")))
            })
            .cloned();
        if let Some(l) = last {
            let dims = l.split("mode set to ").nth(1).unwrap_or("");
            if let Some((w, h)) = dims.trim().split_once('x')
                && let (Ok(w), Ok(h)) = (w.trim().parse(), h.trim().parse())
            {
                self.screen = (w, h);
            }
        }
    }

    pub(crate) fn find_serial(&self, text: &str) -> Option<String> {
        self.serial
            .lines
            .lock()
            .unwrap()
            .iter()
            .find(|l| l.contains(text))
            .cloned()
    }

    /// Where the next [`Session::wait_serial`] starts looking.
    pub(crate) fn position(&self) -> usize {
        self.cursor
    }

    /// Makes the next [`Session::wait_serial`] look from an earlier [`Session::position`]
    /// (for lines whose order with others is not fixed).
    pub(crate) fn rewind(&mut self, to: usize) {
        self.cursor = self.cursor.min(to);
    }

    /// All serial lines so far.
    pub fn serial_lines(&self) -> Vec<String> {
        self.serial.lines.lock().unwrap().clone()
    }

    /// Waits until a serial line at or after the cursor contains `text`; moves the cursor past
    /// it and returns the line.
    pub fn wait_serial(&mut self, text: &str, timeout: Duration) -> Result<String, String> {
        let end = (Instant::now() + timeout).min(self.deadline);
        let mut lines = self.serial.lines.lock().unwrap();
        loop {
            if let Some(i) = lines[self.cursor..].iter().position(|l| l.contains(text)) {
                let i = self.cursor + i;
                self.cursor = i + 1;
                return Ok(lines[i].clone());
            }
            if lines.last().is_some_and(|l| l == "\u{0}EOF") {
                return Err(format!("QEMU exited before printing \"{text}\""));
            }
            let now = Instant::now();
            if now >= end {
                return Err(format!("timeout waiting for serial output \"{text}\""));
            }
            lines = self.serial.cond.wait_timeout(lines, end - now).unwrap().0;
        }
    }

    pub fn qmp(&mut self, cmd: &str, args: Option<&str>) -> Result<(), String> {
        self.qmp.execute(cmd, args).map(|_| ())
    }

    fn send_events(&mut self, events: &[String]) -> Result<(), String> {
        let a = format!("{{\"events\":[{}]}}", events.join(","));
        self.qmp("input-send-event", Some(&a))
    }

    /// Pointer to pixel (x, y): QEMU's absolute axes are 0..=0x7fff over the screen, encoded the
    /// way QEMU's own UIs do it (`x * 0x7fff / width`).
    pub fn move_to(&mut self, x: u32, y: u32) -> Result<(), String> {
        self.refresh_screen();
        let ax = x as u64 * 0x7fff / self.screen.0.max(1) as u64;
        let ay = y as u64 * 0x7fff / self.screen.1.max(1) as u64;
        self.pointer = (x, y);
        self.send_events(&[
            format!("{{\"type\":\"abs\",\"data\":{{\"axis\":\"x\",\"value\":{ax}}}}}"),
            format!("{{\"type\":\"abs\",\"data\":{{\"axis\":\"y\",\"value\":{ay}}}}}"),
        ])
    }

    pub fn button(&mut self, btn: &str, down: bool) -> Result<(), String> {
        self.send_events(&[format!(
            "{{\"type\":\"btn\",\"data\":{{\"down\":{down},\"button\":{}}}}}",
            quote(btn)
        )])
    }

    fn key_event(code: &str, down: bool) -> String {
        format!(
            "{{\"type\":\"key\",\"data\":{{\"down\":{down},\"key\":{{\"type\":\"qcode\",\"data\":{}}}}}}}",
            quote(code)
        )
    }

    /// Presses the keys of a chord in order, then releases them in reverse order.
    pub fn chord(&mut self, keys: &[&str]) -> Result<(), String> {
        let downs: Vec<String> = keys.iter().map(|k| Self::key_event(k, true)).collect();
        self.send_events(&downs)?;
        std::thread::sleep(Duration::from_millis(5));
        let ups: Vec<String> = keys
            .iter()
            .rev()
            .map(|k| Self::key_event(k, false))
            .collect();
        self.send_events(&ups)
    }

    /// Presses (`down`) or releases keys without the matching other half.
    pub fn keys(&mut self, keys: &[&str], down: bool) -> Result<(), String> {
        let evs: Vec<String> = if down {
            keys.iter().map(|k| Self::key_event(k, true)).collect()
        } else {
            keys.iter()
                .rev()
                .map(|k| Self::key_event(k, false))
                .collect()
        };
        self.send_events(&evs)
    }

    /// Writes a line to the guest's serial console (QEMU stdin).
    pub fn serial_line(&mut self, text: &str) -> Result<(), String> {
        let w = self.stdin.as_mut().ok_or("no serial input")?;
        w.write_all(format!("{text}\r").as_bytes())
            .and_then(|_| w.flush())
            .map_err(|e| format!("serial input: {e}"))
    }

    /// Writes raw bytes to the guest's serial console (Ctrl-C is `\x03`).
    pub fn serial_bytes(&mut self, bytes: &[u8]) -> Result<(), String> {
        let w = self.stdin.as_mut().ok_or("no serial input")?;
        w.write_all(bytes)
            .and_then(|_| w.flush())
            .map_err(|e| format!("serial input: {e}"))
    }

    pub fn type_text(&mut self, text: &str) -> Result<(), String> {
        for c in text.chars() {
            let (shift, code) = qcode_for(c).ok_or_else(|| format!("cannot type '{c}'"))?;
            if shift {
                self.chord(&["shift", code])?;
            } else {
                self.chord(&[code])?;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    /// `screendump` of the primary console; `.ppm` paths are written as PPM, others as PNG.
    pub fn screendump(&mut self, path: &Path) -> Result<(), String> {
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|e| e.to_string())?
                .join(path)
        };
        if let Some(d) = abs.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        let fmt = if abs.extension().is_some_and(|e| e == "ppm") {
            "ppm"
        } else {
            "png"
        };
        let _ = std::fs::remove_file(&abs);
        let a = format!(
            "{{\"filename\":{},\"format\":\"{fmt}\"}}",
            quote(&abs.display().to_string())
        );
        self.qmp("screendump", Some(&a))?;
        if !abs.exists() {
            return Err(format!("screendump did not create {}", abs.display()));
        }
        Ok(())
    }

    /// Runs a script (see [`HELP`]).
    pub fn run_script(&mut self, script: &str) -> Result<(), String> {
        for cmd in split_script(script) {
            let (op, arg) = match cmd.split_once(char::is_whitespace) {
                Some((o, a)) => (o, unquote(a.trim())),
                None => (cmd.as_str(), String::new()),
            };
            let num = |s: &str| {
                s.parse::<u32>()
                    .map_err(|_| format!("bad number in '{cmd}'"))
            };
            match op {
                "move" => {
                    let mut it = arg.split_whitespace();
                    let (x, y) = (num(it.next().unwrap_or(""))?, num(it.next().unwrap_or(""))?);
                    self.move_to(x, y)?;
                }
                "click" => {
                    let b = if arg.is_empty() { "left" } else { arg.as_str() };
                    self.button(b, true)?;
                    std::thread::sleep(Duration::from_millis(5));
                    self.button(b, false)?;
                }
                "down" | "up" => {
                    let b = if arg.is_empty() { "left" } else { arg.as_str() };
                    self.button(b, op == "down")?;
                }
                "key" => {
                    let keys: Vec<&str> = arg.split('+').filter(|k| !k.is_empty()).collect();
                    if keys.is_empty() {
                        return Err(format!("'{cmd}': no key"));
                    }
                    self.chord(&keys)?;
                }
                "press" | "release" => {
                    let keys: Vec<&str> = arg.split('+').filter(|k| !k.is_empty()).collect();
                    self.keys(&keys, op == "press")?;
                }
                "serial" => self.serial_line(&arg)?,
                "type" => self.type_text(&arg)?,
                "sleep" => std::thread::sleep(Duration::from_millis(num(&arg)? as u64)),
                "wait" => {
                    self.wait_serial(&arg, Duration::from_secs(10))?;
                }
                "shot" => self.screendump(Path::new(&arg))?,
                other => return Err(format!("unknown script command '{other}'")),
            }
        }
        Ok(())
    }

    /// Powers QEMU off and reaps it.
    pub fn quit(mut self) {
        let _ = self.qmp("quit", None);
        let grace = Instant::now() + Duration::from_secs(5);
        while self.child.try_wait().ok().flatten().is_none() && Instant::now() < grace {
            std::thread::sleep(Duration::from_millis(10));
        }
        self.kill();
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.sock);
    }
}

/// A session dropped on an error path still stops its QEMU (no orphan keeps the console).
impl Drop for Session {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            self.kill();
        }
    }
}

/// Splits on ';' and newlines outside double quotes.
fn split_script(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut q = false;
    for c in s.chars() {
        match c {
            '"' => {
                q = !q;
                cur.push(c);
            }
            ';' | '\n' if !q => {
                if !cur.trim().is_empty() {
                    out.push(cur.trim().to_string());
                }
                cur.clear();
            }
            c => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

fn unquote(s: &str) -> String {
    s.strip_prefix('"')
        .and_then(|t| t.strip_suffix('"'))
        .unwrap_or(s)
        .to_string()
}

/// QEMU qcode (and whether shift is needed) for an ASCII character on a US layout.
pub fn qcode_for(c: char) -> Option<(bool, &'static str)> {
    const LOWER: [&str; 26] = [
        "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r",
        "s", "t", "u", "v", "w", "x", "y", "z",
    ];
    const DIGITS: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
    Some(match c {
        'a'..='z' => (false, LOWER[c as usize - 'a' as usize]),
        'A'..='Z' => (true, LOWER[c as usize - 'A' as usize]),
        '0'..='9' => (false, DIGITS[c as usize - '0' as usize]),
        ' ' => (false, "spc"),
        '\n' => (false, "ret"),
        '\t' => (false, "tab"),
        '-' => (false, "minus"),
        '=' => (false, "equal"),
        ',' => (false, "comma"),
        '.' => (false, "dot"),
        '/' => (false, "slash"),
        ';' => (false, "semicolon"),
        '\'' => (false, "apostrophe"),
        '[' => (false, "bracket_left"),
        ']' => (false, "bracket_right"),
        '\\' => (false, "backslash"),
        '`' => (false, "grave_accent"),
        '!' => (true, "1"),
        '@' => (true, "2"),
        '#' => (true, "3"),
        '$' => (true, "4"),
        '%' => (true, "5"),
        '^' => (true, "6"),
        '&' => (true, "7"),
        '*' => (true, "8"),
        '(' => (true, "9"),
        ')' => (true, "0"),
        '_' => (true, "minus"),
        '+' => (true, "equal"),
        '<' => (true, "comma"),
        '>' => (true, "dot"),
        '?' => (true, "slash"),
        ':' => (true, "semicolon"),
        '"' => (true, "apostrophe"),
        '{' => (true, "bracket_left"),
        '}' => (true, "bracket_right"),
        '|' => (true, "backslash"),
        '~' => (true, "grave_accent"),
        _ => return None,
    })
}

pub fn main(args: &[String]) -> Result<ExitCode, String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print!("{HELP}");
        return Ok(ExitCode::SUCCESS);
    }
    let (pos, own, rest) = split_args(
        args,
        &["--quiet"],
        &["--script", "--wait", "--ready", "--serial", "--script-file"],
    );
    let [out] = pos.as_slice() else {
        return Err(format!(
            "screenshot needs exactly one output file\n\n{HELP}"
        ));
    };
    let mut common = crate::parse(&rest)?;
    let append = std::mem::take(&mut common.append);
    let mut so = SessionOpts {
        common,
        ready: "init: boot complete".into(),
        quiet: false,
        append,
    };
    let mut script = String::new();
    let mut wait = 0.3f64;
    let mut serial_out = None;
    for (k, v) in own {
        match k.as_str() {
            "--script" => script.push_str(&format!("{v}\n")),
            "--script-file" => {
                script.push_str(&std::fs::read_to_string(&v).map_err(|e| format!("{v}: {e}"))?)
            }
            "--wait" => wait = v.parse().map_err(|_| "bad --wait")?,
            "--ready" => so.ready = v,
            "--serial" => serial_out = Some(v),
            "--quiet" => so.quiet = true,
            _ => {}
        }
    }
    let mut s = Session::start(&so)?;
    std::thread::sleep(Duration::from_secs_f64(wait.max(0.0)));
    let r = s
        .run_script(&script)
        .and_then(|_| s.screendump(Path::new(out)));
    if let Some(f) = serial_out {
        let _ = std::fs::write(&f, s.serial_lines().join("\n") + "\n");
    }
    s.quit();
    r?;
    eprintln!("xtask: screenshot written to {out}");
    Ok(ExitCode::SUCCESS)
}
