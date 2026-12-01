//! File commands: `ls [-l]`, `cat`, `cd`, `pwd`, `mkdir [-p]`, `rm [-r] [-f]`, `rmdir`,
//! `mv`, `cp [-r]`, `touch`, `write`, `echo ... > file` / `>> file`, `df`, `stat`, `sync`.
//! Relative paths resolve against the shell's working directory.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use vibe_rt::Error;
use vibe_rt::fs::{self, File, OpenOptions, path};
use vibe_rt::time::DateTime;

use crate::Shell;
use vibe_rt::lineedit::{visible_width, write_columns};

/// Splits a command line into words: whitespace separated, `"..."` and `'...'` group,
/// `\` escapes the next character outside single quotes.
pub fn split_words(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut quote: Option<char> = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') | (None, '\\') => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
                have = true;
            }
            (Some(_), c) => cur.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                have = true;
            }
            (None, c) if c.is_whitespace() => {
                if have {
                    out.push(core::mem::take(&mut cur));
                    have = false;
                }
            }
            (None, c) => {
                cur.push(c);
                have = true;
            }
        }
    }
    if have {
        out.push(cur);
    }
    out
}

/// Separates `-x` flags (single letters, combinable: `-rf`) from operands.
fn flags<'a>(args: &'a [&'a str]) -> (Vec<char>, Vec<&'a str>) {
    let mut f = Vec::new();
    let mut ops = Vec::new();
    let mut only_ops = false;
    for a in args {
        if !only_ops && *a == "--" {
            only_ops = true;
        } else if !only_ops && a.len() > 1 && a.starts_with('-') {
            f.extend(a[1..].chars());
        } else {
            ops.push(*a);
        }
    }
    (f, ops)
}

/// A readable description of an error code.
pub fn msg(e: Error) -> &'static str {
    match e {
        Error::NOT_FOUND => "no such file or directory",
        Error::ALREADY_EXISTS => "already exists",
        Error::NOT_DIR => "not a directory",
        Error::IS_DIR => "is a directory",
        Error::NOT_EMPTY => "directory not empty",
        Error::NO_SPACE => "no space left on the filesystem",
        Error::READ_ONLY => "read-only filesystem",
        Error::CROSS_DEVICE => "on a different filesystem",
        Error::NAME_TOO_LONG => "name too long",
        Error::BUSY => "busy (a mount point)",
        Error::ACCESS => "permission denied",
        Error::INVALID => "invalid argument",
        Error::IO => "I/O error",
        Error::BAD_ELF => "not an executable",
        Error::NO_MEMORY => "out of memory",
        Error::UNSUPPORTED => "not supported",
        e => e.name(),
    }
}

fn kind_char(dir: bool) -> char {
    if dir { 'd' } else { '-' }
}

fn time_str(ns: u64) -> String {
    if ns == 0 {
        return String::from("                ");
    }
    let t = DateTime::from_unix_ns(ns);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        t.year, t.month, t.day, t.hour, t.minute
    )
}

fn human(bytes: u64) -> String {
    const U: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes}B")
    } else {
        format!("{v:.1}{}", U[i])
    }
}

impl Shell {
    pub fn abs(&self, p: &str) -> String {
        path::resolve(&self.cwd, p)
    }

    /// Runs a file command; `false` if `cmd` is not one.
    pub fn file_command(&mut self, cmd: &str, args: &[&str]) -> bool {
        match cmd {
            "ls" => self.ls(args),
            "cat" => self.cat_cmd(args),
            "cd" => self.cd(args.first().copied().unwrap_or(crate::home())),
            "pwd" => out!(self, "{}\n", self.cwd),
            "mkdir" => self.mkdir(args),
            "rm" => self.rm(args),
            "rmdir" => {
                for a in args {
                    if let Err(e) = fs::remove_dir(&self.abs(a)) {
                        out!(self, "rmdir: {}: {}\n", a, msg(e));
                    }
                }
            }
            "mv" => self.mv(args),
            "cp" => self.cp(args),
            "touch" => self.touch(args),
            "write" => match args.split_first() {
                Some((f, words)) => {
                    let mut text = words.join(" ");
                    text.push('\n');
                    let p = self.abs(f);
                    if let Err(e) = fs::write(&p, text) {
                        out!(self, "write: {}: {}\n", f, msg(e));
                    }
                }
                None => out!(self, "usage: write <file> <text...>\n"),
            },
            "echo" => self.echo(args),
            "df" => self.df(args),
            "stat" => self.stat(args),
            "sync" => {
                if let Err(e) = fs::sync() {
                    out!(self, "sync: {}\n", msg(e));
                }
            }
            _ => return false,
        }
        true
    }

    fn cd(&mut self, p: &str) {
        let a = self.abs(p);
        match fs::metadata(&a) {
            Ok(m) if m.is_dir() => self.cwd = a,
            Ok(_) => out!(self, "cd: {}: not a directory\n", p),
            Err(e) => out!(self, "cd: {}: {}\n", p, msg(e)),
        }
    }

    fn ls(&mut self, args: &[&str]) {
        let (f, ops) = flags(args);
        let long = f.contains(&'l');
        let targets: Vec<&str> = if ops.is_empty() { vec!["."] } else { ops };
        let many = targets.len() > 1;
        for (k, t) in targets.iter().enumerate() {
            let p = self.abs(t);
            let m = match fs::metadata(&p) {
                Ok(m) => m,
                Err(e) => {
                    out!(self, "ls: {}: {}\n", t, msg(e));
                    continue;
                }
            };
            if !m.is_dir() {
                let name = self.ls_name(t, false, false);
                if long {
                    self.ls_long(&name, false, m.size, m.mtime);
                } else {
                    out!(self, "{:<28} {:>8}\n", name, m.size);
                }
                continue;
            }
            if many {
                out!(self, "{}{}:\n", if k > 0 { "\n" } else { "" }, t);
            }
            let mut ents: Vec<fs::DirEntry> = match fs::read_dir(&p) {
                Ok(rd) => rd.filter_map(|e| e.ok()).collect(),
                Err(e) => {
                    out!(self, "ls: {}: {}\n", t, msg(e));
                    continue;
                }
            };
            ents.sort_unstable_by(|a, b| a.name.cmp(&b.name));
            let exec = p == "/bin";
            let names: Vec<String> = ents
                .iter()
                .map(|e| self.ls_name(&e.name, e.is_dir(), exec))
                .collect();
            if long {
                for (e, n) in ents.iter().zip(&names) {
                    self.ls_long(n, e.is_dir(), e.size, e.mtime);
                }
            } else {
                // Columns that fit the terminal, filled column by column.
                let refs: Vec<&str> = names.iter().map(String::as_str).collect();
                let widths: Vec<usize> = refs.iter().map(|n| visible_width(n)).collect();
                let mut buf = Vec::new();
                write_columns(&refs, &widths, self.term.cols(), &mut buf);
                let _ = self.out.write(&buf);
            }
        }
    }

    /// A name as `ls` shows it: directories with `/` (and blue in a terminal), programs
    /// green in a terminal.
    fn ls_name(&self, name: &str, dir: bool, exec: bool) -> String {
        let r = self.sgr("\x1b[0m");
        if dir {
            format!("{}{name}{r}/", self.sgr("\x1b[1;34m"))
        } else if exec {
            format!("{}{name}{r}", self.sgr("\x1b[1;32m"))
        } else {
            String::from(name)
        }
    }

    fn ls_long(&mut self, name: &str, dir: bool, size: u64, mtime: u64) {
        let sz = if dir {
            format!("{size} ent")
        } else {
            format!("{size}")
        };
        out!(
            self,
            "{} {:>10} {} {}\n",
            kind_char(dir),
            sz,
            time_str(mtime),
            name
        );
    }

    /// `cat files... [> out | >> out]`: streams in 64 KiB chunks.
    fn cat_cmd(&mut self, args: &[&str]) {
        let (args, redirect) = match self.redirect(args) {
            Ok(x) => x,
            Err(()) => return,
        };
        for a in args {
            let p = self.abs(a);
            let f = match File::open(&p) {
                Ok(f) => f,
                Err(e) => {
                    out!(self, "cat: {}: {}\n", a, msg(e));
                    continue;
                }
            };
            if f.metadata().is_ok_and(|m| m.is_dir()) {
                out!(self, "cat: {}: is a directory\n", a);
                continue;
            }
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match f.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let r = match &redirect {
                            Some(o) => o.write_all(&buf[..n]),
                            None => self.out.write(&buf[..n]),
                        };
                        if let Err(e) = r {
                            out!(self, "cat: {}\n", msg(e));
                            return;
                        }
                    }
                    Err(e) => {
                        out!(self, "cat: {}: {}\n", a, msg(e));
                        break;
                    }
                }
            }
        }
    }

    /// Splits off a trailing `> file` / `>> file` and opens it.
    fn redirect<'a>(&mut self, args: &'a [&'a str]) -> Result<(&'a [&'a str], Option<File>), ()> {
        let n = args.len();
        if n >= 2 && (args[n - 2] == ">" || args[n - 2] == ">>") {
            let p = self.abs(args[n - 1]);
            let mut o = OpenOptions::new();
            if args[n - 2] == ">" {
                o.write(true).create(true).truncate(true);
            } else {
                o.append(true).create(true);
            }
            return match o.open(&p) {
                Ok(f) => Ok((&args[..n - 2], Some(f))),
                Err(e) => {
                    out!(self, "{}: {}\n", args[n - 1], msg(e));
                    Err(())
                }
            };
        }
        // `>file` / `>>file` glued to the name.
        if let Some(last) = args.last()
            && let Some(rest) = last.strip_prefix('>')
        {
            let (append, name) = match rest.strip_prefix('>') {
                Some(r) => (true, r),
                None => (false, rest),
            };
            if !name.is_empty() {
                let p = self.abs(name);
                let mut o = OpenOptions::new();
                if append {
                    o.append(true).create(true);
                } else {
                    o.write(true).create(true).truncate(true);
                }
                return match o.open(&p) {
                    Ok(f) => Ok((&args[..n - 1], Some(f))),
                    Err(e) => {
                        out!(self, "{}: {}\n", name, msg(e));
                        Err(())
                    }
                };
            }
        }
        Ok((args, None))
    }

    /// `echo [-n] [-e] words... [> f | >> f]`.
    fn echo(&mut self, args: &[&str]) {
        let Ok((mut words, redirect)) = self.redirect(args) else {
            return;
        };
        let (mut nl, mut esc) = (true, false);
        while let Some(f) = words
            .first()
            .filter(|a| matches!(**a, "-n" | "-e" | "-ne" | "-en"))
        {
            nl &= !f.contains('n');
            esc |= f.contains('e');
            words = &words[1..];
        }
        let mut text = words.join(" ");
        if esc {
            text = crate::builtins::unescape(&text);
        }
        if nl {
            text.push('\n');
        }
        match redirect {
            Some(f) => {
                if let Err(e) = f.write_all(text.as_bytes()) {
                    out!(self, "echo: {}\n", msg(e));
                }
            }
            None => {
                let _ = self.out.write(text.as_bytes());
            }
        }
    }

    fn mkdir(&mut self, args: &[&str]) {
        let (f, ops) = flags(args);
        if ops.is_empty() {
            return out!(self, "usage: mkdir [-p] <dir>...\n");
        }
        for a in ops {
            let p = self.abs(a);
            let r = if f.contains(&'p') {
                fs::create_dir_all(&p)
            } else {
                fs::create_dir(&p)
            };
            if let Err(e) = r {
                out!(self, "mkdir: {}: {}\n", a, msg(e));
            }
        }
    }

    fn rm(&mut self, args: &[&str]) {
        let (f, ops) = flags(args);
        if ops.is_empty() {
            return out!(self, "usage: rm [-r] [-f] <path>...\n");
        }
        let (rec, force) = (f.contains(&'r') || f.contains(&'R'), f.contains(&'f'));
        for a in ops {
            let p = self.abs(a);
            let r = match fs::metadata(&p) {
                Ok(m) if m.is_dir() && rec => fs::remove_dir_all(&p),
                Ok(m) if m.is_dir() => Err(Error::IS_DIR),
                Ok(_) => fs::remove_file(&p),
                Err(e) => Err(e),
            };
            match r {
                Ok(()) => {}
                Err(Error::NOT_FOUND) if force => {}
                Err(Error::IS_DIR) => out!(self, "rm: {}: is a directory (use -r)\n", a),
                Err(e) => out!(self, "rm: {}: {}\n", a, msg(e)),
            }
        }
    }

    /// The destination for `mv`/`cp src dst`: inside `dst` if it is a directory.
    fn target(&self, src: &str, dst: &str) -> String {
        let d = self.abs(dst);
        match fs::metadata(&d) {
            Ok(m) if m.is_dir() => path::join(&d, path::file_name(&self.abs(src))),
            _ => d,
        }
    }

    fn mv(&mut self, args: &[&str]) {
        let (_, ops) = flags(args);
        let Some((dst, srcs)) = ops.split_last().filter(|(_, s)| !s.is_empty()) else {
            return out!(self, "usage: mv <src>... <dst>\n");
        };
        for s in srcs {
            let (from, to) = (self.abs(s), self.target(s, dst));
            match fs::rename(&from, &to) {
                Ok(()) => {}
                Err(Error::CROSS_DEVICE) => {
                    // Different filesystems: copy, then delete the source.
                    match copy_tree(&from, &to).and_then(|_| fs::remove_dir_all(&from)) {
                        Ok(()) => {}
                        Err(e) => out!(self, "mv: {}: {}\n", s, msg(e)),
                    }
                }
                Err(e) => out!(self, "mv: {}: {}\n", s, msg(e)),
            }
        }
    }

    fn cp(&mut self, args: &[&str]) {
        let (f, ops) = flags(args);
        let Some((dst, srcs)) = ops.split_last().filter(|(_, s)| !s.is_empty()) else {
            return out!(self, "usage: cp [-r] <src>... <dst>\n");
        };
        let rec = f.contains(&'r') || f.contains(&'R');
        for s in srcs {
            let (from, to) = (self.abs(s), self.target(s, dst));
            let r = match fs::metadata(&from) {
                Ok(m) if m.is_dir() && !rec => Err(Error::IS_DIR),
                Ok(_) => copy_tree(&from, &to),
                Err(e) => Err(e),
            };
            match r {
                Ok(()) => {}
                Err(Error::IS_DIR) => out!(self, "cp: {}: is a directory (use -r)\n", s),
                Err(e) => out!(self, "cp: {}: {}\n", s, msg(e)),
            }
        }
    }

    fn touch(&mut self, args: &[&str]) {
        for a in args {
            let p = self.abs(a);
            let r = File::options()
                .write(true)
                .create(true)
                .open(&p)
                .and_then(|f| f.touch());
            if let Err(e) = r {
                out!(self, "touch: {}: {}\n", a, msg(e));
            }
        }
    }

    fn df(&mut self, args: &[&str]) {
        let mut paths: Vec<String> = args.iter().map(|a| self.abs(a)).collect();
        if paths.is_empty() {
            paths.push(String::from("/"));
            if fs::exists("/data") {
                paths.push(String::from("/data"));
            }
        }
        out!(
            self,
            "{:<16} {:>9} {:>9} {:>9} {:>4}  mounted on\n",
            "filesystem",
            "size",
            "used",
            "avail",
            "use%"
        );
        for p in paths {
            match fs::statfs(&p) {
                Ok(s) => {
                    let used = s.total_bytes() - s.free_bytes();
                    let pct = (used * 100).checked_div(s.total_bytes()).unwrap_or(0);
                    let flags = match (s.has_errors(), s.read_only()) {
                        (true, _) => " (errors, read-only)",
                        (false, true) => " (read-only)",
                        _ => "",
                    };
                    out!(
                        self,
                        "{:<16} {:>9} {:>9} {:>9} {:>3}%  {}{}\n",
                        s.name,
                        human(s.total_bytes()),
                        human(used),
                        human(s.avail_bytes()),
                        pct,
                        p,
                        flags
                    );
                }
                Err(e) => out!(self, "df: {}: {}\n", p, msg(e)),
            }
        }
    }

    fn stat(&mut self, args: &[&str]) {
        for a in args {
            match fs::metadata(&self.abs(a)) {
                Ok(m) => out!(
                    self,
                    "{}: {}, {} {}, {} allocated, inode {}, mode {:o}, links {}{}\n  \
                     modified {}  created {}  filesystem {}\n",
                    a,
                    if m.is_dir() { "directory" } else { "file" },
                    m.size,
                    if m.is_dir() { "entries" } else { "bytes" },
                    human(m.alloc_bytes),
                    m.ino,
                    m.mode,
                    m.nlink,
                    if m.read_only() { ", read-only" } else { "" },
                    time_str(m.mtime).trim_end(),
                    time_str(m.crtime).trim_end(),
                    m.fs_id
                ),
                Err(e) => out!(self, "stat: {}: {}\n", a, msg(e)),
            }
        }
    }
}

/// Copies a file or (recursively) a directory.
fn copy_tree(from: &str, to: &str) -> vibe_rt::Result<()> {
    if !fs::metadata(from)?.is_dir() {
        return fs::copy(from, to).map(drop);
    }
    if to.starts_with(from) && to.as_bytes().get(from.len()) == Some(&b'/') {
        return Err(Error::INVALID); // into itself
    }
    match fs::create_dir(to) {
        Ok(()) | Err(Error::ALREADY_EXISTS) => {}
        Err(e) => return Err(e),
    }
    let ents: Vec<fs::DirEntry> = fs::read_dir(from)?.collect::<vibe_rt::Result<_>>()?;
    for e in ents {
        copy_tree(&path::join(from, &e.name), &path::join(to, &e.name))?;
    }
    Ok(())
}
