//! sh: a small interactive shell.
//!
//! I/O is abstract: it reads and writes a byte stream over the handles it was given
//! (startup handle 0 = input, 1 = output; a console object or a channel), so the same binary
//! runs on the serial console and inside the GUI terminal. Optional startup handles, found by
//! type: the root resource (enables `poweroff`) and a `vibe_rt::tty` control channel (the
//! terminal: window size, Ctrl-C).
//!
//! Every mode has the line editor (`lineedit`: editing keys, history, Tab completion) and
//! the prompt `vibe:<cwd>$ `; in a terminal it is coloured and so is `ls` (see `term`).
//! Words may be quoted (`"a b"`, `'a b'`, `\ `); relative paths resolve against the working
//! directory (`/data` when it exists, else `/`).
//!
//! Builtins (`help` lists them): the file commands of [`files`] (`ls`, `cat`, `cd`, `pwd`,
//! `mkdir`, `rm`, `rmdir`, `mv`, `cp`, `touch`, `write`, `echo`, `df`, `stat`, `sync`, with
//! `> file` / `>> file` for `echo` and `cat`), the shell commands of [`builtins`] (`help`,
//! `clear`, `history`, `uname`, `date`, `uptime`) and here `ps`, `threads`, `mem`, `jobs`,
//! `kill`, `poweroff`, `reboot`, `exit`, `run` (`kill` ends a job, or with the root resource
//! any process by pid). Anything else runs `/bin/<name>` (or a path)
//! with the shell's streams; `&` runs it in the background. Ctrl-C interrupts the
//! foreground program.

#![no_std]
#![no_main]

extern crate alloc;

macro_rules! out {
    ($sh:expr, $($arg:tt)*) => {{ let _ = core::fmt::Write::write_fmt(&mut $sh.out, format_args!($($arg)*)); }};
}

mod builtins;
mod files;
mod lineedit;
mod out;
mod term;

use alloc::string::String;
use alloc::vec::Vec;

use vibe_rt::abi::{obj, state};
use vibe_rt::io::Stream;
use vibe_rt::process::{self, Process};
use vibe_rt::{Error, Handle, fs, sysinfo};

vibe_rt::entry!(main);

struct Shell {
    input: Stream,
    out: out::Out,
    root: Option<Handle>,
    jobs: Vec<(u64, String, Process)>,
    /// Bytes read but not consumed yet.
    pending: Vec<u8>,
    /// Working directory (absolute, normalised).
    cwd: String,
    term: term::Term,
}

/// Where the shell starts and `cd` without arguments goes.
fn home() -> &'static str {
    if fs::exists("/data") { "/data" } else { "/" }
}

fn main() -> i32 {
    let (Some(i), Some(o)) = (
        process::take_startup_handle(0),
        process::take_startup_handle(1),
    ) else {
        vibe_rt::println!("sh: needs input and output handles");
        return 2;
    };
    let (Ok(input), Ok(out)) = (Stream::new(i), Stream::new(o)) else {
        return 2;
    };
    let term = term::Term::new(&input);
    let mut sh = Shell {
        input,
        out: out::Out::new(out),
        // By type: in a terminal, startup handle 2 is the control channel.
        root: process::take_startup_handle_of_type(obj::RESOURCE),
        jobs: Vec::new(),
        pending: Vec::new(),
        cwd: String::from(home()),
        term,
    };
    // (A terminal window starts on a clean line.)
    let nl = if sh.term.ctl.is_some() { "" } else { "\n" };
    out!(sh, "{}vibeOS shell. Type 'help'.\n", nl);
    loop {
        sh.reap(true);
        let Some(line) = sh.next_line() else {
            return 0;
        };
        let words = files::split_words(&line);
        let words: Vec<&str> = words.iter().map(|w| w.as_str()).collect();
        if words.is_empty() {
            continue;
        }
        if sh.command(&words) {
            return 0;
        }
    }
}

impl Shell {
    /// Runs one command; returns true to exit the shell.
    fn command(&mut self, w: &[&str]) -> bool {
        if self.file_command(w[0], &w[1..]) || self.builtin(w[0], &w[1..]) {
            return false;
        }
        match w[0] {
            "ps" => self.ps(),
            "threads" => self.threads(),
            "mem" => self.mem(),
            "jobs" => {
                self.reap(false);
                for (pid, name, _) in &self.jobs {
                    out!(self, "{:>5} {}\n", pid, name);
                }
            }
            "kill" => self.kill(w.get(1).copied()),
            "poweroff" | "reboot" => match &self.root {
                Some(r) => {
                    out!(self, "{}...\n", w[0]);
                    // Say it before the machine goes.
                    let _ = self.out.flush();
                    let _ = sysinfo::poweroff(r, w[0] == "reboot");
                }
                None => out!(self, "{}: not permitted\n", w[0]),
            },
            "exit" => return true,
            "run" if w.len() > 1 => self.run(&w[1..]),
            "run" => out!(self, "usage: run <prog> [args] [&]\n"),
            _ => self.run(w),
        }
        false
    }

    fn ps(&mut self) {
        let Ok(ps) = sysinfo::processes() else { return };
        // MEM: private memory plus a share of shared buffers (as the System Monitor shows
        // it; the column adds up); SHR: pages also mapped elsewhere.
        out!(
            self,
            "  PID  PPID STATE    THR  CPU(ms)   MEM(K)   SHR(K) NAME\n"
        );
        for p in ps {
            out!(
                self,
                "{:>5} {:>5} {:<8} {:>3} {:>8} {:>8} {:>8} {}\n",
                p.pid,
                p.parent,
                state_name(p.state),
                p.threads,
                p.cpu_ns / 1_000_000,
                p.pss_bytes / 1024,
                p.shared_bytes / 1024,
                sysinfo::name_str(&p.name)
            );
        }
    }

    fn threads(&mut self) {
        let Ok(ts) = sysinfo::threads() else { return };
        out!(self, "  TID   PID CPU STATE    CPU(ms) NAME\n");
        for t in ts {
            out!(
                self,
                "{:>5} {:>5} {:>3} {:<8} {:>7} {}\n",
                t.tid,
                t.pid,
                t.cpu,
                state_name(t.state),
                t.cpu_ns / 1_000_000,
                sysinfo::name_str(&t.name)
            );
        }
    }

    fn mem(&mut self) {
        let Ok(s) = sysinfo::system() else { return };
        let apps: u64 = sysinfo::processes()
            .map(|ps| ps.iter().map(|p| p.pss_bytes).sum())
            .unwrap_or(0);
        let up = s.uptime_ns / 1_000_000;
        out!(
            self,
            "uptime {}.{:03} s, {} CPUs, {} processes, {} threads\n\
             memory: {} KiB total, {} KiB free, apps {} KiB, kernel heap {} KiB\n",
            up / 1000,
            up % 1000,
            s.cpu_count,
            s.process_count,
            s.thread_count,
            s.total_ram / 1024,
            s.free_ram / 1024,
            apps / 1024,
            s.kernel_heap / 1024
        );
        for c in 0..s.cpu_count as usize {
            let idle = s.idle_ns[c.min(7)];
            let busy = s.uptime_ns.saturating_sub(idle);
            out!(
                self,
                "cpu{}: {}% busy since boot\n",
                c,
                busy * 100 / s.uptime_ns.max(1)
            );
        }
    }

    fn kill(&mut self, arg: Option<&str>) {
        let Some(pid) = arg.and_then(|a| a.parse::<u64>().ok()) else {
            return out!(self, "usage: kill <pid>\n");
        };
        match self.jobs.iter().find(|j| j.0 == pid) {
            Some((_, _, p)) => {
                let _ = p.kill();
                let code = p.wait().unwrap_or(0);
                out!(self, "[{}] killed ({})\n", pid, code);
                self.jobs.retain(|j| j.0 != pid);
            }
            // Not ours: any process, if we hold the root resource.
            None => match &self.root {
                Some(r) => match Process::open(r, pid, vibe_rt::abi::rights::SAME) {
                    Ok(p) => {
                        let _ = p.kill();
                        let code = p.wait().unwrap_or(0);
                        out!(self, "{} killed ({})\n", pid, code);
                    }
                    Err(Error::NOT_FOUND) => out!(self, "kill: {}: no such process\n", pid),
                    Err(e) => out!(self, "kill: {}: {}\n", pid, files::msg(e)),
                },
                None => out!(self, "kill: {}: no such job\n", pid),
            },
        }
    }

    fn run(&mut self, w: &[&str]) {
        let (w, background) = match w.last() {
            Some(&"&") => (&w[..w.len() - 1], true),
            _ => (w, false),
        };
        if w.is_empty() {
            return;
        }
        let path = if w[0].contains('/') {
            self.abs(w[0])
        } else {
            alloc::format!("/bin/{}", w[0])
        };
        let p = match self.spawn_job(&path, &w[1..], background) {
            Ok(p) => p,
            Err(Error::NOT_FOUND) => return out!(self, "{}: command not found\n", w[0]),
            Err(e) => return out!(self, "{}: {}\n", w[0], files::msg(e)),
        };
        let pid = p.pid();
        if background {
            out!(self, "[{}] {}\n", pid, w[0]);
            self.jobs.push((pid, String::from(w[0]), p));
            return;
        }
        // Foreground: wait for the child; Ctrl-C interrupts it.
        self.wait_job(&p, pid);
    }

    /// Collects finished background jobs.
    fn reap(&mut self, report: bool) {
        let mut i = 0;
        while i < self.jobs.len() {
            if let Ok(Some(code)) = self.jobs[i].2.try_wait() {
                let (pid, name, _) = self.jobs.remove(i);
                if report {
                    out!(self, "[{}] {} done ({})\n", pid, name, code);
                }
            } else {
                i += 1;
            }
        }
    }
}

fn state_name(s: u32) -> &'static str {
    match s {
        state::RUNNING => "running",
        state::BLOCKED => "blocked",
        state::READY => "ready",
        state::EXITED => "exited",
        _ => "?",
    }
}
