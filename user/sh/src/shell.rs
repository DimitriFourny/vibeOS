//! The shell's state, its entry point (mode selection) and the process builtins (`ps`,
//! `threads`, `mem`, `jobs`, `kill`, `poweroff`, `reboot`).

use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

use sh::syntax::{self, Function};
use vibe_rt::abi::{obj, state};
use vibe_rt::io::Stream;
use vibe_rt::process::{self, Process};
use vibe_rt::tty::Control;
use vibe_rt::{Error, Handle, fs, sysinfo};

use crate::exec::Flow;
use crate::input::In;
use crate::out::{Out, Sink};
use crate::vars::{Var, Vars};
use crate::{files, term};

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
    /// The last command's pid (what `kill`, `wait` and the messages use).
    pub pid: u64,
    pub name: String,
    pub procs: Vec<Process>,
}

pub type Funcs = Rc<BTreeMap<String, Rc<Function>>>;

/// Deepest nesting of function calls, command substitutions and `.` (each also needs room
/// on the stack: see [`STACK_MAX`]).
pub const NEST_MAX: u32 = 200;
/// Stack the shell lets nesting use (of the 1 MiB main stack): past it, the same error as
/// [`NEST_MAX`] (debug builds have large frames).
pub const STACK_MAX: usize = 640 * 1024;
/// Largest script file.
pub const SCRIPT_MAX: usize = syntax::TEXT_MAX;

pub struct Shell {
    /// The shell's own input, and bytes read from it but not consumed yet.
    pub input: Stream,
    pub pending: Vec<u8>,
    /// Redirected inputs of the commands running in the shell, innermost last.
    pub inputs: Vec<In>,
    /// The output of what runs in the shell (stream 1)...
    pub out: Out,
    /// ...and its error stream (2): `None` while it is the output (see [`crate::out`]).
    pub err: Option<Out>,
    /// Command substitutions being collected, innermost last.
    pub sinks: Vec<Sink>,
    pub root: Option<Handle>,
    pub jobs: Vec<Job>,
    /// `$!`.
    pub last_job: Option<u64>,
    pub term: term::Term,
    pub mode: Mode,
    pub vars: Vars,
    pub funcs: Funcs,
    /// `$?`.
    pub status: i32,
    /// `$0` then the positional parameters `$1`...: this shell's own (never inherited).
    pub params: Vec<String>,
    /// The running builtin printed an error (its status is 1)...
    pub failed: bool,
    /// ...unless it set its status itself.
    pub builtin_status: Option<i32>,
    /// Ctrl-C (or the terminal hanging up): everything running is abandoned up to the prompt
    /// (a script ends).
    pub interrupted: bool,
    /// A `^C` waits for the shell's own output to be the output again.
    pub caret: bool,
    /// `$TMPDIR`'s default directory was created (on its first read).
    pub tmp_made: bool,
    /// The defaults (`PWD`, `HOME`, `SHELL`, `USER`, `TMPDIR`: bits in [`default_bit`] order)
    /// that `unset` removed: they then stay unset until assigned.
    pub gone: u8,
    /// The running builtin's output is redirected (no colours).
    pub redirected: bool,
    /// `set -e`, `set -x`, `set -u`, `set -o pipefail`.
    pub errexit: bool,
    pub xtrace: bool,
    pub nounset: bool,
    pub pipefail: bool,
    /// `$RANDOM`'s generator (0: not seeded yet), and the text of the last special variable
    /// read (`$RANDOM`, `$LINENO`).
    pub rng: u64,
    pub special: String,
    /// Inside a condition (`if`, `while`, `until`, `!`, the left of `&&`/`||`): `set -e`
    /// does not apply.
    pub quiet: u32,
    /// Loops around the running command (in this function or substitution).
    pub loops: u32,
    /// Function calls, substitutions and `.` files being run.
    pub depth: u32,
    /// `return` is allowed (in a function or a `.` file).
    pub returnable: u32,
    /// Per function call: the variables `local` (and prefix assignments) replaced.
    pub frames: Vec<Vec<(String, Option<Var>)>>,
    /// Per command substitution: the working directory before a `cd` in it.
    pub cwd_saves: Vec<Option<String>>,
    /// The status of the last command substitution (an assignment-only command's status).
    pub subst_status: Option<i32>,
    /// Errors say `<name>: line N:` (a script, multi-line `-c` text, a `.` file).
    pub name: Option<String>,
    pub line: u32,
    /// Counts commands, to look for Ctrl-C every so often.
    pub tick: u32,
    /// The stack pointer at start.
    pub stack_base: usize,
}

/// The bit of a variable that has a default in [`Shell::gone`] (0: none).
pub fn default_bit(name: &str) -> u8 {
    match name {
        "PWD" => 1,
        "HOME" => 2,
        "SHELL" => 4,
        "USER" => 8,
        "TMPDIR" => 16,
        _ => 0,
    }
}

/// `$TMPDIR` unless set; also `mktemp`'s directory.
pub const TMPDIR: &str = "/data/tmp";

/// `$HOME` unless set: where the shell starts and `cd` without arguments goes.
pub fn home() -> &'static str {
    if fs::metadata("/data").is_ok_and(|m| m.is_dir()) {
        "/data"
    } else {
        "/"
    }
}

/// An address on the current stack.
#[inline(always)]
pub fn stack_here() -> usize {
    let x = 0u8;
    core::hint::black_box(&x) as *const u8 as usize
}

pub fn main() -> i32 {
    let stack_base = stack_here();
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
        pending: Vec::new(),
        inputs: Vec::new(),
        out: {
            let mut o = Out::stream(out);
            o.own = true;
            o
        },
        // The error stream the parent declared (a pipeline stage's, inside `$(...)`, `2>f`),
        // else the output's.
        err: process::take_stderr()
            .and_then(|h| Stream::new(h).ok())
            .map(|s| {
                let mut o = Out::stream(s);
                o.own = true;
                o
            }),
        sinks: Vec::new(),
        root,
        jobs: Vec::new(),
        last_job: None,
        term: term::Term::new(ctl, mode),
        mode,
        vars: Vars::from_env(),
        funcs: Rc::new(BTreeMap::new()),
        status: 0,
        params: alloc::vec![String::from("sh")],
        failed: false,
        builtin_status: None,
        interrupted: false,
        caret: false,
        tmp_made: false,
        gone: 0,
        redirected: false,
        errexit: false,
        xtrace: false,
        nounset: false,
        pipefail: false,
        rng: 0,
        special: String::new(),
        quiet: 0,
        loops: 0,
        depth: 0,
        returnable: 0,
        frames: Vec::new(),
        cwd_saves: Vec::new(),
        subst_status: None,
        name: None,
        line: 0,
        tick: 0,
        stack_base,
    };
    let code = match (mode, args.as_slice()) {
        (Mode::Stage, [_, w @ ..]) if !w.is_empty() => sh.stage(w),
        // POSIX: after the commands, `$0` and then `$1`...
        (Mode::Script, ["-c", text, rest @ ..]) => {
            // Text of several lines (a script given as an argument): errors say where.
            if text.trim_end_matches('\n').contains('\n') {
                sh.name = Some(String::from(rest.first().copied().unwrap_or("sh")));
            }
            sh.script(text, rest)
        }
        (Mode::Script, [path, ..]) if !path.starts_with('-') => match read_script(path) {
            Ok(text) => {
                sh.name = Some(String::from(*path));
                sh.script(&text, &args)
            }
            Err((code, m)) => {
                eout!(sh, "sh: {}: {}\n", path, m);
                code
            }
        },
        (Mode::Interactive, _) => sh.interactive(),
        _ => {
            eout!(
                sh,
                "usage: sh [-c commands [name [args]] | script [args]]\n"
            );
            2
        }
    };
    sh.flush_out();
    code
}

/// A script file's text, or why not with the status it means: 127 not found, else 126 (cannot
/// execute: a directory, too large, unreadable, not text).
pub fn read_script(path: &str) -> Result<String, (i32, &'static str)> {
    // The shell's own `/dev/null` (no such file in the system): empty.
    if path == crate::exec::DEV_NULL {
        return Ok(String::new());
    }
    let cannot = |e: vibe_rt::Error| {
        (
            if e == vibe_rt::Error::NOT_FOUND {
                127
            } else {
                126
            },
            files::msg(e),
        )
    };
    let f = fs::File::open(path).map_err(cannot)?;
    let m = f.metadata().map_err(cannot)?;
    if m.is_dir() {
        return Err((126, "is a directory"));
    }
    if m.size as usize > SCRIPT_MAX {
        return Err((126, "script larger than 1 MiB"));
    }
    let mut buf = alloc::vec![0u8; m.size as usize];
    let mut at = 0;
    while at < buf.len() {
        match f.read(&mut buf[at..]) {
            Ok(0) => break,
            Ok(n) => at += n,
            Err(e) => return Err(cannot(e)),
        }
    }
    buf.truncate(at);
    String::from_utf8(buf).map_err(|_| (126, "not text (UTF-8)"))
}

impl Shell {
    fn interactive(&mut self) -> i32 {
        // (A terminal window starts on a clean line.)
        let nl = if self.term.color { "" } else { "\n" };
        out!(self, "{}vibeOS shell. Type 'help'.\n", nl);
        loop {
            self.reap(true);
            let Some(text) = self.read_command() else {
                return 0;
            };
            if let Flow::Exit(code) = self.run_text(&text) {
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
            _ => self.status,
        }
    }

    /// `sh --builtin name args...`.
    fn stage(&mut self, w: &[&str]) -> i32 {
        let code = match self.builtin(w) {
            Flow::Exit(c) => c,
            _ => self.status,
        };
        self.flush_out();
        code
    }

    /// Process and system builtins; `false` if `cmd` is not one.
    pub fn proc_builtin(&mut self, cmd: &str, args: &[&str]) -> bool {
        match cmd {
            "ps" => self.ps(),
            "threads" => self.threads(),
            "mem" => self.mem(),
            "jobs" => {
                self.reap(false);
                let mut s = String::new();
                for j in &self.jobs {
                    s.push_str(&alloc::format!("{:>5} {}\n", j.pid, j.name));
                }
                self.out.push(s.as_bytes());
            }
            "kill" => self.kill(args.first().copied()),
            "poweroff" | "reboot" => {
                if self.root.is_none() {
                    err!(self, "{}: not permitted\n", cmd);
                    return true;
                }
                out!(self, "{}...\n", cmd);
                // Say it before the machine goes.
                self.flush_out();
                if let Some(r) = &self.root {
                    let _ = sysinfo::poweroff(r, cmd == "reboot");
                }
            }
            _ => return false,
        }
        true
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
                    eout!(self, "[{}] {} done ({})\n", j.pid, j.name, code);
                }
            } else {
                i += 1;
            }
        }
    }

    /// The nesting of functions, substitutions and `.` files may grow by one.
    pub fn may_nest(&self) -> bool {
        self.depth < NEST_MAX && self.stack_base.saturating_sub(stack_here()) < STACK_MAX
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
