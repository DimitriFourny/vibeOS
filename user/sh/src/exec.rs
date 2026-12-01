//! Running parsed command lines: lists and `&&`/`||`, pipelines, redirections, expansion,
//! background jobs, exit statuses.
//!
//! A command alone runs in the shell if it is a builtin (its output redirected by swapping
//! the shell's output stream), otherwise as a process. A pipeline runs every command as a
//! process, connected by channels (builtins as `sh --builtin ...`), and the shell waits for
//! all of them; the kernel's bounded channel queues give back-pressure, and a reader that
//! exits closes its end, so a writer gets `PEER_CLOSED` instead of blocking forever.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use sh::glob;
use sh::script::{self, Script};
use sh::syntax::{self, AndOr, Connector, Pipeline, RedirKind};
use vibe_rt::abi::{EXIT_KILLED, rights};
use vibe_rt::channel::Channel;
use vibe_rt::fs::{self, OpenOptions};
use vibe_rt::io::Stream;
use vibe_rt::process::Command;
use vibe_rt::session::Child;
use vibe_rt::tty::{Control, Notice, WinSize};
use vibe_rt::{AsHandle, Error, Handle, env};

use crate::builtins::is_builtin;
use crate::files::msg;
use crate::out::Out;
use crate::shell::{Job, Mode, Shell};

/// What to do after a command.
pub enum Flow {
    Next,
    /// `exit`: leave the shell with this status.
    Exit(i32),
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

/// One command of a pipeline, expanded and with its redirections opened.
struct Stage {
    argv: Vec<String>,
    /// `NAME=value` for this command only.
    assigns: Vec<(String, String)>,
    input: Option<Handle>,
    output: Option<Handle>,
    /// Run in the shell process / as `sh --builtin`.
    builtin: bool,
}

impl Shell {
    /// Parses and runs `text` (a line, a `-c` argument or a script).
    pub fn run_text(&mut self, text: &str) -> Flow {
        self.interrupted = false;
        let list = match syntax::parse(text) {
            Ok(l) => l,
            Err(e) => {
                out!(self, "sh: {}\n", e);
                self.status = 2;
                let _ = self.out.flush();
                return match self.mode {
                    Mode::Interactive => Flow::Next,
                    _ => Flow::Exit(2),
                };
            }
        };
        let mut flow = Flow::Next;
        for a in &list {
            if self.interrupted {
                break;
            }
            if let Flow::Exit(c) = self.and_or(a) {
                flow = Flow::Exit(c);
                break;
            }
        }
        let _ = self.out.flush();
        flow
    }

    fn and_or(&mut self, a: &AndOr) -> Flow {
        if a.background {
            if !a.rest.is_empty() {
                out!(self, "sh: & runs one pipeline (no && or || before it)\n");
                self.status = 2;
                return Flow::Next;
            }
            self.background(&a.first);
            return Flow::Next;
        }
        if let Some(c) = self.pipeline(&a.first) {
            return Flow::Exit(c);
        }
        for (conn, p) in &a.rest {
            if self.interrupted {
                break;
            }
            let run = match conn {
                Connector::And => self.status == 0,
                Connector::Or => self.status != 0,
            };
            if run && let Some(c) = self.pipeline(p) {
                return Flow::Exit(c);
            }
        }
        Flow::Next
    }

    /// Runs a pipeline in the foreground; sets `$?`. `Some(code)`: `exit` was run.
    fn pipeline(&mut self, p: &Pipeline) -> Option<i32> {
        let Some(stages) = self.stages(p) else {
            self.status = 1;
            return None;
        };
        if let [st] = stages.as_slice()
            && (st.argv.is_empty() || st.builtin)
        {
            let st = stages.into_iter().next()?;
            return self.in_shell(st);
        }
        let n = stages.len();
        let (kids, mut codes) = self.spawn(stages, false);
        let pids: Vec<u64> = kids
            .iter()
            .map(|k| k.as_ref().map_or(0, |k| k.process().pid()))
            .collect();
        let mut kids = kids;
        self.wait_children(&mut kids, &mut codes);
        let last = codes[n - 1];
        self.status = match last {
            Some(c) if c == EXIT_KILLED && self.interrupted => 130,
            Some(c) => status_of(c),
            None => 127,
        };
        if self.mode == Mode::Interactive
            && !self.interrupted
            && let Some(c) = last
            && c != 0
            && kids[n - 1].is_some()
        {
            out!(self, "[{}] exited with {}\n", pids[n - 1], c);
        }
        let _ = self.out.flush();
        None
    }

    /// Runs a single builtin, or applies assignments and redirections alone.
    fn in_shell(&mut self, st: Stage) -> Option<i32> {
        if st.argv.is_empty() {
            for (k, v) in &st.assigns {
                self.assign(k, v);
            }
            // Redirections alone: the files were created / opened, nothing else.
            self.status = 0;
            return None;
        }
        let _ = self.out.flush();
        self.failed = false;
        let saved = match st.output.map(Stream::new) {
            Some(Ok(s)) => {
                self.redirected = true;
                Some(core::mem::replace(&mut self.out, Out::new(s)))
            }
            _ => None,
        };
        self.builtin_in = st.input.and_then(|h| Stream::new(h).ok());
        let argv: Vec<&str> = st.argv.iter().map(String::as_str).collect();
        let exit = self.builtin(&argv);
        let _ = self.out.flush();
        if let Some(o) = saved {
            self.out = o;
        }
        self.redirected = false;
        self.builtin_in = None;
        self.status = self.failed as i32;
        exit
    }

    /// `pipeline &`: started with an empty input (unless redirected), not waited for.
    fn background(&mut self, p: &Pipeline) {
        let Some(stages) = self.stages(p) else {
            self.status = 1;
            return;
        };
        let name = stages
            .iter()
            .find(|s| !s.argv.is_empty())
            .map(|s| s.argv[0].clone())
            .unwrap_or_default();
        let (kids, _) = self.spawn(stages, true);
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
            out!(self, "[{}] {}\n", pid, name);
        }
        self.jobs.push(Job { pid, name, procs });
    }

    /// Expands every command of `p` and opens its redirections; `None` (after a message)
    /// if one cannot be opened or a pattern is ambiguous.
    fn stages(&mut self, p: &Pipeline) -> Option<Vec<Stage>> {
        let mut out = Vec::with_capacity(p.commands.len());
        for c in &p.commands {
            let mut argv = self.expand(&c.words);
            let mut run = false;
            if argv.first().is_some_and(|w| w == "run") {
                argv.remove(0);
                run = true;
                if argv.is_empty() {
                    out!(self, "usage: run <prog> [args] [&]\n");
                    return None;
                }
            }
            let mut assigns = Vec::new();
            for (k, w) in &c.assigns {
                let v = w
                    .expand(&mut |n| self.lookup(n), self.status, &self.params)
                    .text;
                assigns.push((k.clone(), v));
            }
            let (mut input, mut output) = (None, None);
            for r in &c.redirs {
                let e = r
                    .target
                    .expand(&mut |n| self.lookup(n), self.status, &self.params);
                let names = match &e.pattern {
                    Some(p) => {
                        let m = self.glob(p);
                        if m.is_empty() { alloc::vec![e.text] } else { m }
                    }
                    None if e.vanishes => Vec::new(),
                    None => alloc::vec![e.text],
                };
                let [name] = names.as_slice() else {
                    out!(self, "sh: ambiguous redirection\n");
                    return None;
                };
                let mut o = OpenOptions::new();
                match r.kind {
                    RedirKind::Out => o.write(true).create(true).truncate(true),
                    RedirKind::Append => o.append(true).create(true),
                    RedirKind::In => o.read(true),
                };
                let f = match o.open(name) {
                    Ok(f) => f,
                    Err(e) => {
                        out!(self, "sh: {}: {}\n", name, msg(e));
                        return None;
                    }
                };
                if r.kind == RedirKind::In && f.metadata().is_ok_and(|m| m.is_dir()) {
                    out!(self, "sh: {}: is a directory\n", name);
                    return None;
                }
                let h = match f.as_handle().duplicate(rights::SAME) {
                    Ok(h) => h,
                    Err(e) => {
                        out!(self, "sh: {}: {}\n", name, msg(e));
                        return None;
                    }
                };
                if r.kind == RedirKind::In {
                    input = Some(h);
                } else {
                    output = Some(h);
                }
            }
            let builtin = !run && argv.first().is_some_and(|w| is_builtin(w));
            out.push(Stage {
                argv,
                assigns,
                input,
                output,
                builtin,
            });
        }
        Some(out)
    }

    /// Variables, `$?`, positional parameters and filename patterns.
    pub fn expand(&mut self, words: &[syntax::Word]) -> Vec<String> {
        let mut argv = Vec::with_capacity(words.len());
        let mut fields = Vec::new();
        for w in words {
            w.fields(
                &mut |n| self.lookup(n),
                self.status,
                &self.params,
                &mut fields,
            );
        }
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
        argv
    }

    fn glob(&self, pattern: &str) -> Vec<String> {
        let cwd = env::current_dir();
        glob::expand(pattern, &cwd, &mut |dir| {
            let rd = fs::read_dir(dir).ok()?;
            Some(rd.flatten().map(|e| (e.name.clone(), e.is_dir())).collect())
        })
    }

    /// The first command of a job with no `<` reads the shell's own input (the terminal's
    /// queue, or a script's input) when it runs in the foreground in a terminal or a script;
    /// otherwise it gets an empty input.
    fn shares_input(&self, background: bool) -> bool {
        !background
            && match self.mode {
                Mode::Interactive => self.term.ctl.is_some(),
                Mode::Script | Mode::Stage => true,
            }
    }

    /// Starts the stages connected by channels. Returns the children (`None`: could not
    /// start, a message was printed and its status is in the codes) and the exit codes
    /// known so far.
    fn spawn(
        &mut self,
        stages: Vec<Stage>,
        background: bool,
    ) -> (Vec<Option<Child>>, Vec<Option<i64>>) {
        let _ = self.out.flush();
        let n = stages.len();
        let mut kids = Vec::with_capacity(n);
        let mut codes = Vec::with_capacity(n);
        let mut next_in: Option<Handle> = None;
        let size = (!background && self.term.ctl.is_some()).then_some(self.term.size);
        for (i, st) in stages.into_iter().enumerate() {
            let pipe_in = next_in.take();
            // `Ok(None)`: the shell's own input.
            let input = match (st.input, pipe_in) {
                (Some(h), _) | (None, Some(h)) => Ok(Some(h)),
                (None, None) if i == 0 && self.shares_input(background) => Ok(None),
                // End of input at once.
                (None, None) if i == 0 => Channel::create().map(|(a, _)| Some(a.into_handle())),
                (None, None) => Err(Error::INVALID),
            };
            let mut output = st.output;
            if i + 1 < n {
                match Channel::create() {
                    Ok((w, r)) => {
                        next_in = Some(r.into_handle());
                        if output.is_none() {
                            output = Some(w.into_handle());
                        }
                    }
                    Err(e) => out!(self, "sh: {}\n", msg(e)),
                }
            }
            let name = st.argv.first().cloned().unwrap_or_default();
            let Ok(input) = input else {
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
            let job = Launch {
                args: if st.builtin {
                    &st.argv[..]
                } else {
                    &st.argv[1..]
                },
                assigns: &st.assigns,
                input: input.as_ref().unwrap_or(self.input.handle()),
                output: output.as_ref().unwrap_or(self.out.stream().handle()),
                size,
            };
            let r = if st.builtin {
                job.start("/bin/sh", &["--builtin"]).map_err(Fail::Spawn)
            } else if name.contains('/') {
                job.launch(&env::absolute(&name), &name)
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
                    let code = match f {
                        Fail::Spawn(Error::NOT_FOUND) => {
                            out!(self, "{}: command not found\n", name);
                            127
                        }
                        Fail::Spawn(e) => {
                            out!(self, "{}: {}\n", name, msg(e));
                            126
                        }
                        Fail::Interpreter(i, e) => {
                            out!(self, "{}: bad interpreter {}: {}\n", name, i, msg(e));
                            126
                        }
                        Fail::BadLine => {
                            out!(self, "{}: bad #! line\n", name);
                            126
                        }
                    };
                    kids.push(None);
                    codes.push(Some(code));
                }
            }
        }
        let _ = self.out.flush();
        (kids, codes)
    }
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
    /// In a terminal: a control channel, starting with this size.
    size: Option<WinSize>,
}

impl Launch<'_> {
    /// Spawns `prog pre... args...`. The child gets duplicates of the streams: the kernel
    /// takes a spawn's handles even when it refuses the file, and a script is started again.
    fn start(&self, prog: &str, pre: &[&str]) -> Result<Child, Error> {
        let mut cmd = Command::new(prog)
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
