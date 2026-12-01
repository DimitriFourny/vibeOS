//! The shell's state, its entry point (mode selection) and the process builtins (`ps`,
//! `threads`, `mem`, `jobs`, `kill`, `poweroff`, `reboot`, `exit`).

use alloc::string::String;
use alloc::vec::Vec;

use vibe_rt::abi::{obj, state};
use vibe_rt::io::Stream;
use vibe_rt::process::{self, Process};
use vibe_rt::tty::Control;
use vibe_rt::{Error, Handle, env, fs, sysinfo};

use crate::exec::Flow;
use crate::{files, out, term};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Prompt and line editor.
    Interactive,
    /// `-c` or a script.
    Script,
    /// `--builtin`: one builtin as a pipeline stage or background job.
    Stage,
}

/// A background job: the processes of one pipeline.
pub struct Job {
    /// The last command's pid (what `kill` and the messages use).
    pub pid: u64,
    pub name: String,
    pub procs: Vec<Process>,
}

pub struct Shell {
    pub input: Stream,
    pub out: out::Out,
    pub root: Option<Handle>,
    pub jobs: Vec<Job>,
    /// Bytes read but not consumed yet.
    pub pending: Vec<u8>,
    pub term: term::Term,
    pub mode: Mode,
    /// Shell variables that are not exported (exported ones live in `vibe_rt::env`).
    pub locals: Vec<(String, String)>,
    /// `$?`.
    pub status: i32,
    /// `$0` then the positional parameters `$1`...: this shell's own (never inherited).
    pub params: Vec<String>,
    /// The running builtin printed an error (its status is 1).
    pub failed: bool,
    /// Ctrl-C ended the foreground job: the rest of the command line is abandoned.
    pub interrupted: bool,
    /// The running builtin's output is redirected (no colours).
    pub redirected: bool,
    /// Input of the running builtin (`< file`).
    pub builtin_in: Option<Stream>,
}

/// Where the shell starts and `cd` without arguments goes.
pub fn home() -> &'static str {
    if fs::metadata("/data").is_ok_and(|m| m.is_dir()) {
        "/data"
    } else {
        "/"
    }
}

pub fn main() -> i32 {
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
    let root = process::take_startup_handle_of_type(obj::RESOURCE);
    let args: Vec<&str> = process::args().skip(1).collect();
    let ctl = Control::from_startup();
    let on_console = input
        .handle()
        .info()
        .is_ok_and(|i| i.obj_type == obj::CONSOLE);
    if args.is_empty() && ctl.is_none() && on_console {
        return crate::console::relay(input, out, root);
    }
    let mode = match args.first() {
        None => Mode::Interactive,
        Some(&"--builtin") => Mode::Stage,
        Some(_) => Mode::Script,
    };
    let mut sh = Shell {
        input,
        out: out::Out::new(out),
        root,
        jobs: Vec::new(),
        pending: Vec::new(),
        term: term::Term::new(ctl, mode),
        mode,
        locals: Vec::new(),
        status: 0,
        params: alloc::vec![String::from("sh")],
        failed: false,
        interrupted: false,
        redirected: false,
        builtin_in: None,
    };
    match (mode, args.as_slice()) {
        (Mode::Stage, [_, w @ ..]) if !w.is_empty() => sh.stage(w),
        // POSIX: after the commands, `$0` and then `$1`...
        (Mode::Script, ["-c", text, rest @ ..]) => sh.script(text, rest),
        (Mode::Script, [path, ..]) if !path.starts_with('-') => match fs::read_to_string(path) {
            Ok(text) => sh.script(&text, &args),
            Err(e) => {
                out!(sh, "sh: {}: {}\n", path, files::msg(e));
                127
            }
        },
        (Mode::Interactive, _) => sh.interactive(),
        _ => {
            out!(
                sh,
                "usage: sh [-c commands [name [args]] | script [args]]\n"
            );
            2
        }
    }
}

impl Shell {
    fn interactive(&mut self) -> i32 {
        // (A terminal window starts on a clean line.)
        let nl = if self.term.color { "" } else { "\n" };
        out!(self, "{}vibeOS shell. Type 'help'.\n", nl);
        loop {
            self.reap(true);
            let Some(line) = self.next_line() else {
                return 0;
            };
            if let Flow::Exit(code) = self.run_text(&line) {
                return code;
            }
        }
    }

    /// Runs `text` with `$0` = `params[0]` (else `sh`) and the positional parameters after it.
    fn script(&mut self, text: &str, params: &[&str]) -> i32 {
        if !params.is_empty() {
            self.params = params.iter().map(|a| String::from(*a)).collect();
        }
        match self.run_text(text) {
            Flow::Exit(code) => code,
            Flow::Next => self.status,
        }
    }

    /// `sh --builtin name args...`.
    fn stage(&mut self, w: &[&str]) -> i32 {
        self.failed = false;
        if let Some(code) = self.builtin(w) {
            return code;
        }
        let _ = self.out.flush();
        self.failed as i32
    }

    /// Runs builtin `w[0]` (see [`crate::builtins::is_builtin`]). `Some(code)` from `exit`
    /// means the shell must exit; otherwise the status is in `self.failed`.
    pub fn builtin(&mut self, w: &[&str]) -> Option<i32> {
        if self.file_command(w[0], &w[1..]) || self.shell_builtin(w[0], &w[1..]) {
            return None;
        }
        match w[0] {
            "ps" => self.ps(),
            "threads" => self.threads(),
            "mem" => self.mem(),
            "jobs" => {
                self.reap(false);
                for j in &self.jobs {
                    out!(self, "{:>5} {}\n", j.pid, j.name);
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
                None => err!(self, "{}: not permitted\n", w[0]),
            },
            "exit" => {
                // Interactive `exit` ends with 0 (what the console and the terminal expect);
                // a script's with the last status.
                let dflt = if self.mode == Mode::Interactive {
                    0
                } else {
                    self.status
                };
                return match w.get(1).map(|a| a.parse::<i32>()) {
                    None => Some(dflt),
                    Some(Ok(c)) => Some(c),
                    Some(Err(_)) => {
                        err!(self, "exit: {}: not a number\n", w[1]);
                        Some(2)
                    }
                };
            }
            _ => err!(self, "sh: {}: not a builtin\n", w[0]),
        }
        None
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
            return err!(self, "usage: kill <pid>\n");
        };
        match self.jobs.iter().position(|j| j.pid == pid) {
            Some(i) => {
                let j = self.jobs.remove(i);
                for p in &j.procs {
                    let _ = p.kill();
                }
                let mut code = 0;
                for p in &j.procs {
                    code = p.wait().unwrap_or(0);
                }
                out!(self, "[{}] killed ({})\n", pid, code);
            }
            // Not ours: any process, if we hold the root resource.
            None => match &self.root {
                Some(r) => match Process::open(r, pid, vibe_rt::abi::rights::SAME) {
                    Ok(p) => {
                        let _ = p.kill();
                        let code = p.wait().unwrap_or(0);
                        out!(self, "{} killed ({})\n", pid, code);
                    }
                    Err(Error::NOT_FOUND) => err!(self, "kill: {}: no such process\n", pid),
                    Err(e) => err!(self, "kill: {}: {}\n", pid, files::msg(e)),
                },
                None => err!(self, "kill: {}: no such job\n", pid),
            },
        }
    }

    /// Collects finished background jobs.
    pub fn reap(&mut self, report: bool) {
        let mut i = 0;
        while i < self.jobs.len() {
            let done = self.jobs[i]
                .procs
                .iter()
                .all(|p| matches!(p.try_wait(), Ok(Some(_)) | Err(_)));
            if done {
                let j = self.jobs.remove(i);
                let code = j
                    .procs
                    .last()
                    .and_then(|p| p.try_wait().ok().flatten())
                    .unwrap_or(0);
                if report {
                    out!(self, "[{}] {} done ({})\n", j.pid, j.name, code);
                }
            } else {
                i += 1;
            }
        }
    }

    /// The value of a variable (exported or not).
    pub fn lookup(&self, name: &str) -> Option<String> {
        env::var(name).or_else(|| {
            self.locals
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        })
    }

    /// `NAME=value`: an exported variable stays exported.
    pub fn assign(&mut self, name: &str, value: &str) {
        if env::var(name).is_some() {
            let _ = env::set_var(name, value);
        } else if let Some(e) = self.locals.iter_mut().find(|(k, _)| k == name) {
            e.1 = String::from(value);
        } else {
            self.locals.push((String::from(name), String::from(value)));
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
