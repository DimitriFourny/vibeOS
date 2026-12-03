//! Word expansion: parameters, `$?`, positional parameters, `${...}` forms, command
//! substitution, arithmetic, and the one splitting rule.
//!
//! **Splitting.** Variables and parameters are never split: `$x` is one word whatever it
//! holds, and an unquoted one that is empty (or unset) vanishes. `$@` makes one word per
//! argument. An **unquoted** `$(...)` is split into words at spaces, tabs and newlines (runs of
//! them; none at the ends), so `for f in $(find . -name '*.rs')` sees each name;
//! `"$(...)"` is one word. Text next to a split substitution joins its first and last word
//! (`a$(echo 'b c')d` is `ab`, `cd`). Output that is empty or only blanks makes no word. A
//! substitution's trailing newlines are removed first (quoted or not). Where one word is needed
//! (an assignment, a redirection, `case`), nothing is split.
//!
//! **Patterns.** Only text written unquoted in the command is a filename pattern (`*`, `?`,
//! `[...]`): what a variable, a parameter or a substitution produces never is, quoted or not.
//! The same holds for the patterns of `case` and `${NAME#pattern}`.
//!
//! **Errors** ([`ExpError`]): `${NAME:?}`, arithmetic, a substitution that failed, an
//! assignment the shell refuses. The shell stops the command (and a script).
//!
//! Pure: variables, assignments and running substitutions go through [`Env`], which the
//! shell implements (and the tests fake).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::glob;
use crate::syntax::{Anchor, List, Param, ParamName, ParamOp, Part, Word};

/// Why an expansion failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExpError {
    /// A message for the user.
    Msg(String),
    /// An arithmetic error (a value that is not a number, division by zero...): it ends the
    /// script in `$((...))` like [`ExpError::Msg`], but only fails `((...))` and `[[ ]]`.
    Arith(String),
    /// Stopped without a message (Ctrl-C, or an error already reported).
    Abort,
}

impl ExpError {
    pub fn msg(m: &str) -> ExpError {
        ExpError::Msg(String::from(m))
    }
}

/// What expansion needs from the shell.
pub trait Env {
    /// A variable's value.
    fn var(&mut self, name: &str) -> Option<&str>;
    /// `${NAME:=word}` and arithmetic assignments.
    fn set_var(&mut self, name: &str, value: &str) -> Result<(), ExpError>;
    /// `$?`.
    fn status(&self) -> i32;
    /// `$0` then the arguments.
    fn params(&self) -> &[String];
    /// `$$`.
    fn pid(&self) -> u64 {
        0
    }
    /// `$!`.
    fn last_job(&self) -> Option<u64> {
        None
    }
    /// Runs a command substitution: its output, whole (trailing newlines are removed here).
    fn subst(&mut self, body: &List) -> Result<String, ExpError>;
    /// `set -u`: expanding an unset variable or parameter is an error.
    fn nounset(&self) -> bool {
        false
    }
}

fn unbound(name: &str) -> ExpError {
    ExpError::Msg(format!("{name}: unbound variable"))
}

/// A word after expansion.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Expanded {
    pub text: String,
    /// Set when the word holds an unquoted `*`, `?` or `[...]` (see [`crate::glob`]): the text
    /// with everything else escaped by `\`.
    pub pattern: Option<String>,
    /// Nothing quoted and it expanded to nothing (an unset `$X`): no word at all.
    pub vanishes: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// One word (`$@` joined, nothing split).
    One,
    /// Command arguments: `$@` and unquoted substitutions make several words.
    Fields,
    /// A pattern (`case`, `${x#...}`): the pattern text is always wanted.
    Pattern,
}

/// Most bytes one command's words may expand to (all its words together): a short script
/// must not be able to ask for gigabytes (`echo $x$x$x...` with a large `x`).
pub const EXPAND_MAX: usize = 16 << 20;

fn too_long() -> ExpError {
    ExpError::Msg(format!("expansion longer than {} MiB", EXPAND_MAX >> 20))
}

/// One word being built.
#[derive(Default)]
struct B {
    text: String,
    /// Byte ranges of `text` written unquoted in the command (where `*?[` are special).
    active: Vec<(usize, usize)>,
    /// An active range may hold a wildcard.
    glob: bool,
    quoted: bool,
    /// Bytes made so far by this expansion (all its words), and whether that passed
    /// [`EXPAND_MAX`] (then nothing more is added and the expansion fails).
    total: usize,
    over: bool,
}

impl B {
    /// Whether `n` more bytes may be added (counted when they may).
    fn room(&mut self, n: usize) -> bool {
        match self.total.checked_add(n).filter(|&t| t <= EXPAND_MAX) {
            Some(t) => {
                self.total = t;
                true
            }
            None => {
                self.over = true;
                false
            }
        }
    }

    /// The word so far, finished; the next one starts empty (the count goes on).
    fn split_off(&mut self, mode: Mode) -> Expanded {
        let (total, over) = (self.total, self.over);
        let w = core::mem::take(self).finish(mode);
        self.total = total;
        self.over = over;
        w
    }

    fn lit(&mut self, t: &str, quoted: bool) {
        if !self.room(t.len()) {
            return;
        }
        self.quoted |= quoted;
        if quoted {
            self.text.push_str(t);
            return;
        }
        let s = self.text.len();
        self.text.push_str(t);
        self.active.push((s, self.text.len()));
        self.glob |= t.contains(['*', '?']) || t.find('[').is_some_and(|i| t[i..].contains(']'));
    }

    /// A value is never a pattern.
    fn value(&mut self, v: &str, quoted: bool) {
        self.quoted |= quoted;
        if self.room(v.len()) {
            self.text.push_str(v);
        }
    }

    fn number(&mut self, n: i64) {
        if self.room(20) {
            push_i64(&mut self.text, n);
        }
    }

    fn joined(&mut self, args: &[String], quoted: bool) {
        self.quoted |= quoted;
        let n = args
            .iter()
            .fold(0usize, |s, a| s.saturating_add(a.len() + 1));
        if !self.room(n) {
            return;
        }
        for (i, a) in args.iter().enumerate() {
            if i > 0 {
                self.text.push(' ');
            }
            self.text.push_str(a);
        }
    }

    fn pattern(&self) -> String {
        let mut p = String::with_capacity(self.text.len() + 4);
        let mut at = 0;
        let escape = |s: &str, p: &mut String| {
            for c in s.chars() {
                if matches!(c, '*' | '?' | '\\' | '[') {
                    p.push('\\');
                }
                p.push(c);
            }
        };
        for &(s, e) in &self.active {
            escape(&self.text[at..s], &mut p);
            for c in self.text[s..e].chars() {
                if c == '\\' {
                    p.push('\\');
                }
                p.push(c);
            }
            at = e;
        }
        escape(&self.text[at..], &mut p);
        p
    }

    fn finish(self, mode: Mode) -> Expanded {
        let pattern = match mode {
            Mode::Pattern => Some(self.pattern()),
            _ if self.glob => Some(self.pattern()).filter(|p| glob::has_wildcards(p)),
            _ => None,
        };
        Expanded {
            vanishes: !self.quoted && self.text.is_empty(),
            pattern,
            text: self.text,
        }
    }
}

/// `n` in decimal (no formatting machinery: this is on the shell's hot path).
pub fn push_i64(s: &mut String, n: i64) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    let mut v = n.unsigned_abs();
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    if n < 0 {
        s.push('-');
    }
    for &b in &buf[i..] {
        s.push(b as char);
    }
}

/// Expands `w` into one word.
pub fn expand_word(w: &Word, env: &mut dyn Env) -> Result<Expanded, ExpError> {
    let mut out = Vec::new();
    let mut b = B::default();
    parts(&mut b, &w.parts, env, Mode::One, &mut out)?;
    if b.over {
        return Err(too_long());
    }
    Ok(b.finish(Mode::One))
}

/// Expands `w` as command arguments: pushes zero or more words to `out` (vanishing ones
/// included; the caller drops them).
pub fn expand_fields(w: &Word, env: &mut dyn Env, out: &mut Vec<Expanded>) -> Result<(), ExpError> {
    expand_fields_in(w, env, out, &mut 0)
}

/// [`expand_fields`] for one of a command's words: `used` counts the bytes its words made
/// so far, against [`EXPAND_MAX`].
pub fn expand_fields_in(
    w: &Word,
    env: &mut dyn Env,
    out: &mut Vec<Expanded>,
    used: &mut usize,
) -> Result<(), ExpError> {
    let mut b = B {
        total: *used,
        ..B::default()
    };
    parts(&mut b, &w.parts, env, Mode::Fields, out)?;
    if b.over {
        return Err(too_long());
    }
    *used = b.total;
    out.push(b.finish(Mode::Fields));
    Ok(())
}

/// Expands `w` as a pattern (for [`crate::glob`]): quoted text and values escaped.
pub fn expand_pattern(w: &Word, env: &mut dyn Env) -> Result<String, ExpError> {
    let mut out = Vec::new();
    let mut b = B::default();
    parts(&mut b, &w.parts, env, Mode::Pattern, &mut out)?;
    if b.over {
        return Err(too_long());
    }
    Ok(b.pattern())
}

fn parts(
    b: &mut B,
    ps: &[Part],
    env: &mut dyn Env,
    mode: Mode,
    out: &mut Vec<Expanded>,
) -> Result<(), ExpError> {
    for p in ps {
        match p {
            Part::Lit { text, quoted } => b.lit(text, *quoted),
            Part::Var { name, quoted } => {
                let strict = env.nounset();
                match env.var(name) {
                    Some(v) => b.value(v, *quoted),
                    None if strict => return Err(unbound(name)),
                    None => b.value("", *quoted),
                }
            }
            Part::Status => b.number(env.status() as i64),
            Part::Arg { n, quoted } => match env.params().get(*n) {
                Some(v) => b.value(v, *quoted),
                None if env.nounset() => return Err(unbound(&format!("${n}"))),
                None => b.value("", *quoted),
            },
            Part::ArgCount => b.number(env.params().len().saturating_sub(1) as i64),
            Part::Args { quoted } if mode == Mode::Fields => {
                let params = env.params();
                let args = params.get(1..).unwrap_or_default();
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        out.push(b.split_off(mode));
                    }
                    // Quoted, present even when empty: "exactly as given"; unquoted, an
                    // empty one vanishes like an empty variable.
                    b.value(a, *quoted);
                }
            }
            Part::Args { .. } => b.joined(env.params().get(1..).unwrap_or_default(), false),
            Part::ArgsJoined { quoted } => {
                b.joined(env.params().get(1..).unwrap_or_default(), *quoted)
            }
            Part::Pid => b.number(env.pid() as i64),
            Part::Home => {
                let h = env.var("HOME").map(String::from).unwrap_or_default();
                b.value(&h, true);
            }
            Part::LastJob => match env.last_job() {
                Some(p) => b.number(p as i64),
                None => b.value("", false),
            },
            Part::Param(p) => param(b, p, env, mode, out)?,
            Part::Subst { body, quoted } => {
                let mut t = env.subst(body)?;
                while t.ends_with('\n') {
                    t.pop();
                }
                if !*quoted && mode == Mode::Fields {
                    split(b, &t, mode, out);
                } else {
                    b.value(&t, *quoted);
                }
            }
            Part::Arith { expr, .. } => {
                let n = expr.eval(env)?;
                b.number(n);
            }
        }
    }
    Ok(())
}

/// An unquoted substitution's text as words: blanks separate, the first piece joins what
/// came before, the last what comes after.
fn split(b: &mut B, t: &str, mode: Mode, out: &mut Vec<Expanded>) {
    for (i, piece) in t.split([' ', '\t', '\n']).enumerate() {
        if i > 0 {
            let w = b.split_off(mode);
            if !w.vanishes {
                out.push(w);
            }
        }
        if !piece.is_empty() {
            b.value(piece, false);
        }
    }
}

fn param(
    b: &mut B,
    p: &Param,
    env: &mut dyn Env,
    mode: Mode,
    out: &mut Vec<Expanded>,
) -> Result<(), ExpError> {
    let name = match &p.name {
        ParamName::Var(n) => n.clone(),
        ParamName::Arg(n) => format!("{n}"),
        ParamName::All(j) => String::from(if *j { "*" } else { "@" }),
    };
    if let ParamName::All(joined) = p.name {
        return all_param(b, p, joined, &name, env, mode, out);
    }
    let val: Option<String> = match &p.name {
        ParamName::Var(n) => env.var(n).map(String::from),
        ParamName::Arg(n) => env.params().get(*n).cloned(),
        ParamName::All(_) => None,
    };
    let set = match &val {
        Some(v) => !p.null || !v.is_empty(),
        None => false,
    };
    if val.is_none()
        && env.nounset()
        && !matches!(
            p.op,
            ParamOp::Default | ParamOp::Assign | ParamOp::Alternate | ParamOp::Error
        )
    {
        let n = if let ParamName::Arg(_) = p.name {
            format!("${name}")
        } else {
            name
        };
        return Err(unbound(&n));
    }
    let v = val.as_deref().unwrap_or("");
    match p.op {
        ParamOp::Length => b.number(v.chars().count() as i64),
        ParamOp::Default | ParamOp::Alternate => {
            b.quoted |= p.quoted;
            let use_word = (p.op == ParamOp::Default) != set;
            match (p.op, use_word) {
                (_, true) => parts(b, &p.word.parts, env, mode, out)?,
                (ParamOp::Default, false) => b.value(v, p.quoted),
                _ => {}
            }
        }
        ParamOp::Assign => {
            if set {
                b.value(v, p.quoted);
            } else {
                let w = expand_word(&p.word, env)?.text;
                match &p.name {
                    ParamName::Var(n) => env.set_var(n, &w)?,
                    _ => return Err(ExpError::Msg(format!("${name}: cannot assign this way"))),
                }
                b.value(&w, p.quoted);
            }
        }
        ParamOp::Error => {
            if set {
                b.value(v, p.quoted);
            } else {
                return Err(param_error(p, &name, env));
            }
        }
        _ => {
            let t = transform(v, p, env)?;
            b.value(&t, p.quoted);
        }
    }
    Ok(())
}

/// `${NAME?word}`'s error.
fn param_error(p: &Param, name: &str, env: &mut dyn Env) -> ExpError {
    let m = match expand_word(&p.word, env) {
        Ok(e) => e.text,
        Err(e) => return e,
    };
    let m = if !m.is_empty() {
        m
    } else if p.null {
        String::from("parameter is empty or not set")
    } else {
        String::from("parameter not set")
    };
    ExpError::Msg(format!("{name}: {m}"))
}

/// The operators that change a value: `#`, `%`, `/`, `^`, `,`, `:off:len`.
fn transform(v: &str, p: &Param, env: &mut dyn Env) -> Result<String, ExpError> {
    Ok(match p.op {
        ParamOp::Prefix { longest } => {
            let pat = expand_pattern(&p.word, env)?;
            let cut = glob::prefix(&pat, v, longest).unwrap_or(0);
            String::from(&v[cut..])
        }
        ParamOp::Suffix { longest } => {
            let pat = expand_pattern(&p.word, env)?;
            let cut = glob::suffix(&pat, v, longest).unwrap_or(v.len());
            String::from(&v[..cut])
        }
        ParamOp::Replace { all, anchor } => {
            let pat = expand_pattern(&p.word, env)?;
            let rep = expand_word(&p.rep, env)?.text;
            try_replace(v, &pat, &rep, all, anchor).ok_or_else(too_long)?
        }
        ParamOp::Case { upper, all } => {
            let mut t = String::with_capacity(v.len());
            for (i, c) in v.chars().enumerate() {
                match (i == 0 || all, upper) {
                    (true, true) => t.extend(c.to_uppercase()),
                    (true, false) => t.extend(c.to_lowercase()),
                    _ => t.push(c),
                }
            }
            t
        }
        ParamOp::Slice => {
            let (off, len) = slice_bounds(p, env)?;
            String::from(slice(v, off, len))
        }
        _ => String::from(v),
    })
}

fn slice_bounds(p: &Param, env: &mut dyn Env) -> Result<(i64, Option<i64>), ExpError> {
    let Some(sl) = &p.slice else {
        return Err(ExpError::msg("bad ${...} substitution"));
    };
    let off = sl.0.eval(env)?;
    let len = match &sl.1 {
        Some(l) => Some(l.eval(env)?),
        None => None,
    };
    Ok((off, len))
}

/// `${@...}`, `${*...}`: the operator applies to the arguments as a list (`-`, `+`, `?`,
/// `:off:len`: `${@:2}` is the arguments from the second, `${@:0}` starts with `$0`) or to
/// each of them (`#`, `%`, `/`, `^`, `,`). `@` keeps them separate words where words are
/// made, `*` joins them.
fn all_param(
    b: &mut B,
    p: &Param,
    joined: bool,
    name: &str,
    env: &mut dyn Env,
    mode: Mode,
    out: &mut Vec<Expanded>,
) -> Result<(), ExpError> {
    let params = env.params();
    let args: Vec<String> = params.get(1..).unwrap_or_default().to_vec();
    let set = if p.null {
        args.iter().any(|a| !a.is_empty())
    } else {
        !args.is_empty()
    };
    let list = match p.op {
        ParamOp::Length => {
            b.number(args.len() as i64);
            return Ok(());
        }
        ParamOp::Default | ParamOp::Alternate => {
            if (p.op == ParamOp::Default) != set {
                b.quoted |= p.quoted;
                return parts(b, &p.word.parts, env, mode, out);
            }
            if p.op == ParamOp::Alternate {
                return Ok(());
            }
            args
        }
        ParamOp::Assign => return Err(ExpError::Msg(format!("${name}: cannot assign this way"))),
        ParamOp::Error if !set => return Err(param_error(p, name, env)),
        ParamOp::Error => args,
        ParamOp::Slice => {
            let all: Vec<String> = env.params().to_vec();
            let (off, len) = slice_bounds(p, env)?;
            let n = args.len() as i64;
            let start = if off < 0 { n + 1 + off } else { off };
            if start < 0 || start > n {
                Vec::new()
            } else {
                let end = match len {
                    None => n + 1,
                    Some(l) if l < 0 => {
                        return Err(ExpError::Msg(format!("${name}: length {l} < 0")));
                    }
                    Some(l) => start.saturating_add(l).min(n + 1),
                };
                all[start as usize..end as usize].to_vec()
            }
        }
        _ => {
            let mut l = Vec::with_capacity(args.len());
            for a in &args {
                l.push(transform(a, p, env)?);
            }
            l
        }
    };
    if mode == Mode::Fields && !joined {
        for (i, a) in list.iter().enumerate() {
            if i > 0 {
                out.push(b.split_off(mode));
            }
            // Like `$@`: quoted, every element is a word; unquoted, an empty one vanishes.
            b.value(a, p.quoted);
        }
    } else {
        b.joined(&list, p.quoted);
    }
    Ok(())
}

/// `${v:off:len}` in characters (bash's rules for negative numbers; out of range: empty).
pub fn slice(v: &str, off: i64, len: Option<i64>) -> &str {
    let n = v.chars().count() as i64;
    let start = if off < 0 { n + off } else { off };
    if start < 0 || start > n {
        return "";
    }
    let end = match len {
        None => n,
        Some(l) if l < 0 => n + l,
        Some(l) => start.saturating_add(l).min(n),
    };
    if end <= start {
        return "";
    }
    let at = |k: i64| v.char_indices().nth(k as usize).map_or(v.len(), |(i, _)| i);
    &v[at(start)..at(end)]
}

/// `${v/pat/rep}` and its forms: the longest match at the leftmost place (every place when
/// `all`); an empty match replaces nothing.
pub fn replace(v: &str, pat: &str, rep: &str, all: bool, anchor: Anchor) -> String {
    try_replace(v, pat, rep, all, anchor).unwrap_or_default()
}

/// [`replace`], `None` when the result would pass [`EXPAND_MAX`] (`${x//?/$y}` with large
/// values multiplies them).
pub fn try_replace(v: &str, pat: &str, rep: &str, all: bool, anchor: Anchor) -> Option<String> {
    if pat.is_empty() {
        return Some(String::from(v));
    }
    Some(match anchor {
        Anchor::Start => match glob::prefix(pat, v, true) {
            Some(n) if n > 0 => [rep, &v[n..]].concat(),
            _ => String::from(v),
        },
        Anchor::End => match glob::suffix(pat, v, true) {
            Some(n) if n < v.len() => [&v[..n], rep].concat(),
            _ => String::from(v),
        },
        Anchor::Any if !glob::has_wildcards(pat) => {
            let lit = glob::unescape(pat);
            let n = if all { v.matches(&lit).count() } else { 1 };
            if rep.len() > lit.len()
                && n.saturating_mul(rep.len() - lit.len())
                    .saturating_add(v.len())
                    > EXPAND_MAX
            {
                return None;
            }
            if all {
                v.replace(&lit, rep)
            } else {
                v.replacen(&lit, rep, 1)
            }
        }
        Anchor::Any => {
            let p = glob::Pattern::new(pat);
            let mut out = String::with_capacity(v.len());
            let mut i = 0;
            while let Some((a, b)) = p.find(v, i) {
                if out.len() + (a - i) + rep.len() > EXPAND_MAX {
                    return None;
                }
                out.push_str(&v[i..a]);
                out.push_str(rep);
                i = b;
                if !all {
                    break;
                }
            }
            out.push_str(&v[i..]);
            out
        }
    })
}

/// The environment of the old closure-based API: no substitutions, no assignments.
struct Simple<'a> {
    look: &'a mut dyn FnMut(&str) -> Option<String>,
    status: i32,
    params: &'a [String],
    tmp: Option<String>,
}

impl Env for Simple<'_> {
    fn var(&mut self, name: &str) -> Option<&str> {
        self.tmp = (self.look)(name);
        self.tmp.as_deref()
    }
    fn set_var(&mut self, _: &str, _: &str) -> Result<(), ExpError> {
        Ok(())
    }
    fn status(&self) -> i32 {
        self.status
    }
    fn params(&self) -> &[String] {
        self.params
    }
    fn subst(&mut self, _: &List) -> Result<String, ExpError> {
        Ok(String::new())
    }
}

impl Word {
    /// Expands variables (`lookup`), `$?` (`status`) and the positional parameters
    /// (`params`: `$0` first) into one word; substitutions are empty. See [`expand_word`].
    pub fn expand(
        &self,
        lookup: &mut dyn FnMut(&str) -> Option<String>,
        status: i32,
        params: &[String],
    ) -> Expanded {
        let mut env = Simple {
            look: lookup,
            status,
            params,
            tmp: None,
        };
        expand_word(self, &mut env).unwrap_or_default()
    }

    /// Like [`Word::expand`], but `$@` makes one word per argument: pushes zero or more
    /// words to `out` (vanishing ones included; the caller drops them).
    pub fn fields(
        &self,
        lookup: &mut dyn FnMut(&str) -> Option<String>,
        status: i32,
        params: &[String],
        out: &mut Vec<Expanded>,
    ) {
        let mut env = Simple {
            look: lookup,
            status,
            params,
            tmp: None,
        };
        let _ = expand_fields(self, &mut env, out);
    }
}
