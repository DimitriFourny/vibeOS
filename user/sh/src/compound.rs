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

use sh::arith::Arith;
use sh::expand::{Env, ExpError, expand_pattern, expand_word};
use sh::syntax::{self, Compound, Function, Kind, List, Redir, RedirKind, Word};
use sh::{cond, glob};
use vibe_rt::{env, fs};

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
    nounset: bool,
    pipefail: bool,
    loops: u32,
    frames: (usize, usize),
    status: i32,
    line: u32,
    gone: u8,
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
                            // An empty arm runs nothing: status 0, as a case that matches
                            // nothing (`$?` in a command of the arm still sees the status
                            // from before the case).
                            if arm.body.is_empty() {
                                self.status = 0;
                            }
                            return self.list(&arm.body);
                        }
                    }
                }
                self.status = 0;
                Flow::Next
            }
            Kind::Arith(e) => match e.eval(self) {
                Ok(n) => {
                    self.status = (n == 0) as i32;
                    Flow::Next
                }
                Err(e) => self.arith_fail(e),
            },
            Kind::ArithFor {
                init,
                cond,
                step,
                body,
            } => {
                self.loops += 1;
                let f = self.arith_for(init.as_ref(), cond.as_ref(), step.as_ref(), body);
                self.loops -= 1;
                f
            }
            Kind::Test(words) => self.double_test(words),
            // Handled by the caller.
            Kind::Function(_) => Flow::Next,
        }
    }

    fn arith_for(
        &mut self,
        init: Option<&Arith>,
        cond: Option<&Arith>,
        step: Option<&Arith>,
        body: &List,
    ) -> Flow {
        if let Some(e) = init
            && let Err(e) = e.eval(self)
        {
            return self.arith_fail(e);
        }
        let mut last = 0;
        loop {
            if self.poll() {
                return self.stop();
            }
            if let Some(c) = cond {
                match c.eval(self) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e) => return self.arith_fail(e),
                }
            }
            let f = self.list(body);
            last = self.status;
            if let Some(f) = Self::turn(f) {
                return f;
            }
            if let Some(e) = step
                && let Err(e) = e.eval(self)
            {
                return self.arith_fail(e);
            }
        }
        self.status = last;
        Flow::Next
    }

    /// `[[ ... ]]`: the right side of `==`, `=`, `!=` is a pattern; nothing is split.
    fn double_test(&mut self, words: &[Word]) -> Flow {
        let mut ops: Vec<Option<&str>> = Vec::with_capacity(words.len());
        for w in words {
            let pat = matches!(ops.last(), Some(Some("==" | "=" | "!=")));
            ops.push(w.plain().filter(|t| cond::is_double_op(t) && !pat));
        }
        let mut t = DoubleEnv {
            sh: self,
            words,
            failed: None,
        };
        let r = cond::double(&ops, &mut t);
        if let Some(e) = t.failed {
            return self.arith_fail(e);
        }
        match r {
            Ok(v) => self.status = !v as i32,
            Err(m) => {
                err!(self, "[[: {}\n", m.unwrap_or_default());
                self.status = 2;
            }
        }
        Flow::Next
    }

    /// An error in `((...))`, `for ((...))` or `[[ ]]`: an arithmetic one fails that command
    /// (status 1, the script goes on, as in bash); any other ends the script.
    fn arith_fail(&mut self, e: ExpError) -> Flow {
        match e {
            ExpError::Arith(m) => {
                self.err_prefix(true);
                eout!(self, "{}\n", m);
                self.status = 1;
                Flow::Next
            }
            e => self.exp_fail(e),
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
            if let Err(why) = self.vars.set(name, &it) {
                self.err_prefix(true);
                eout!(self, "{}: {}\n", name, why);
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
        eout!(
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
            // `local -r`: accepted (nothing is read-only here).
            if *a == "-r" {
                continue;
            }
            if a.starts_with('-') {
                err!(
                    self,
                    "local: {}: not supported (only -r, which does nothing)\n",
                    a
                );
                continue;
            }
            let (n, v) = match a.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (*a, None),
            };
            // `local x+=v`: appends to a local already made here; a new one starts empty.
            let (n, append) = match n.strip_suffix('+') {
                Some(n) if v.is_some() => (n, true),
                _ => (n, false),
            };
            if !syntax::valid_name(n) {
                err!(self, "local: {}: not a valid name\n", n);
                continue;
            }
            let mut value = v.map(String::from);
            if !self.frames[top].iter().any(|(k, _)| k == n) {
                let old = self.vars.var(n).cloned();
                self.frames[top].push((String::from(n), old));
            } else if append && let Some(v) = &mut value {
                v.insert_str(0, self.vars.get(n).unwrap_or(""));
            }
            match value {
                Some(v) => {
                    if let Err(why) = self.vars.set(n, &v) {
                        err!(self, "local: {}: {}\n", n, why);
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
            Err((_, m)) => {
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
            nounset: self.nounset,
            pipefail: self.pipefail,
            loops: core::mem::replace(&mut self.loops, 0),
            frames: (self.frames.len(), self.frames.last().map_or(0, Vec::len)),
            status: self.status,
            line: self.line,
            gone: self.gone,
        }
    }

    fn restore_scope(&mut self, s: Scope) {
        if let Some(Some(cwd)) = self.cwd_saves.pop() {
            let _ = env::set_current_dir(&cwd);
        }
        self.vars.restore(s.vars);
        self.gone = s.gone;
        self.funcs = s.funcs;
        self.params = s.params;
        self.errexit = s.errexit;
        self.xtrace = s.xtrace;
        self.nounset = s.nounset;
        self.pipefail = s.pipefail;
        self.loops = s.loops;
        self.frames.truncate(s.frames.0);
        if let Some(top) = self.frames.last_mut() {
            top.truncate(s.frames.1);
        }
        self.status = s.status;
        self.line = s.line;
    }

    /// `$RANDOM`: 0..=32767 (xorshift, seeded from the kernel's generator, else the clock).
    pub fn random(&mut self) -> u32 {
        if self.rng == 0 {
            self.rng = vibe_rt::random::u64()
                .unwrap_or_else(|_| vibe_rt::time::Instant::now().as_nanos())
                | 1;
        }
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        (x >> 33) as u32 & 0x7fff
    }

    /// `cd` is about to change the working directory: a substitution puts it back.
    pub fn note_cd(&mut self) {
        if let Some(slot @ None) = self.cwd_saves.last_mut() {
            *slot = Some(env::current_dir());
        }
    }

    /// `$(< FILE)`: the file's text, read directly.
    fn read_file_subst(&mut self, target: &Word) -> Result<String, ExpError> {
        let name = expand_word(target, self)?.text;
        let path = env::absolute(&name);
        let r = match fs::metadata(&path) {
            Ok(m) if m.size > SUBST_MAX as u64 => {
                return Err(ExpError::Msg(format!(
                    "$(< {name}): file larger than {} KiB",
                    SUBST_MAX / 1024
                )));
            }
            Ok(_) => fs::read(&path),
            Err(e) => Err(e),
        };
        match r {
            Ok(mut data) => {
                data.retain(|&b| b != 0);
                self.subst_status = Some(0);
                Ok(String::from_utf8(data)
                    .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
            }
            Err(e) => {
                self.err_prefix(true);
                eout!(self, "{}: {}\n", name, crate::files::msg(e));
                self.subst_status = Some(1);
                Ok(String::new())
            }
        }
    }

    /// Runs `$(body)` in the shell; its output.
    pub fn substitute(&mut self, body: &List) -> Result<String, ExpError> {
        if let [a] = body.as_slice()
            && a.rest.is_empty()
            && !a.background
            && !a.first.bang
            && !a.first.time
            && let [c] = a.first.commands.as_slice()
            && c.compound.is_none()
            && c.words.is_empty()
            && c.assigns.is_empty()
            && let [r] = c.redirs.as_slice()
            && r.kind == RedirKind::In
        {
            return self.read_file_subst(&r.target);
        }
        if !self.may_nest() {
            self.too_deep("$(...)");
            return Err(ExpError::Abort);
        }
        self.flush_out();
        self.sinks.push(Sink::new(SUBST_MAX));
        // Output only: messages keep their destination (the output's, moved aside, when
        // they shared it).
        let out = core::mem::replace(&mut self.out, Out::capture(self.sinks.len() - 1));
        let out = if self.err.is_none() {
            self.err = Some(out);
            None
        } else {
            Some(out)
        };
        let redirected = core::mem::replace(&mut self.redirected, true);
        let scope = self.save_scope();
        self.depth += 1;
        let flow = self.list(body);
        self.depth -= 1;
        self.flush_out();
        let mut sink = self.sinks.pop().unwrap_or_else(|| Sink::new(0));
        sink.drain();
        let out = match out {
            Some(o) => o,
            None => self.err.take().unwrap_or_else(Out::null),
        };
        self.restore_out(out);
        self.redirected = redirected;
        let st = match flow {
            Flow::Exit(c) => c,
            // A fatal error inside (an expansion error, too deep; its message is shown)
            // ends the substitution only, as `exit` would: what it printed is kept (bash).
            Flow::Abort => self.status.max(1),
            _ => self.status,
        };
        self.restore_scope(scope);
        if self.interrupted {
            self.status = 130;
            return Err(ExpError::Abort);
        }
        if sink.over {
            return Err(ExpError::Msg(format!(
                "$(...): output longer than {} KiB",
                SUBST_MAX / 1024
            )));
        }
        self.subst_status = Some(st);
        // `$?` right after it in the same command (`echo $(exit 3) $?` prints 3).
        self.status = st;
        let mut data = sink.data;
        // A shell string holds no NUL.
        data.retain(|&b| b != 0);
        Ok(String::from_utf8(data)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
    }
}

impl Env for Shell {
    fn var(&mut self, name: &str) -> Option<&str> {
        if self.vars.get(name).is_some() {
            return self.vars.get(name);
        }
        // Special variables and defaults, unless set (computed when read: nothing at start-up,
        // and never exported, so children see only what was set or inherited) or unset.
        if self.gone & crate::shell::default_bit(name) != 0 {
            return None;
        }
        self.special.clear();
        match name {
            "RANDOM" => {
                let n = self.random() as i64;
                sh::expand::push_i64(&mut self.special, n);
            }
            "LINENO" => sh::expand::push_i64(&mut self.special, self.line as i64),
            "PWD" => self.special.push_str(&vibe_rt::env::current_dir()),
            "HOME" => self.special.push_str(crate::shell::home()),
            "SHELL" => self.special.push_str("/bin/sh"),
            "USER" => self.special.push_str("vibe"),
            "TMPDIR" => {
                self.special.push_str(crate::shell::TMPDIR);
                if !self.tmp_made {
                    self.tmp_made = true;
                    let _ = vibe_rt::fs::create_dir_all(crate::shell::TMPDIR);
                }
            }
            _ => return None,
        }
        Some(&self.special)
    }

    fn nounset(&self) -> bool {
        self.nounset
    }

    fn set_var(&mut self, name: &str, value: &str) -> Result<(), ExpError> {
        self.vars
            .set(name, value)
            .map_err(|why| ExpError::Msg(format!("{name}: {why}")))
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

/// `[[ ... ]]`'s words, expanded when the evaluation needs them.
struct DoubleEnv<'a> {
    sh: &'a mut Shell,
    words: &'a [Word],
    /// The first expansion that failed (the test then fails with it).
    failed: Option<ExpError>,
}

impl cond::Double for DoubleEnv<'_> {
    fn word(&mut self, k: usize, pattern: bool) -> Option<(String, Option<String>)> {
        let w = &self.words[k];
        let r = if pattern {
            expand_pattern(w, self.sh).map(|p| (glob::unescape(&p), Some(p)))
        } else {
            expand_word(w, self.sh).map(|e| (e.text, None))
        };
        r.map_err(|e| self.failed = Some(e)).ok()
    }

    fn stat(&mut self, path: &str) -> Option<(bool, u64)> {
        crate::lang::stat(path)
    }

    fn number(&mut self, text: &str) -> Result<i64, Option<String>> {
        sh::arith::eval_text(self.sh, text, "[[")
            .map_err(|e| self.failed = Some(e))
            .map_err(|_| None)
    }
}
