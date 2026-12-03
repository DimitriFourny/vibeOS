//! Small commands scripts lean on, built in (no `/bin` program has them): `command`, `type`,
//! `which`, `sleep`, `basename`, `dirname`, `seq`, `mktemp`, `tee`; and the bash builtins this
//! shell does not have, each refused with what to use instead.

use alloc::string::String;
use alloc::vec::Vec;

use sh::syntax::NO_ARRAYS;
use vibe_rt::fs::{self, OpenOptions};
use vibe_rt::time::Duration;
use vibe_rt::{env, random};

use crate::Shell;
use crate::builtins::is_builtin;
use crate::files::msg;
use sh::util::{basename, dirname, duration};

/// Bash builtins that are refused, and what to do instead.
pub const UNSUPPORTED: &[(&str, &str)] = &[
    (
        "declare",
        "not supported: use NAME=value, local NAME=value or export NAME=value",
    ),
    (
        "typeset",
        "not supported: use NAME=value, local NAME=value or export NAME=value",
    ),
    (
        "readonly",
        "not supported (no read-only variables): use NAME=value",
    ),
    (
        "trap",
        "not supported (no signals, no EXIT trap): run the cleanup after the commands, \
         e.g. `cmd; st=$?; cleanup; exit $st`",
    ),
    (
        "eval",
        "not supported: run text as commands with sh -c \"$text\" (a new shell: its variables \
         do not come back) or write it to a file and use . FILE",
    ),
    (
        "alias",
        "not supported: use a function, name() { cmd \"$@\"; }",
    ),
    ("unalias", "not supported (no aliases)"),
    (
        "shopt",
        "not supported (no shell options besides set -e -u -x -o pipefail)",
    ),
    (
        "let",
        "not supported: use ((expression)) or NAME=$((expression))",
    ),
    (
        "exec",
        "not supported: run the command directly; for redirections use { ...; } > file",
    ),
    (
        "getopts",
        "not supported: use while [ $# -gt 0 ]; do case $1 in ...; esac; shift; done",
    ),
    ("mapfile", NO_ARRAYS),
    ("readarray", NO_ARRAYS),
    ("pushd", "not supported: use cd DIR, then cd back"),
    ("popd", "not supported: use cd DIR, then cd back"),
    (
        "disown",
        "not supported: background jobs are independent already",
    ),
    ("ulimit", "not supported (no resource limits)"),
    ("umask", "not supported (no permission bits)"),
];

pub fn unsupported(name: &str) -> Option<&'static str> {
    UNSUPPORTED.iter().find(|u| u.0 == name).map(|u| u.1)
}

/// What a command name is: a function, a builtin, a program (its path), or nothing.
enum Found {
    Function,
    Builtin,
    Program(String),
}

impl Shell {
    pub fn tool_builtin(&mut self, cmd: &str, args: &[&str]) -> bool {
        match cmd {
            "command" => self.command_cmd(args),
            "type" => self.type_cmd(args),
            "which" => self.which(args),
            "sleep" => self.sleep(args),
            "basename" => match args {
                [p] | [p, _] => {
                    let mut b = basename(p);
                    if let [_, suffix] = args
                        && b.len() > suffix.len()
                        && let Some(s) = b.strip_suffix(*suffix)
                    {
                        b = s;
                    }
                    out!(self, "{}\n", b);
                }
                _ => err!(self, "usage: basename PATH [SUFFIX]\n"),
            },
            "dirname" => match args {
                [p] => out!(self, "{}\n", dirname(p)),
                _ => err!(self, "usage: dirname PATH\n"),
            },
            "seq" => self.seq(args),
            "mktemp" => self.mktemp(args),
            "tee" => self.tee(args),
            _ => match unsupported(cmd) {
                Some(m) => {
                    eout!(self, "{}: {}\n", cmd, m);
                    self.builtin_status = Some(2);
                }
                None => return false,
            },
        }
        true
    }

    fn find(&self, name: &str) -> Option<Found> {
        if self.funcs.contains_key(name) {
            return Some(Found::Function);
        }
        if is_builtin(name) && name != "run" {
            return Some(Found::Builtin);
        }
        let path = if name.contains('/') {
            String::from(env::absolute(name).as_ref())
        } else {
            alloc::format!("/bin/{name}")
        };
        fs::metadata(&path)
            .is_ok_and(|m| !m.is_dir())
            .then_some(Found::Program(path))
    }

    /// `command -v NAME...` (`command NAME args` is handled where commands run).
    fn command_cmd(&mut self, args: &[&str]) {
        match args.split_first() {
            Some((&"-v", names)) if !names.is_empty() => {
                let mut missing = false;
                for n in names {
                    match self.find(n) {
                        Some(Found::Program(p)) => out!(self, "{}\n", p),
                        Some(_) => out!(self, "{}\n", n),
                        None => missing = true,
                    }
                }
                self.builtin_status = Some(missing as i32);
            }
            // `command` with a name was taken off before the command ran: this one has none
            // or only an unknown option.
            _ => {
                eout!(self, "usage: command -v NAME... | command NAME [ARGS...]\n");
                self.builtin_status = Some(2);
            }
        }
    }

    fn type_cmd(&mut self, args: &[&str]) {
        let mut missing = false;
        for n in args {
            match self.find(n) {
                Some(Found::Function) => out!(self, "{} is a function\n", n),
                Some(Found::Builtin) => out!(self, "{} is a shell builtin\n", n),
                Some(Found::Program(p)) => out!(self, "{} is {}\n", n, p),
                None => {
                    eout!(self, "{}: not found\n", n);
                    missing = true;
                }
            }
        }
        self.builtin_status = Some(missing as i32);
    }

    /// `which NAME...`: a program's path, or the name of a builtin or function; 1 if any is
    /// not found (nothing printed for it).
    fn which(&mut self, args: &[&str]) {
        let mut missing = false;
        for n in args.iter().filter(|a| !a.starts_with('-')) {
            match self.find(n) {
                Some(Found::Program(p)) => out!(self, "{}\n", p),
                Some(_) => out!(self, "{}\n", n),
                None => missing = true,
            }
        }
        self.builtin_status = Some(missing as i32);
    }

    /// `sleep SECONDS[s|m|h]...` (fractions allowed); Ctrl-C ends it at once.
    fn sleep(&mut self, args: &[&str]) {
        if args.is_empty() {
            return err!(self, "usage: sleep SECONDS\n");
        }
        let mut total = Duration::ZERO;
        for a in args {
            match duration(a) {
                Some(d) => total = total.saturating_add(d),
                None => return err!(self, "sleep: {}: not a number of seconds\n", a),
            }
        }
        if !self.sleep_for(total) {
            self.builtin_status = Some(130);
        }
    }

    /// `seq [FIRST [STEP]] LAST`: integers, one per line.
    fn seq(&mut self, args: &[&str]) {
        let nums: Option<Vec<i64>> = args.iter().map(|a| a.trim().parse().ok()).collect();
        let (first, step, last) = match nums.as_deref() {
            Some([l]) => (1, 1, *l),
            Some([f, l]) => (*f, 1, *l),
            Some([f, s, l]) if *s != 0 => (*f, *s, *l),
            _ => {
                return err!(
                    self,
                    "usage: seq [FIRST [STEP]] LAST (integers, STEP not 0)\n"
                );
            }
        };
        let mut i = first;
        let mut line = String::new();
        while (step > 0 && i <= last) || (step < 0 && i >= last) {
            if self.poll() {
                return;
            }
            line.clear();
            sh::expand::push_i64(&mut line, i);
            line.push('\n');
            if self.write_out(line.as_bytes()).is_err() {
                return;
            }
            match i.checked_add(step) {
                Some(n) => i = n,
                None => break,
            }
        }
    }

    /// `mktemp [-d] [TEMPLATE]`: creates a new file (or directory) with a random name in
    /// `$TMPDIR` (default `/data/tmp`, made when first read; a template's trailing `X`s are replaced) and prints its path.
    fn mktemp(&mut self, args: &[&str]) {
        let dir = args.contains(&"-d");
        let default;
        let template = match args.iter().find(|a| !a.starts_with('-')) {
            Some(t) => *t,
            None => {
                let dir = sh::expand::Env::var(self, "TMPDIR").unwrap_or(crate::shell::TMPDIR);
                default = alloc::format!("{}/tmp.XXXXXXXX", dir.trim_end_matches('/'));
                &default
            }
        };
        let path = env::absolute(template);
        let xs = path.len() - path.trim_end_matches('X').len();
        if xs < 3 {
            return err!(
                self,
                "mktemp: {}: the template needs at least 3 trailing X\n",
                template
            );
        }
        const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        for _ in 0..16 {
            let mut name = String::from(&path[..path.len() - xs]);
            let mut seed = [0u8; 32];
            if random::fill(&mut seed).is_err() {
                let t = vibe_rt::time::Instant::now().as_nanos().to_le_bytes();
                seed[..8].copy_from_slice(&t);
                seed[8] = self.random() as u8;
            }
            for k in 0..xs {
                name.push(CHARS[seed[k % 32] as usize % CHARS.len()] as char);
            }
            let r = if dir {
                fs::create_dir(&name)
            } else {
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&name)
                    .map(|_| ())
            };
            match r {
                Ok(()) => return out!(self, "{}\n", name),
                Err(vibe_rt::Error::ALREADY_EXISTS) => continue,
                Err(e) => return err!(self, "mktemp: {}: {}\n", name, msg(e)),
            }
        }
        err!(self, "mktemp: no free name for {}\n", template);
    }

    /// `tee [-a] FILE...`: the input to the output and to each file.
    fn tee(&mut self, args: &[&str]) {
        let append = args.contains(&"-a");
        let mut files = Vec::new();
        for a in args.iter().filter(|a| **a != "-a") {
            let mut o = OpenOptions::new();
            o.write(true).create(true);
            if append {
                o.append(true);
            } else {
                o.truncate(true);
            }
            match o.open(&env::absolute(a)) {
                Ok(f) => files.push(f),
                Err(e) => err!(self, "tee: {}: {}\n", a, msg(e)),
            }
        }
        self.copy_input_to(&files);
    }
}
