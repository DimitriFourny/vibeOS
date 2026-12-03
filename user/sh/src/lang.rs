//! The language's builtins: `:`, `true`, `false`, `test`/`[`, `read`, `printf`, `set`,
//! `local`, `return`, `break`, `continue`, `.`/`source`, `wait`, `exit`. They run in the shell
//! (a loop of them starts no process).

use alloc::string::String;
use alloc::vec::Vec;

use sh::syntax::{self, valid_name};
use sh::{cond, printf, read};
use vibe_rt::abi::WaitItem;
use vibe_rt::abi::signals;
use vibe_rt::handle::{wait_item, wait_many};
use vibe_rt::tty::Control;
use vibe_rt::{env, fs};

use crate::Shell;
use crate::exec::{Flow, status_of};
use crate::shell::Mode;

impl Shell {
    /// Runs `w[0]` if it is one of these; `None` if not.
    pub fn lang_builtin(&mut self, w: &[&str]) -> Option<Flow> {
        let args = &w[1..];
        let mut flow = Flow::Next;
        let status = match w[0] {
            ":" | "true" => 0,
            "false" => 1,
            "test" => self.test("test", args),
            "[" => match args.split_last() {
                Some((&"]", e)) => self.test("[", e),
                _ => {
                    eout!(self, "[: missing ']'\n");
                    2
                }
            },
            "read" => match self.read(args) {
                Some(s) => s,
                None => return Some(Flow::Abort),
            },
            "printf" => self.printf(args),
            "set" => self.set(args),
            "local" => {
                self.local(args);
                self.failed as i32
            }
            "." | "source" => return Some(self.source(args)),
            "wait" => match self.wait(args) {
                Some(s) => s,
                None => return Some(Flow::Abort),
            },
            "return" => {
                if self.returnable == 0 {
                    eout!(self, "return: only in a function or a . file\n");
                    1
                } else {
                    match status_arg(args.first()) {
                        Some(n) => {
                            flow = Flow::Return;
                            n.unwrap_or(self.status)
                        }
                        None => {
                            // As bash: the function still returns, with 255.
                            eout!(self, "return: {}: numeric argument required\n", args[0]);
                            flow = Flow::Return;
                            255
                        }
                    }
                }
            }
            "break" | "continue" => match number(args.first()) {
                Some(n) if n.is_none_or(|n| n >= 1) => {
                    if self.loops == 0 {
                        eout!(self, "{}: only in a loop\n", w[0]);
                        1
                    } else {
                        let n = (n.unwrap_or(1) as u32).min(self.loops);
                        flow = if w[0] == "break" {
                            Flow::Break(n)
                        } else {
                            Flow::Continue(n)
                        };
                        0
                    }
                }
                _ => {
                    eout!(self, "{}: {}: not a positive number\n", w[0], args[0]);
                    2
                }
            },
            "exit" => {
                // Interactive `exit` ends with 0 (what the console and the terminal expect);
                // a script's with the last status.
                let dflt = if self.mode == Mode::Interactive && self.depth == 0 {
                    0
                } else {
                    self.status
                };
                match status_arg(args.first()) {
                    Some(n) => {
                        let c = n.unwrap_or(dflt);
                        self.builtin_status = Some(c);
                        return Some(Flow::Exit(c));
                    }
                    None => {
                        // As bash: the shell still exits, with 255.
                        eout!(self, "exit: {}: numeric argument required\n", args[0]);
                        self.builtin_status = Some(255);
                        return Some(Flow::Exit(255));
                    }
                }
            }
            _ => return None,
        };
        self.builtin_status = Some(status);
        Some(flow)
    }

    fn test(&mut self, name: &str, args: &[&str]) -> i32 {
        match cond::test(args, &mut stat) {
            Ok(v) => !v as i32,
            Err(m) => {
                eout!(self, "{}: {}\n", name, m);
                2
            }
        }
    }

    /// `read [-r] [-p PROMPT] [NAME...]`; `None` on Ctrl-C.
    fn read(&mut self, args: &[&str]) -> Option<i32> {
        let mut raw = false;
        let mut prompt = None;
        let mut names: Vec<&str> = Vec::new();
        let mut it = args.iter();
        while let Some(a) = it.next() {
            match *a {
                "-r" if names.is_empty() => raw = true,
                "-p" if names.is_empty() => match it.next() {
                    Some(p) => prompt = Some(*p),
                    None => {
                        eout!(self, "read: -p: needs a prompt\n");
                        return Some(2);
                    }
                },
                "-a" if names.is_empty() => {
                    eout!(self, "read: -a: {}\n", syntax::NO_ARRAYS);
                    return Some(2);
                }
                o if names.is_empty() && o.starts_with('-') && o.len() > 1 => {
                    eout!(self, "read: {}: not supported (only -r and -p)\n", o);
                    return Some(2);
                }
                n if valid_name(n) => names.push(n),
                n => {
                    eout!(self, "read: {}: not a valid name\n", n);
                    return Some(2);
                }
            }
        }
        if names.is_empty() {
            names.push("REPLY");
        }
        // Shown to a person typing only, on the error stream (as bash: not captured).
        if let Some(p) = prompt
            && self.typed_input()
        {
            self.eout().push(p.as_bytes());
            self.flush_out();
        }
        let (line, end) = self.read_line(raw)?;
        if end && line.is_empty() {
            for n in &names {
                let _ = self.vars.set(n, "");
            }
            return Some(1);
        }
        let ifs = self.vars.get("IFS").map(String::from);
        let vals = read::fields(&line, names.len(), raw, ifs.as_deref());
        for (n, v) in names.iter().zip(vals) {
            if let Err(why) = self.vars.set(n, &v) {
                eout!(self, "read: {}: {}\n", n, why);
                return Some(2);
            }
        }
        // A last line without its newline is read, and says the input ended.
        Some(end as i32)
    }

    /// `printf [-v NAME] FORMAT [ARGUMENTS...]`.
    fn printf(&mut self, args: &[&str]) -> i32 {
        let (var, args) = match args {
            ["-v", n, rest @ ..] => (Some(*n), rest),
            ["--", rest @ ..] => (None, rest),
            _ => (None, args),
        };
        let Some((f, rest)) = args.split_first() else {
            eout!(self, "usage: printf [-v NAME] FORMAT [ARGUMENTS...]\n");
            return 2;
        };
        let mut buf = Vec::new();
        let e = printf::printf(f, rest, &mut buf);
        match var {
            Some(n) => {
                buf.retain(|&b| b != 0);
                let v = String::from_utf8_lossy(&buf);
                if !valid_name(n) {
                    eout!(self, "printf: -v {}: not a valid name\n", n);
                    return 2;
                }
                if let Err(why) = self.vars.set(n, &v) {
                    eout!(self, "printf: -v {}: {}\n", n, why);
                    return 1;
                }
            }
            None => {
                let _ = self.write_out(&buf);
            }
        }
        match e {
            Some(m) => {
                eout!(self, "{}\n", m);
                1
            }
            None => 0,
        }
    }

    /// `set` (lists the variables), `set -e|+e|-u|+u|-x|+x...`, `set -o|+o OPTION`,
    /// `set -- args`, `set args`.
    fn set(&mut self, args: &[&str]) -> i32 {
        if args.is_empty() {
            let mut s = String::new();
            for (k, v) in self.vars.iter() {
                s.push_str(k);
                s.push_str("='");
                s.push_str(&v.value.replace('\'', "'\\''"));
                s.push_str("'\n");
            }
            let _ = self.write_out(s.as_bytes());
            return 0;
        }
        let mut i = 0;
        while i < args.len() {
            let a = args[i];
            if a == "--" {
                i += 1;
                break;
            }
            let (on, flags) = match a.as_bytes().first() {
                Some(b'-') if a.len() > 1 => (true, &a[1..]),
                Some(b'+') if a.len() > 1 => (false, &a[1..]),
                _ => break,
            };
            i += 1;
            for c in flags.chars() {
                match c {
                    'e' => self.errexit = on,
                    'x' => self.xtrace = on,
                    'u' => self.nounset = on,
                    'o' => {
                        let Some(name) = args.get(i) else {
                            let opts = [
                                ("errexit", self.errexit),
                                ("nounset", self.nounset),
                                ("pipefail", self.pipefail),
                                ("xtrace", self.xtrace),
                            ];
                            for (n, v) in opts {
                                out!(self, "{:<10}{}\n", n, if v { "on" } else { "off" });
                            }
                            return 0;
                        };
                        i += 1;
                        match *name {
                            "errexit" => self.errexit = on,
                            "xtrace" => self.xtrace = on,
                            "nounset" => self.nounset = on,
                            "pipefail" => self.pipefail = on,
                            n => {
                                out!(
                                    self,
                                    "set: -o {}: not supported (errexit, nounset, pipefail, xtrace)\n",
                                    n
                                );
                                return 2;
                            }
                        }
                    }
                    _ => {
                        out!(
                            self,
                            "set: -{}: not supported (-e, -u, -x, -o errexit|nounset|pipefail|xtrace)\n",
                            c
                        );
                        return 2;
                    }
                }
            }
        }
        if i < args.len() || args.last() == Some(&"--") {
            let mut p = alloc::vec![self.params[0].clone()];
            p.extend(args[i..].iter().map(|a| String::from(*a)));
            self.params = p;
        }
        0
    }

    /// `wait [pid]`: for the background jobs (or that one); `None` on Ctrl-C (the jobs go on
    /// running).
    fn wait(&mut self, args: &[&str]) -> Option<i32> {
        let want = match args.first() {
            Some(a) => match a.parse::<u64>() {
                Ok(p) => Some(p),
                Err(_) => {
                    eout!(self, "wait: {}: not a process id\n", a);
                    return Some(2);
                }
            },
            None => None,
        };
        if want.is_some_and(|p| !self.jobs.iter().any(|j| j.pid == p)) {
            return Some(127);
        }
        self.flush_out();
        let mut status = 0;
        let mut items: Vec<WaitItem> = Vec::new();
        loop {
            // Collect what has finished.
            let mut i = 0;
            while i < self.jobs.len() {
                let j = &self.jobs[i];
                let done = j
                    .procs
                    .iter()
                    .all(|p| matches!(p.try_wait(), Ok(Some(_)) | Err(_)));
                if done && want.is_none_or(|p| p == j.pid) {
                    let j = self.jobs.remove(i);
                    status = j
                        .procs
                        .last()
                        .and_then(|p| p.try_wait().ok().flatten())
                        .map_or(0, status_of);
                } else {
                    i += 1;
                }
            }
            items.clear();
            for j in self.jobs.iter().filter(|j| want.is_none_or(|p| p == j.pid)) {
                for p in &j.procs {
                    items.push(wait_item(p, signals::TERMINATED));
                }
            }
            if items.is_empty() {
                return Some(status);
            }
            let t = items.len();
            if let Some(c) = &self.term.ctl {
                items.push(wait_item(c, Control::SIGNALS));
            } else if self.mode == Mode::Interactive {
                items.push(wait_item(&self.input, signals::READABLE));
            }
            if wait_many(&mut items, None).is_err() {
                return Some(status);
            }
            if items.len() > t && items[t].observed != 0 && self.check_interrupt() {
                return None;
            }
        }
    }
}

/// What `test -e/-f/-d/-s` need about a path.
pub fn stat(p: &str) -> Option<(bool, u64)> {
    if p.is_empty() {
        return None;
    }
    fs::metadata(&env::absolute(p))
        .ok()
        .map(|m| (m.is_dir(), m.size))
}

/// An optional numeric argument: `Some(None)` if absent, `None` if not a number.
fn number(a: Option<&&str>) -> Option<Option<i32>> {
    match a {
        None => Some(None),
        Some(a) => a.trim().parse::<i32>().ok().map(Some),
    }
}

/// `exit N`, `return N`: a status is 0..=255 (`exit -1` is 255, `exit 256` 0, as in sh).
fn status_arg(a: Option<&&str>) -> Option<Option<i32>> {
    match a {
        None => Some(None),
        Some(a) => a
            .trim()
            .parse::<i64>()
            .ok()
            .map(|n| Some((n & 0xff) as i32)),
    }
}
