//! Compound commands (`{ }`, `if`, `while`/`until`, `for`, `case`), functions, `.` files and
//! command substitution, all run inside the shell process.
//!
//! **Substitutions** run in the shell too (no process for `$(...)` of builtins and
//! functions): the shell's state is saved and put back afterwards, so what the substitution
//! changes (variables, functions, positional parameters, options, the working directory)
//! stays inside it, as in a POSIX subshell. The variable and function tables are shared
//! copy-on-write: saving them costs nothing. Output goes to a sink bounded by [`SUBST_MAX`];
//! programs started inside write to a channel the shell drains while it waits.

use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

use sh::expand::{Env, ExpError, expand_pattern, expand_word};
use sh::glob;
use sh::syntax::{self, Compound, Function, Kind, List, Redir};
use vibe_rt::env;

use crate::exec::Flow;
use crate::out::{Out, Sink};
use crate::shell::{Funcs, Shell, read_script};
use crate::vars::{Table, Var};

/// Most output a command substitution keeps.
pub const SUBST_MAX: usize = 1 << 20;

/// What a substitution saves.
struct Scope {
    vars: Table,
    funcs: Funcs,
    params: Vec<String>,
    errexit: bool,
    xtrace: bool,
    loops: u32,
    frames: (usize, usize),
    status: i32,
    line: u32,
}

impl Shell {
    pub fn compound_command(&mut self, k: &Compound, redirs: &[Redir]) -> Flow {
        if let Kind::Function(f) = &k.kind {
            Rc::make_mut(&mut self.funcs).insert(f.name.clone(), f.clone());
            self.status = 0;
            return Flow::Next;
        }
        let opened = match self.open_redirs(redirs) {
            Ok(o) => o,
            Err(f) => return f,
        };
        let a = self.apply(opened);
        let f = self.compound(&k.kind);
        self.unapply(a);
        f
    }

    fn compound(&mut self, k: &Kind) -> Flow {
        match k {
            Kind::Group(l) => self.list(l),
            Kind::If { arms, otherwise } => {
                for (cond, body) in arms {
                    self.quiet += 1;
                    let f = self.list(cond);
                    self.quiet -= 1;
                    if f != Flow::Next {
                        return f;
                    }
                    if self.status == 0 {
                        return self.list(body);
                    }
                }
                match otherwise {
                    Some(b) => self.list(b),
                    None => {
                        self.status = 0;
                        Flow::Next
                    }
                }
            }
            Kind::Loop { cond, body, until } => {
                self.loops += 1;
                let f = self.while_loop(cond, body, *until);
                self.loops -= 1;
                f
            }
            Kind::For { name, words, body } => {
                let items = match words {
                    Some(ws) => match self.expand_args(ws) {
                        Ok(a) => a,
                        Err(e) => return self.exp_fail(e),
                    },
                    None => self.params.get(1..).unwrap_or_default().to_vec(),
                };
                self.loops += 1;
                let f = self.for_loop(name, items, body);
                self.loops -= 1;
                f
            }
            Kind::Case { word, arms } => {
                let w = match expand_word(word, self) {
                    Ok(e) => e.text,
                    Err(e) => return self.exp_fail(e),
                };
                for arm in arms {
                    for p in &arm.patterns {
                        let pat = match expand_pattern(p, self) {
                            Ok(p) => p,
                            Err(e) => return self.exp_fail(e),
                        };
                        if glob::matches_name(&pat, &w) {
                            return self.list(&arm.body);
                        }
                    }
                }
                self.status = 0;
                Flow::Next
            }
            // Handled by the caller.
            Kind::Function(_) => Flow::Next,
        }
    }

    /// One loop turn's flow: `Some(flow)` leaves the loop with it.
    fn turn(f: Flow) -> Option<Flow> {
        match f {
            Flow::Next | Flow::Continue(1) => None,
            Flow::Break(1) => Some(Flow::Next),
            Flow::Break(n) => Some(Flow::Break(n - 1)),
            Flow::Continue(n) => Some(Flow::Continue(n - 1)),
            f => Some(f),
        }
    }

    fn while_loop(&mut self, cond: &List, body: &List, until: bool) -> Flow {
        let mut last = 0;
        loop {
            if self.poll() {
                return self.stop();
            }
            self.quiet += 1;
            let f = self.list(cond);
            self.quiet -= 1;
            if let Some(f) = Self::turn(f) {
                return f;
            }
            if (self.status == 0) == until {
                break;
            }
            let f = self.list(body);
            last = self.status;
            if let Some(f) = Self::turn(f) {
                return f;
            }
        }
        self.status = last;
        Flow::Next
    }

    fn for_loop(&mut self, name: &str, items: Vec<String>, body: &List) -> Flow {
        self.status = 0;
        for it in items {
            if self.poll() {
                return self.stop();
            }
            if self.vars.set(name, &it).is_err() {
                self.err_prefix(true);
                out!(self, "{}: invalid value\n", name);
                self.status = 1;
                return Flow::Abort;
            }
            if let Some(f) = Self::turn(self.list(body)) {
                return f;
            }
        }
        Flow::Next
    }

    /// Prints the nesting error and gives the flow (everything stops).
    fn too_deep(&mut self, what: &str) -> Flow {
        self.err_prefix(true);
        out!(
            self,
            "{}: nested too deeply (functions, substitutions and . files: at most {} levels)\n",
            what,
            crate::shell::NEST_MAX
        );
        self.status = 1;
        Flow::Abort
    }

    /// Calls function `f`: `$1`... are its arguments for the call, `NAME=value` prefixes
    /// and `local` variables last as long as it.
    pub fn call(
        &mut self,
        f: Rc<Function>,
        argv: Vec<String>,
        assigns: Vec<(String, String)>,
        redirs: &[Redir],
    ) -> Flow {
        if !self.may_nest() {
            return self.too_deep(&f.name);
        }
        let opened = match self.open_redirs(redirs) {
            Ok(o) => o,
            Err(fl) => return fl,
        };
        let mut frame = Vec::with_capacity(assigns.len());
        for (k, v) in assigns {
            let old = self.vars.var(&k).cloned();
            self.vars.put(
                &k,
                Some(Var {
                    value: v,
                    exported: true,
                }),
            );
            frame.push((k, old));
        }
        self.frames.push(frame);
        let mut params = Vec::with_capacity(argv.len());
        params.push(self.params[0].clone());
        params.extend(argv.into_iter().skip(1));
        let saved_params = core::mem::replace(&mut self.params, params);
        let saved_loops = core::mem::replace(&mut self.loops, 0);
        self.depth += 1;
        self.returnable += 1;
        let a = self.apply(opened);
        let flow = self.command(&f.body);
        self.unapply(a);
        self.returnable -= 1;
        self.depth -= 1;
        self.loops = saved_loops;
        self.params = saved_params;
        if let Some(frame) = self.frames.pop() {
            for (k, v) in frame.into_iter().rev() {
                self.vars.put(&k, v);
            }
        }
        match flow {
            Flow::Return | Flow::Break(_) | Flow::Continue(_) => Flow::Next,
            f => f,
        }
    }

    /// `local NAME[=value]...`: until the function returns. Without a value the variable is
    /// unset in the function.
    pub fn local(&mut self, args: &[&str]) {
        let Some(top) = self.frames.len().checked_sub(1) else {
            return err!(self, "local: only in a function\n");
        };
        for a in args {
            let (n, v) = match a.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (*a, None),
            };
            if !syntax::valid_name(n) {
                err!(self, "local: {}: not a valid name\n", n);
                continue;
            }
            if !self.frames[top].iter().any(|(k, _)| k == n) {
                let old = self.vars.var(n).cloned();
                self.frames[top].push((String::from(n), old));
            }
            match v {
                Some(v) => {
                    if self.vars.set(n, v).is_err() {
                        err!(self, "local: {}: invalid value\n", n);
                    }
                }
                None => self.vars.unset(n),
            }
        }
    }

    /// `. FILE [args]`, `source FILE [args]`: runs a script file in this shell.
    pub fn source(&mut self, args: &[&str]) -> Flow {
        let Some(path) = args.first() else {
            err!(self, "usage: . <file> [args]\n");
            return Flow::Next;
        };
        if !self.may_nest() {
            return self.too_deep(path);
        }
        let text = match read_script(&env::absolute(path)) {
            Ok(t) => t,
            Err(m) => {
                err!(self, ".: {}: {}\n", path, m);
                return Flow::Next;
            }
        };
        let list = match syntax::parse_script(&text) {
            Ok(l) => l,
            Err(e) => {
                let saved = self.name.replace(String::from(*path));
                self.syntax_error(&e);
                self.name = saved;
                return Flow::Abort;
            }
        };
        let saved_name = self.name.replace(String::from(*path));
        let saved_line = self.line;
        let saved_params = (args.len() > 1).then(|| {
            let mut p = alloc::vec![self.params[0].clone()];
            p.extend(args[1..].iter().map(|a| String::from(*a)));
            core::mem::replace(&mut self.params, p)
        });
        self.depth += 1;
        self.returnable += 1;
        let f = self.list(&list);
        self.returnable -= 1;
        self.depth -= 1;
        if let Some(p) = saved_params {
            self.params = p;
        }
        self.name = saved_name;
        self.line = saved_line;
        match f {
            Flow::Return => Flow::Next,
            f => f,
        }
    }

    fn save_scope(&mut self) -> Scope {
        self.cwd_saves.push(None);
        Scope {
            vars: self.vars.save(),
            funcs: self.funcs.clone(),
            params: self.params.clone(),
            errexit: self.errexit,
            xtrace: self.xtrace,
            loops: core::mem::replace(&mut self.loops, 0),
            frames: (
                self.frames.len(),
                self.frames.last().map_or(0, Vec::len),
            ),
            status: self.status,
            line: self.line,
        }
    }

    fn restore_scope(&mut self, s: Scope) {
        if let Some(Some(cwd)) = self.cwd_saves.pop() {
            let _ = env::set_current_dir(&cwd);
        }
        self.vars.restore(s.vars);
        self.funcs = s.funcs;
        self.params = s.params;
        self.errexit = s.errexit;
        self.xtrace = s.xtrace;
        self.loops = s.loops;
        self.frames.truncate(s.frames.0);
        if let Some(top) = self.frames.last_mut() {
            top.truncate(s.frames.1);
        }
        self.status = s.status;
        self.line = s.line;
    }

    /// `cd` is about to change the working directory: a substitution puts it back.
    pub fn note_cd(&mut self) {
        if let Some(slot @ None) = self.cwd_saves.last_mut() {
            *slot = Some(env::current_dir());
        }
    }

    /// Runs `$(body)` in the shell; its output.
    pub fn substitute(&mut self, body: &List) -> Result<String, ExpError> {
        if !self.may_nest() {
            self.too_deep("$(...)");
            return Err(ExpError::Abort);
        }
        self.flush_out();
        self.sinks.push(Sink::new(SUBST_MAX));
        let out = core::mem::replace(&mut self.out, Out::capture(self.sinks.len() - 1));
        let redirected = core::mem::replace(&mut self.redirected, true);
        let scope = self.save_scope();
        self.depth += 1;
        let flow = self.list(body);
        self.depth -= 1;
        self.flush_out();
        let mut sink = self.sinks.pop().unwrap_or_else(|| Sink::new(0));
        sink.drain();
        self.out = out;
        self.redirected = redirected;
        let st = match flow {
            Flow::Exit(c) => c,
            _ => self.status,
        };
        self.restore_scope(scope);
        if self.interrupted {
            self.status = 130;
            return Err(ExpError::Abort);
        }
        if flow == Flow::Abort {
            return Err(ExpError::Abort);
        }
        self.subst_status = Some(st);
        if sink.over {
            return Err(ExpError::Msg(format!(
                "$(...): output longer than {} KiB",
                SUBST_MAX / 1024
            )));
        }
        let mut data = sink.data;
        // A shell string holds no NUL.
        data.retain(|&b| b != 0);
        Ok(String::from_utf8(data)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
    }
}

impl Env for Shell {
    fn var(&mut self, name: &str) -> Option<&str> {
        self.vars.get(name)
    }

    fn set_var(&mut self, name: &str, value: &str) -> Result<(), ExpError> {
        self.vars
            .set(name, value)
            .map_err(|_| ExpError::Msg(format!("{name}: invalid value")))
    }

    fn status(&self) -> i32 {
        self.status
    }

    fn params(&self) -> &[String] {
        &self.params
    }

    fn pid(&self) -> u64 {
        vibe_rt::start::pid()
    }

    fn last_job(&self) -> Option<u64> {
        self.last_job
    }

    fn subst(&mut self, body: &List) -> Result<String, ExpError> {
        self.substitute(body)
    }
}
