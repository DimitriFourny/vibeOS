//! Running the tree: lists and `&&`/`||`, pipelines, simple commands, redirections,
//! expansion, programs, background jobs, exit statuses. Compound commands, functions and
//! substitutions are in [`crate::compound`].
//!
//! A command alone runs in the shell if it is a builtin, a function or a compound command
//! (its redirections applied by swapping the shell's output and pushing an input), otherwise
//! as a process. In a pipeline at most one stage runs in the shell — the compound command or
//! function if there is one, else the last stage if it is a builtin (so `cmd | read x` and
//! `cmd | while read l; do ...; done` keep their variables) — and every other stage is a
//! process (builtins as `sh --builtin ...`), all connected by channels. The kernel's bounded
//! channel queues give back-pressure, and a reader that exits closes its end, so a writer
//! gets `PEER_CLOSED` instead of blocking forever.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use sh::expand::{ExpError, expand_word};
use sh::glob;
use sh::script::{self, Script};
use sh::syntax::{self, AndOr, Command, Connector, Kind, ParseError, Pipeline, Redir, RedirKind};
use vibe_rt::abi::{EXIT_KILLED, rights};
use vibe_rt::channel::Channel;
use vibe_rt::fs::{self, OpenOptions};
use vibe_rt::io::Stream;
use vibe_rt::process::Command as Spawn;
use vibe_rt::session::Child;
use vibe_rt::tty::{Control, Notice, WinSize};
use vibe_rt::{AsHandle, Error, Handle, env, sys};

use crate::builtins::is_builtin;
use crate::files::msg;
use crate::input::In;
use crate::out::{Out, Sink, Target};
use crate::shell::{Job, Mode, Shell};

/// Largest here-document (its text goes through a channel whose queue holds 4 MiB).
pub const HEREDOC_MAX: usize = 1 << 20;

/// What to do after a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    Next,
    /// `break n`, `continue n`: loops still to leave.
    Break(u32),
    Continue(u32),
    /// `return`: leave the function (or `.` file).
    Return,
    /// `exit`: leave the shell with this status.
    Exit(i32),
    /// Ctrl-C, a fatal error, or the output gone: abandon everything up to the prompt (a
    /// script ends with the status).
    Abort,
}

/// The status of a program that exited with `code`: the code itself (0..=255), `128 + n`
/// for a kill or a fault (`EXIT_KILLED` = -9 → 137).
pub fn status_of(code: i64) -> i32 {
    match code {
        0..=255 => code as i32,
        c if c < 0 => 128 + (-c).min(127) as i32,
        c => (c & 0xff) as i32,
    }
}

/// Redirections opened for one command: the input (the last wins), the output files
/// (every one is created, even when a later one wins), and where streams 1 and 2 go once
/// all were applied in order (`>f 2>&1` and `2>&1 >f` differ).
pub struct Opened {
    pub input: Option<Handle>,
    /// `None`: `/dev/null`.
    pub files: Vec<Option<Handle>>,
    pub out: To,
    pub err: To,
}

impl Default for Opened {
    fn default() -> Opened {
        Opened {
            input: None,
            files: Vec::new(),
            out: To::Out,
            err: To::Err,
        }
    }
}

/// Where a stream goes, as redirections say it: the command's output or error stream as
/// it was before them, or one of the files they opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum To {
    Out,
    Err,
    File(usize),
}

/// What a stream of a process stage gets, compared before anything is made (equal: one
/// handle, and the child gets no error stream of its own).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tgt {
    /// The pipe to the next stage.
    Pipe,
    /// The shell's output (`$(...)`'s capture included) or error stream.
    Out,
    Err,
    File(usize),
}

/// Where an output the shell had (1 or 2) went when redirections were applied.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Went {
    Out,
    Err,
    Kept,
}

impl Opened {
    /// An output file (`None`: `/dev/null`) for stream 1, 2 or both.
    fn redirect(&mut self, kind: RedirKind, h: Option<Handle>) {
        let k = To::File(self.files.len());
        self.files.push(h);
        match kind {
            RedirKind::ErrOut | RedirKind::ErrAppend => self.err = k,
            RedirKind::BothOut | RedirKind::BothAppend => (self.out, self.err) = (k, k),
            _ => self.out = k,
        }
    }
}

/// The file every redirection may name: nothing to read, writes dropped (the shell provides
/// it; there is no device file).
pub const DEV_NULL: &str = "/dev/null";

/// What applying redirections in the shell replaced: where the outputs went (`None`:
/// nothing changed), the ones set aside, and `redirected` as it was.
pub struct Applied {
    went: Option<(Went, Went)>,
    kept: (Option<Out>, Option<Out>),
    redirected: bool,
    input: bool,
}

/// One pipeline stage to start as a process.
struct Proc {
    argv: Vec<String>,
    /// `NAME=value` for this command only.
    assigns: Vec<(String, String)>,
    redir: Opened,
    /// Run as `sh --builtin`.
    builtin: bool,
}

impl Shell {
    /// Writes the start of an error message: `<name>: line N: ` in a script, else `sh: `.
    pub fn err_prefix(&mut self, sh_too: bool) {
        // The output buffered before the message goes first (`eout`'s order rule).
        self.eout();
        let o = match &mut self.err {
            Some(e) => e,
            None => &mut self.out,
        };
        if let Some(n) = &self.name {
            let _ = core::fmt::Write::write_fmt(o, format_args!("{}: line {}: ", n, self.line));
        } else if sh_too {
            o.push(b"sh: ");
        }
    }

    /// Parses and runs `text` (a line, a `-c` argument or a script).
    pub fn run_text(&mut self, text: &str) -> Flow {
        self.interrupted = false;
        self.caret = false;
        let list = match syntax::parse_script(text) {
            Ok(l) => l,
            Err(e) => {
                self.syntax_error(&e);
                self.flush_out();
                return match self.mode {
                    Mode::Interactive => Flow::Next,
                    _ => Flow::Exit(2),
                };
            }
        };
        let flow = self.list(&list);
        self.flush_out();
        flow
    }

    pub fn syntax_error(&mut self, e: &ParseError) {
        self.line = e.line;
        self.err_prefix(true);
        eout!(self, "{}\n", e);
        self.status = 2;
    }

    /// An expansion failed: a message (unless already said), status 1, and everything
    /// stops (a script ends, like a POSIX shell's expansion errors).
    pub fn exp_fail(&mut self, e: ExpError) -> Flow {
        if let ExpError::Msg(m) | ExpError::Arith(m) = e {
            self.err_prefix(true);
            eout!(self, "{}\n", m);
            self.status = 1;
        } else if !self.interrupted {
            self.status = 1;
        }
        Flow::Abort
    }

    pub fn list(&mut self, l: &[AndOr]) -> Flow {
        for a in l {
            let f = self.and_or(a);
            if f != Flow::Next {
                return f;
            }
        }
        Flow::Next
    }

    fn and_or(&mut self, a: &AndOr) -> Flow {
        if a.background {
            if !a.rest.is_empty() {
                self.err_prefix(true);
                eout!(self, "& runs one pipeline (no && or || before it)\n");
                self.status = 2;
                return Flow::Next;
            }
            self.background(&a.first);
            return Flow::Next;
        }
        // `set -e` ignores a failure on the left of `&&`/`||`.
        let n = a.rest.len();
        self.quiet += (n > 0) as u32;
        let f = self.pipeline(&a.first);
        self.quiet -= (n > 0) as u32;
        if f != Flow::Next {
            return f;
        }
        for (i, (conn, p)) in a.rest.iter().enumerate() {
            let run = match conn {
                Connector::And => self.status == 0,
                Connector::Or => self.status != 0,
            };
            if !run {
                continue;
            }
            let q = (i + 1 < n) as u32;
            self.quiet += q;
            let f = self.pipeline(p);
            self.quiet -= q;
            if f != Flow::Next {
                return f;
            }
        }
        Flow::Next
    }

    /// Runs a pipeline in the foreground; sets `$?`.
    fn pipeline(&mut self, p: &Pipeline) -> Flow {
        if !p.time {
            return self.pipeline_untimed(p);
        }
        let start = vibe_rt::time::Instant::now();
        let f = self.pipeline_untimed(p);
        if !self.interrupted {
            let ms = start.elapsed().as_millis();
            // bash's format (real time only: there is no per-process CPU time to show).
            eout!(
                self,
                "\nreal\t{}m{}.{:03}s\n",
                ms / 60_000,
                ms / 1000 % 60,
                ms % 1000
            );
        }
        f
    }

    fn pipeline_untimed(&mut self, p: &Pipeline) -> Flow {
        self.quiet += p.bang as u32;
        let f = if p.commands.len() == 1 {
            self.command(&p.commands[0])
        } else {
            self.multi(p)
        };
        if p.bang {
            self.quiet -= 1;
            if f == Flow::Next {
                self.status = (self.status == 0) as i32;
            }
            return f;
        }
        // `set -e`: a failed simple command or pipeline ends the shell (a compound command
        // fails through the command inside it, which is checked there).
        if f == Flow::Next
            && self.errexit
            && self.quiet == 0
            && self.status != 0
            && (p.commands.len() > 1
                || p.commands[0]
                    .compound
                    .as_ref()
                    .is_none_or(|k| matches!(k.kind, Kind::Arith(_) | Kind::Test(_))))
        {
            return Flow::Exit(self.status);
        }
        f
    }

    /// Runs one command in the foreground.
    pub fn command(&mut self, c: &Command) -> Flow {
        if self.poll() {
            return self.stop();
        }
        self.line = c.line;
        match &c.compound {
            Some(k) => self.compound_command(k, &c.redirs),
            None => self.simple(c),
        }
    }

    /// The flow after Ctrl-C or a lost output.
    pub fn stop(&mut self) -> Flow {
        if !self.interrupted && self.out.broken {
            self.status = 1;
        }
        Flow::Abort
    }

    fn simple(&mut self, c: &Command) -> Flow {
        self.subst_status = None;
        let mut argv = match self.expand_args(&c.words) {
            Ok(a) => a,
            Err(e) => return self.exp_fail(e),
        };
        let run = argv.first().is_some_and(|w| w == "run");
        if run {
            argv.remove(0);
            if argv.is_empty() {
                eout!(self, "usage: run <prog> [args] [&]\n");
                self.status = 2;
                return Flow::Next;
            }
        }
        if argv.is_empty() {
            return self.assign_only(c);
        }
        // `command NAME args`: not a function.
        let plain = !run && argv.len() > 1 && argv[0] == "command" && !argv[1].starts_with('-');
        if plain {
            argv.remove(0);
        }
        let assigns = match self.expand_assigns(c) {
            Ok(a) => a,
            Err(e) => return self.exp_fail(e),
        };
        if self.xtrace {
            self.trace(&assigns, &argv);
        }
        if !run {
            if !plain && let Some(f) = self.funcs.get(argv[0].as_str()).cloned() {
                return self.call(f, argv, assigns, &c.redirs);
            }
            if is_builtin(&argv[0]) {
                return self.run_builtin(&argv, &assigns, &c.redirs);
            }
        }
        self.run_program(argv, assigns, &c.redirs)
    }

    /// `NAME=value...` with no command: shell variables; redirections alone create or open
    /// their files. The status is the last substitution's, else 0.
    fn assign_only(&mut self, c: &Command) -> Flow {
        let mut set = Vec::with_capacity(c.assigns.len());
        for (k, w) in &c.assigns {
            let v = match expand_word(w, self) {
                Ok(e) => e.text,
                Err(e) => return self.exp_fail(e),
            };
            let (k, v) = self.appended(k, v);
            if let Err(why) = self.vars.set(k, &v) {
                self.err_prefix(true);
                eout!(self, "{}: {}\n", k, why);
                self.status = 1;
                return Flow::Next;
            }
            if self.xtrace {
                set.push((String::from(k), v));
            }
        }
        if self.xtrace && !set.is_empty() {
            self.trace(&set, &[]);
        }
        let st = self.subst_status.unwrap_or(0);
        if let Err(f) = self.open_redirs(&c.redirs) {
            return f;
        }
        self.status = st;
        Flow::Next
    }

    fn expand_assigns(&mut self, c: &Command) -> Result<Vec<(String, String)>, ExpError> {
        let mut out = Vec::with_capacity(c.assigns.len());
        for (k, w) in &c.assigns {
            let v = expand_word(w, self)?.text;
            let (k, v) = self.appended(k, v);
            out.push((String::from(k), v));
        }
        Ok(out)
    }

    /// `NAME+=value` (the name as the parser keeps it, with its `+`): the name, and the
    /// value appended to the variable's.
    pub fn appended<'k>(&mut self, k: &'k str, v: String) -> (&'k str, String) {
        match k.strip_suffix('+') {
            Some(n) => {
                // `HOME+=/x` appends to the default too.
                let mut old = String::from(sh::expand::Env::var(self, n).unwrap_or(""));
                old.push_str(&v);
                (n, old)
            }
            None => (k, v),
        }
    }

    /// `set -x`: the command as it runs.
    fn trace(&mut self, assigns: &[(String, String)], argv: &[String]) {
        let mut s = String::from("+");
        let quote = |s: &mut String, w: &str| {
            if !w.is_empty()
                && w.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_./=:,+%@".contains(&b))
            {
                s.push_str(w);
            } else {
                s.push('\'');
                s.push_str(&w.replace('\'', "'\\''"));
                s.push('\'');
            }
        };
        for (k, v) in assigns {
            s.push(' ');
            s.push_str(k);
            s.push('=');
            quote(&mut s, v);
        }
        for a in argv {
            s.push(' ');
            quote(&mut s, a);
        }
        s.push('\n');
        self.emsg(s.as_bytes());
    }

    /// A builtin in the shell, with its redirections and its `NAME=value` prefixes for its
    /// duration (`IFS= read -r line`).
    fn run_builtin(
        &mut self,
        argv: &[String],
        assigns: &[(String, String)],
        redirs: &[Redir],
    ) -> Flow {
        let opened = match self.open_redirs(redirs) {
            Ok(o) => o,
            Err(f) => return f,
        };
        let mut saved = Vec::with_capacity(assigns.len());
        for (k, v) in assigns {
            saved.push((k.as_str(), self.vars.var(k).cloned()));
            let _ = self.vars.set(k, v);
        }
        let applied = self.apply(opened);
        let w: Vec<&str> = argv.iter().map(String::as_str).collect();
        let f = self.builtin(&w);
        self.unapply(applied);
        for (k, v) in saved.into_iter().rev() {
            self.vars.put(k, v);
        }
        f
    }

    /// Runs builtin `w[0]` (see [`crate::builtins::is_builtin`]) and sets `$?`.
    pub fn builtin(&mut self, w: &[&str]) -> Flow {
        self.failed = false;
        self.builtin_status = None;
        let f = match self.lang_builtin(w) {
            Some(f) => f,
            None => {
                if !(self.file_command(w[0], &w[1..])
                    || self.shell_builtin(w[0], &w[1..])
                    || self.tool_builtin(w[0], &w[1..])
                    || self.proc_builtin(w[0], &w[1..]))
                {
                    err!(self, "sh: {}: not a builtin\n", w[0]);
                }
                Flow::Next
            }
        };
        self.status = if self.interrupted {
            130
        } else {
            self.builtin_status.unwrap_or(self.failed as i32)
        };
        self.out_check();
        f
    }

    /// A program in the foreground.
    fn run_program(
        &mut self,
        argv: Vec<String>,
        assigns: Vec<(String, String)>,
        redirs: &[Redir],
    ) -> Flow {
        let redir = match self.open_redirs(redirs) {
            Ok(o) => o,
            Err(f) => return f,
        };
        let p = Proc {
            argv,
            assigns,
            redir,
            builtin: false,
        };
        let mut kids = Vec::with_capacity(1);
        let mut codes = Vec::with_capacity(1);
        let mark = self.sinks.len();
        self.start_stages(alloc::vec![Some(p)], false, &mut kids, &mut codes);
        let f = self.finish(&mut kids, &mut codes, None);
        self.sinks.truncate(mark);
        f
    }

    /// Waits for a job's processes and sets `$?` from the last stage (or `inside`, the
    /// status of a stage the shell ran).
    fn finish(
        &mut self,
        kids: &mut [Option<Child>],
        codes: &mut [Option<i64>],
        inside: Option<i32>,
    ) -> Flow {
        let n = kids.len();
        let pid = kids[n - 1].as_ref().map(|k| k.process().pid());
        self.wait_children(kids, codes);
        if let Some(s) = inside {
            self.status = s;
        } else {
            let last = codes[n - 1];
            self.status = match last {
                Some(c) if c == EXIT_KILLED && self.interrupted => 130,
                Some(c) => status_of(c),
                None => 127,
            };
            if self.mode == Mode::Interactive
                && !self.interrupted
                && let (Some(c), Some(pid)) = (last, pid)
                && c != 0
            {
                eout!(self, "[{}] exited with {}\n", pid, c);
            }
        }
        // `set -o pipefail`: the last stage that failed.
        if self.pipefail
            && self.status == 0
            && let Some(c) = codes.iter().rev().flatten().find(|c| **c != 0)
        {
            self.status = status_of(*c);
        }
        if self.interrupted {
            self.status = 130;
            return Flow::Abort;
        }
        Flow::Next
    }

    /// The stage that runs in the shell: a compound command or a function call.
    fn in_shell(&self, c: &Command) -> bool {
        c.compound.is_some()
            || c.words
                .first()
                .and_then(|w| w.plain())
                .is_some_and(|n| self.funcs.contains_key(n))
    }

    fn is_builtin_cmd(&self, c: &Command) -> bool {
        c.compound.is_none()
            && c.words
                .first()
                .and_then(|w| w.plain())
                .is_some_and(|n| is_builtin(n) && !self.funcs.contains_key(n))
    }

    /// A pipeline of several commands.
    fn multi(&mut self, p: &Pipeline) -> Flow {
        let n = p.commands.len();
        let heavy: Vec<usize> = (0..n).filter(|&i| self.in_shell(&p.commands[i])).collect();
        if heavy.len() > 1 {
            self.line = p.commands[heavy[1]].line;
            self.err_prefix(true);
            eout!(
                self,
                "a pipeline runs at most one compound command or function (the shell runs it); \
                 put the others in a function called from 'sh -c' or a script\n"
            );
            self.status = 2;
            return Flow::Abort;
        }
        let inside = heavy
            .first()
            .copied()
            .or_else(|| self.is_builtin_cmd(&p.commands[n - 1]).then_some(n - 1));
        let mut procs = Vec::with_capacity(n);
        for (i, c) in p.commands.iter().enumerate() {
            if Some(i) == inside {
                procs.push(None);
                continue;
            }
            match self.prepare(c) {
                Ok(pr) => procs.push(Some(pr)),
                Err(f) => return f,
            }
        }
        let mut kids = Vec::with_capacity(n);
        let mut codes = Vec::with_capacity(n);
        let mark = self.sinks.len();
        let ends = self.start_stages(procs, false, &mut kids, &mut codes);
        let Some(i) = inside else {
            let f = self.finish(&mut kids, &mut codes, None);
            self.sinks.truncate(mark);
            return f;
        };
        let applied = self.apply(ends);
        let mut flow = self.command(&p.commands[i]);
        let broke = i + 1 < n && self.out.broken;
        // Ctrl-C: the other stages first (one may be the reader this stage's output waits
        // for), then the output is let go of, without waiting for that reader.
        if self.interrupted {
            for k in kids.iter_mut().flatten() {
                let _ = k.interrupt();
            }
        }
        self.unapply(applied);
        // The reader after it went away: that ends this stage only.
        if broke && !self.interrupted && flow == Flow::Abort {
            flow = Flow::Next;
        }
        // `exit` in a stage ends that stage, with its status (it would be a subshell in sh:
        // `... | while read l; do ... exit 1; done`).
        if let Flow::Exit(c) = flow {
            self.status = c;
            flow = Flow::Next;
        }
        let st = self.status;
        codes[i] = Some(st as i64);
        let f = self.finish(&mut kids, &mut codes, (i + 1 == n).then_some(st));
        self.sinks.truncate(mark);
        if f == Flow::Next { flow } else { f }
    }

    /// `pipeline &`: started with an empty input (unless redirected), not waited for.
    fn background(&mut self, p: &Pipeline) {
        if let Some(c) = p.commands.iter().find(|c| self.in_shell(c)) {
            self.line = c.line;
            self.err_prefix(true);
            eout!(
                self,
                "& runs programs, not a compound command or function: use sh -c '...' &\n"
            );
            self.status = 2;
            return;
        }
        let mut procs = Vec::with_capacity(p.commands.len());
        for c in &p.commands {
            match self.prepare(c) {
                Ok(pr) => procs.push(Some(pr)),
                Err(_) => return,
            }
        }
        let name = procs
            .iter()
            .flatten()
            .find(|s| !s.argv.is_empty())
            .map(|s| s.argv[0].clone())
            .unwrap_or_default();
        let mut kids = Vec::new();
        let mut codes = Vec::new();
        let mark = self.sinks.len();
        self.start_stages(procs, true, &mut kids, &mut codes);
        self.sinks.truncate(mark);
        let procs: Vec<_> = kids
            .into_iter()
            .flatten()
            .map(Child::into_process)
            .collect();
        self.status = 0;
        let Some(pid) = procs.last().map(|p| p.pid()) else {
            return;
        };
        if self.mode == Mode::Interactive {
            eout!(self, "[{}] {}\n", pid, name);
        }
        self.last_job = Some(pid);
        self.jobs.push(Job { pid, name, procs });
    }

    /// Expands a simple command and opens its redirections, for a process.
    fn prepare(&mut self, c: &Command) -> Result<Proc, Flow> {
        self.line = c.line;
        let mut argv = self.expand_args(&c.words).map_err(|e| self.exp_fail(e))?;
        let mut run = false;
        if argv.first().is_some_and(|w| w == "run") {
            argv.remove(0);
            run = true;
            if argv.is_empty() {
                eout!(self, "usage: run <prog> [args] [&]\n");
                self.status = 2;
                return Err(Flow::Next);
            }
        }
        if !run && argv.len() > 1 && argv[0] == "command" && !argv[1].starts_with('-') {
            argv.remove(0);
        } else if !run
            && argv
                .first()
                .is_some_and(|w| self.funcs.contains_key(w.as_str()))
        {
            self.err_prefix(true);
            eout!(
                self,
                "{}: a function named by an expansion cannot run in a pipeline\n",
                argv[0]
            );
            self.status = 1;
            return Err(Flow::Next);
        }
        let assigns = self.expand_assigns(c).map_err(|e| self.exp_fail(e))?;
        let redir = self.open_redirs(&c.redirs)?;
        let builtin = !run && argv.first().is_some_and(|w| is_builtin(w));
        Ok(Proc {
            argv,
            assigns,
            redir,
            builtin,
        })
    }

    /// Words as command arguments: expansions, the splitting of substitutions, filename
    /// patterns.
    pub fn expand_args(&mut self, words: &[syntax::Word]) -> Result<Vec<String>, ExpError> {
        let mut fields = Vec::with_capacity(words.len());
        let mut used = 0;
        for w in words {
            sh::expand::expand_fields_in(w, self, &mut fields, &mut used)?;
        }
        let mut argv = Vec::with_capacity(fields.len());
        for e in fields {
            if e.vanishes {
                continue;
            }
            match &e.pattern {
                Some(p) => {
                    let m = self.glob(p);
                    if m.is_empty() {
                        argv.push(e.text);
                    } else {
                        argv.extend(m);
                    }
                }
                None => argv.push(e.text),
            }
        }
        Ok(argv)
    }

    fn glob(&self, pattern: &str) -> Vec<String> {
        let cwd = env::current_dir();
        glob::expand(pattern, &cwd, &mut |dir| {
            let rd = fs::read_dir(dir).ok()?;
            Some(rd.flatten().map(|e| (e.name.clone(), e.is_dir())).collect())
        })
    }

    /// Opens a command's redirections (files are created even when a later one wins). On
    /// failure: a message, `$?` = 1, and the command does not run.
    pub fn open_redirs(&mut self, redirs: &[Redir]) -> Result<Opened, Flow> {
        let mut o = Opened::default();
        for r in redirs {
            match r.kind {
                RedirKind::ErrToOut => {
                    o.err = o.out;
                    continue;
                }
                RedirKind::OutToErr => {
                    o.out = o.err;
                    continue;
                }
                _ => {}
            }
            if r.kind == RedirKind::Here {
                let text = match r.here.as_ref().and_then(|c| c.get()) {
                    Some(w) => match expand_word(w, self) {
                        Ok(e) => e.text,
                        Err(e) => return Err(self.exp_fail(e)),
                    },
                    None => String::new(),
                };
                if text.len() > HEREDOC_MAX {
                    let m = format!("here-document longer than {} KiB", HEREDOC_MAX / 1024);
                    return Err(self.redir_fail(&o, &m));
                }
                match heredoc(text.as_bytes()) {
                    Ok(h) => o.input = Some(h),
                    Err(e) => {
                        return Err(self.redir_fail(&o, &format!("here-document: {}", msg(e))));
                    }
                }
                continue;
            }
            let e = match expand_word(&r.target, self) {
                Ok(e) => e,
                Err(e) => return Err(self.exp_fail(e)),
            };
            if r.kind == RedirKind::HereString {
                let mut text = e.text;
                text.push('\n');
                if text.len() > HEREDOC_MAX {
                    let m = format!("<<<: text longer than {} KiB", HEREDOC_MAX / 1024);
                    return Err(self.redir_fail(&o, &m));
                }
                match heredoc(text.as_bytes()) {
                    Ok(h) => o.input = Some(h),
                    Err(e) => return Err(self.redir_fail(&o, &format!("<<<: {}", msg(e)))),
                }
                continue;
            }
            let names = match &e.pattern {
                Some(p) => {
                    let m = self.glob(p);
                    if m.is_empty() { alloc::vec![e.text] } else { m }
                }
                None if e.vanishes => Vec::new(),
                None => alloc::vec![e.text],
            };
            let [name] = names.as_slice() else {
                return Err(self.redir_fail(&o, "ambiguous redirection"));
            };
            if name == DEV_NULL {
                if r.kind == RedirKind::In {
                    // A channel whose writer is gone: the end of input at once.
                    match Channel::create() {
                        Ok((_, rd)) => o.input = Some(rd.into_handle()),
                        Err(e) => {
                            return Err(self.redir_fail(&o, &format!("{}: {}", name, msg(e))));
                        }
                    }
                } else {
                    o.redirect(r.kind, None);
                }
                continue;
            }
            let mut oo = OpenOptions::new();
            match r.kind {
                RedirKind::In => oo.read(true),
                RedirKind::Append | RedirKind::ErrAppend | RedirKind::BothAppend => {
                    oo.append(true).create(true)
                }
                _ => oo.write(true).create(true).truncate(true),
            };
            let fail = |sh: &mut Shell, o: &Opened, e: Error| {
                sh.redir_fail(o, &format!("{}: {}", name, msg(e)))
            };
            let f = match oo.open(name) {
                Ok(f) => f,
                Err(e) => return Err(fail(self, &o, e)),
            };
            if r.kind == RedirKind::In && f.metadata().is_ok_and(|m| m.is_dir()) {
                return Err(fail(self, &o, Error::IS_DIR));
            }
            let h = match f.as_handle().duplicate(rights::SAME) {
                Ok(h) => h,
                Err(e) => return Err(fail(self, &o, e)),
            };
            if r.kind == RedirKind::In {
                o.input = Some(h);
            } else {
                o.redirect(r.kind, Some(h));
            }
        }
        Ok(o)
    }

    /// A redirection could not be made: `$?` = 1, the command does not run, and the message
    /// goes where the redirections before it sent the error stream (`2>/dev/null >/bad` says
    /// nothing, `>/bad 2>/dev/null` does: as bash, which applies them one by one).
    fn redir_fail(&mut self, o: &Opened, m: &str) -> Flow {
        self.status = 1;
        let joined = self.err.is_none();
        match o.err {
            To::File(k) => {
                if let Some(Some(h)) = o.files.get(k)
                    && let Ok(d) = h.duplicate(rights::SAME)
                    && let Ok(mut s) = Stream::new(d)
                {
                    let _ = s.write(format!("{}{}\n", self.msg_prefix(), m).as_bytes());
                }
            }
            To::Out if !joined => {
                let p = self.msg_prefix();
                out!(self, "{}{}\n", p, m);
            }
            _ => {
                self.err_prefix(true);
                eout!(self, "{}\n", m);
            }
        }
        Flow::Next
    }

    /// [`Shell::err_prefix`] as text.
    fn msg_prefix(&self) -> String {
        match &self.name {
            Some(n) => format!("{}: line {}: ", n, self.line),
            None => String::from("sh: "),
        }
    }

    /// Redirections for what runs in the shell: the outputs moved (each [`Out`] is one
    /// object: the one a stream no longer uses is set aside, a new file gets one), an input
    /// pushed. Nothing is touched when they leave both streams where they were.
    pub fn apply(&mut self, o: Opened) -> Applied {
        let mut a = Applied {
            went: None,
            kept: (None, None),
            redirected: self.redirected,
            input: false,
        };
        // With one Out for both, "the error stream" is the output.
        let joined = self.err.is_none();
        let norm = |t: To| if joined && t == To::Err { To::Out } else { t };
        let (t1, t2) = (norm(o.out), norm(o.err));
        if t1 != To::Out || t2 != norm(To::Err) {
            self.flush_out();
            let mut old1 = Some(core::mem::replace(&mut self.out, Out::null()));
            let mut old2 = self.err.take();
            let mut files = o.files;
            let mut take = |t: To| {
                match t {
                    To::Out => old1.take(),
                    To::Err => old2.take(),
                    To::File(k) => files.get_mut(k).map(|f| match f.take().map(Stream::new) {
                        Some(Ok(s)) => Out::stream(s),
                        _ => Out::null(),
                    }),
                }
                .unwrap_or_else(Out::null)
            };
            self.out = take(t1);
            self.err = (t2 != t1).then(|| take(t2));
            let went = |me: To| {
                if t1 == me {
                    Went::Out
                } else if t2 == me {
                    Went::Err
                } else {
                    Went::Kept
                }
            };
            a.went = Some((went(To::Out), went(To::Err)));
            a.kept = (old1, old2);
            self.redirected |= t1 != To::Out;
        }
        if let Some(h) = o.input
            && let Ok(s) = Stream::new(h)
        {
            self.inputs.push(In::new(s));
            a.input = true;
        }
        a
    }

    pub fn unapply(&mut self, a: Applied) {
        if let Some((w1, w2)) = a.went {
            self.flush_out();
            let mut cur = (
                Some(core::mem::replace(&mut self.out, Out::null())),
                self.err.take(),
            );
            let (mut k1, mut k2) = a.kept;
            let mut back = |w: Went, kept: &mut Option<Out>| match w {
                Went::Out => cur.0.take(),
                Went::Err => cur.1.take(),
                Went::Kept => kept.take(),
            };
            let o1 = back(w1, &mut k1).unwrap_or_else(Out::null);
            self.err = back(w2, &mut k2);
            self.redirected = a.redirected;
            self.restore_out(o1);
        }
        if a.input {
            self.inputs.pop();
        }
    }

    /// A duplicate of the output (`err`: of the error stream) for a program started now.
    fn child_stream(&mut self, err: bool) -> Result<Handle, Error> {
        let o = match &self.err {
            Some(e) if err => e,
            _ => &self.out,
        };
        let cap = match &o.t {
            Target::Stream(s) => return s.handle().duplicate(rights::SAME),
            Target::Null => None,
            Target::Capture(i) => Some(*i),
        };
        match cap {
            None => self.null_output(),
            Some(i) => self
                .sinks
                .get_mut(i)
                .ok_or(Error::INVALID)?
                .writer()?
                .duplicate(rights::SAME),
        }
    }

    /// A process stage's stream `t` (each target is made at most once).
    fn stage_stream(
        &mut self,
        t: Tgt,
        pout: &mut Option<Handle>,
        files: &mut [Option<Handle>],
    ) -> Result<Handle, Error> {
        match t {
            Tgt::Pipe => pout.take().ok_or(Error::INVALID),
            Tgt::Out => self.child_stream(false),
            Tgt::Err => self.child_stream(true),
            Tgt::File(k) => match files.get_mut(k).and_then(Option::take) {
                Some(h) => Ok(h),
                None => self.null_output(),
            },
        }
    }

    /// A writer for a program's `> /dev/null`: a channel the shell drains while it waits
    /// (until the job that started it is over; a background job's reader is closed at once,
    /// so its writes fail).
    fn null_output(&mut self) -> Result<Handle, Error> {
        self.sinks.push(Sink::null());
        let s = self.sinks.last_mut().ok_or(Error::INVALID)?;
        s.writer()?.duplicate(rights::SAME)
    }

    /// Starts the stages connected by channels (`None` entries run in the shell: the
    /// caller's). Fills the children (`None`: could not start, a message was printed
    /// and its status is in the codes) and the exit codes known so far. Returns the input
    /// and output of the stage the caller runs.
    fn start_stages(
        &mut self,
        procs: Vec<Option<Proc>>,
        background: bool,
        kids: &mut Vec<Option<Child>>,
        codes: &mut Vec<Option<i64>>,
    ) -> Opened {
        self.flush_out();
        let n = procs.len();
        let size = (!background && self.term.ctl.is_some()).then_some(self.term.size);
        let mut pipes: Vec<(Option<Handle>, Option<Handle>)> = (1..n)
            .map(|_| match Channel::create() {
                Ok((w, r)) => (Some(w.into_handle()), Some(r.into_handle())),
                Err(_) => (None, None),
            })
            .collect();
        let mut ends = Opened::default();
        for (i, st) in procs.into_iter().enumerate() {
            let pin = if i > 0 { pipes[i - 1].1.take() } else { None };
            let mut pout = if i + 1 < n { pipes[i].0.take() } else { None };
            let Some(st) = st else {
                ends = Opened {
                    input: pin,
                    out: if pout.is_some() { To::File(0) } else { To::Out },
                    files: pout.into_iter().map(Some).collect(),
                    err: To::Err,
                };
                kids.push(None);
                codes.push(None);
                continue;
            };
            let input = match st.redir.input.or(pin) {
                Some(h) => Ok(h),
                None if i == 0 => self.child_input(background),
                None => Err(Error::INVALID),
            };
            // The output and the error stream; one handle when they are the same (then the
            // child gets no error stream: its messages go with its output, in order).
            let joined = self.err.is_none();
            let tgt = |t: To| match t {
                To::Out if i + 1 < n => Tgt::Pipe,
                To::Out => Tgt::Out,
                To::Err if joined => Tgt::Out,
                To::Err => Tgt::Err,
                To::File(k) => Tgt::File(k),
            };
            let (t1, t2) = (tgt(st.redir.out), tgt(st.redir.err));
            let mut files = st.redir.files;
            let output = self.stage_stream(t1, &mut pout, &mut files);
            let errout = (t1 != t2)
                .then(|| self.stage_stream(t2, &mut pout, &mut files))
                .transpose();
            let (Ok(input), Ok(output), Ok(errout)) = (input, output, errout) else {
                kids.push(None);
                codes.push(Some(126));
                continue;
            };
            if st.argv.is_empty() {
                // Assignments / redirections alone in a pipeline: nothing to run.
                kids.push(None);
                codes.push(Some(0));
                continue;
            }
            let name = &st.argv[0];
            let job = Launch {
                args: if st.builtin {
                    &st.argv[..]
                } else {
                    &st.argv[1..]
                },
                assigns: &st.assigns,
                input: &input,
                output: &output,
                err: errout.as_ref(),
                size,
            };
            let r = if st.builtin {
                job.start("/bin/sh", &["--builtin"]).map_err(Fail::Spawn)
            } else if name.contains('/') {
                job.launch(&env::absolute(name), name)
            } else {
                let path = format!("/bin/{name}");
                job.launch(&path, &path)
            };
            match r {
                Ok(c) => {
                    kids.push(Some(c));
                    codes.push(None);
                }
                Err(f) => {
                    let mut m = match &self.name {
                        Some(n) => format!("{}: line {}: ", n, self.line),
                        None => String::new(),
                    };
                    let code = match f {
                        Fail::Spawn(Error::NOT_FOUND) => {
                            m += &format!("{name}: command not found\n");
                            127
                        }
                        Fail::Spawn(Error::TOO_BIG) => {
                            m += &format!(
                                "{}: argument list too long (arguments and exported variables: at most {} bytes)\n",
                                name,
                                vibe_rt::process::ARGS_ROOM
                            );
                            126
                        }
                        Fail::Spawn(e) => {
                            m += &format!("{}: {}\n", name, msg(e));
                            126
                        }
                        Fail::Interpreter(i, e) => {
                            m += &format!("{}: bad interpreter {}: {}\n", name, i, msg(e));
                            126
                        }
                        Fail::BadLine => {
                            m += &format!("{name}: bad #! line\n");
                            126
                        }
                    };
                    // Where the command's own messages would have gone (`2>/dev/null` hides
                    // "not found", as in bash).
                    match t2 {
                        Tgt::Err | Tgt::Out if joined || t2 == Tgt::Err => self.emsg(m.as_bytes()),
                        Tgt::Out => self.out.push(m.as_bytes()),
                        _ => {
                            if let Ok(h) =
                                errout.as_ref().unwrap_or(&output).duplicate(rights::SAME)
                                && let Ok(mut s) = Stream::new(h)
                            {
                                let _ = s.write(m.as_bytes());
                            }
                        }
                    }
                    kids.push(None);
                    codes.push(Some(code));
                }
            }
        }
        self.flush_out();
        ends
    }
}

/// A channel holding `text`, then closed: a here-document's input.
fn heredoc(text: &[u8]) -> Result<Handle, Error> {
    let (w, r) = Channel::create()?;
    for chunk in text.chunks(vibe_rt::abi::limits::MSG_BYTES_MAX) {
        sys::channel_write(w.as_handle().raw(), chunk, &[])?;
    }
    Ok(r.into_handle())
}

/// Why a command did not start.
enum Fail {
    Spawn(Error),
    /// The `#!` interpreter could not be started.
    Interpreter(String, Error),
    /// The `#!` line is unusable.
    BadLine,
}

/// One program to start: what it gets besides its path.
struct Launch<'a> {
    args: &'a [String],
    assigns: &'a [(String, String)],
    input: &'a Handle,
    output: &'a Handle,
    /// The error stream, when it is not the output.
    err: Option<&'a Handle>,
    /// In a terminal: a control channel, starting with this size.
    size: Option<WinSize>,
}

impl Launch<'_> {
    /// Spawns `prog pre... args...`. The child gets duplicates of the streams: the kernel
    /// takes a spawn's handles even when it refuses the file, and a script is started again.
    fn start(&self, prog: &str, pre: &[&str]) -> Result<Child, Error> {
        let mut cmd = Spawn::new(prog)
            .args(pre.iter().copied())
            .args(self.args.iter().map(String::as_str));
        for (k, v) in self.assigns {
            cmd = cmd.env(k, v);
        }
        cmd = cmd
            .handle(self.input.duplicate(rights::SAME)?)
            .handle(self.output.duplicate(rights::SAME)?);
        let mut ctl = None;
        if let Some(ws) = self.size
            && let Ok((c, h)) = Control::pair()
        {
            let _ = c.send(Notice::WinSize(ws));
            cmd = cmd.handle(h);
            ctl = Some(c);
        }
        if let Some(e) = self.err {
            cmd = cmd.stderr(e.duplicate(rights::SAME)?);
        }
        cmd.spawn().map(|p| Child::new(p, ctl))
    }

    /// Starts the program at `path`; a file the kernel refuses as not a program is run as
    /// a script when it is one (see [`sh::script`]). Only that failure costs a read. The
    /// interpreter gets the script as it was named (`as_named`, its `$0`): a relative path
    /// resolves the same in it, as it inherits the working directory.
    fn launch(&self, path: &str, as_named: &str) -> Result<Child, Fail> {
        match self.start(path, &[]) {
            Err(Error::BAD_ELF) => {}
            r => return r.map_err(Fail::Spawn),
        }
        let mut head = [0u8; script::PROBE];
        let n = match fs::File::open(path).and_then(|f| f.read_at(&mut head, 0)) {
            Ok(n) => n,
            Err(Error::IS_DIR) => return Err(Fail::Spawn(Error::IS_DIR)),
            Err(_) => return Err(Fail::Spawn(Error::BAD_ELF)),
        };
        match script::classify(&head[..n]) {
            Script::Interpreter(i, arg) => {
                let r = match arg {
                    Some(a) => self.start(i, &[a, as_named]),
                    None => self.start(i, &[as_named]),
                };
                r.map_err(|e| Fail::Interpreter(String::from(i), e))
            }
            Script::Shell => self.start("/bin/sh", &[as_named]).map_err(Fail::Spawn),
            Script::BadLine => Err(Fail::BadLine),
            Script::Binary => Err(Fail::Spawn(Error::BAD_ELF)),
        }
    }
}
