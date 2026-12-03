//! `test EXPRESSION` and `[ EXPRESSION ]` (POSIX), pure: files are looked at through a
//! callback.
//!
//! * Strings: `-z S`, `-n S`, `S` (not empty), `S1 = S2` (also `==`), `S1 != S2`,
//!   `S1 < S2`, `S1 > S2` (byte order).
//! * Integers: `-eq -ne -lt -le -gt -ge` (64-bit; blanks around a number are fine, anything
//!   else is an error).
//! * Files: `-e` exists, `-f` regular file, `-d` directory, `-s` not empty; `-r -w -x` are
//!   "exists" (vibeOS has no permission bits).
//! * `! E`, `E1 -a E2`, `E1 -o E2` (`-a` binds tighter), `( E )`.
//!
//! With up to four arguments the POSIX rules by count apply (so `[ -n ]` and `[ = ]` test a
//! string); past that, a precedence parser. The result is the status: 0 true, 1 false, 2 for
//! an error (with a message).
//!
//! `[[ EXPRESSION ]]` ([`double`]): the same tests, with `&&`, `||`, `!`, `( )`, and `==`/`=`/
//! `!=` matching the right side as a pattern (`*`, `?`, `[...]` written unquoted in it; what a
//! variable or a substitution produces stays literal, as everywhere in this shell). Words are
//! expanded as they are needed (`&&`/`||` skip what they do not need), never split nor matched
//! against files. `-eq`... take arithmetic expressions (bash: `[[ $n -eq 0 ]]` with `n` empty
//! is true). No `-a`/`-o`, no `=~`.

use alloc::format;
use alloc::string::String;

/// What `stat` says about a path: `None` if it does not exist, else (is a directory, size).
pub type Stat<'a> = dyn FnMut(&str) -> Option<(bool, u64)> + 'a;

/// Evaluates `args` (without the `[` and `]`).
pub fn test(args: &[&str], stat: &mut Stat) -> Result<bool, String> {
    let mut t = T {
        a: args,
        i: 0,
        depth: 0,
    };
    match args.len() {
        0 => Ok(false),
        1 => Ok(!args[0].is_empty()),
        2 => {
            if args[0] == "!" {
                Ok(args[1].is_empty())
            } else if is_unary(args[0]) {
                t.unary(args[0], args[1], stat)
            } else {
                Err(format!("{}: unary operator expected", args[0]))
            }
        }
        3 => {
            if is_binary(args[1]) {
                t.binary(args[0], args[1], args[2])
            } else if args[0] == "!" {
                test(&args[1..], stat).map(|v| !v)
            } else if args[0] == "(" && args[2] == ")" {
                Ok(!args[1].is_empty())
            } else {
                Err(format!("{}: binary operator expected", args[1]))
            }
        }
        4 if args[0] == "!" => test(&args[1..], stat).map(|v| !v),
        4 if args[0] == "(" && args[3] == ")" => test(&args[1..3], stat),
        _ => {
            let v = t.or(stat)?;
            match t.a.get(t.i) {
                None => Ok(v),
                Some(x) => Err(format!("{x}: unexpected argument")),
            }
        }
    }
}

/// What `[[ ... ]]` asks the shell for, as it evaluates (so `&&` and `||` skip expanding what
/// they do not need).
pub trait Double {
    /// Word `k` expanded: its text, and with `pattern` (the right side of `==`, `=`, `!=`) the
    /// pattern as well (see [`crate::glob`]). `None`: the expansion failed and the shell said
    /// why.
    fn word(&mut self, k: usize, pattern: bool) -> Option<(String, Option<String>)>;
    /// What `stat` says about a path: `None` if it does not exist, else (is a directory, size).
    fn stat(&mut self, path: &str) -> Option<(bool, u64)>;
    /// An operand of `-eq -ne -lt -le -gt -ge`, evaluated as an arithmetic expression (empty is
    /// 0, a name is a variable). `Err(None)`: the shell already said why.
    fn number(&mut self, text: &str) -> Result<i64, Option<String>>;
}

/// The words that are operators in `[[ ... ]]` when written unquoted.
pub fn is_double_op(w: &str) -> bool {
    matches!(w, "&&" | "||" | "!" | "(" | ")")
        || (is_unary(w) || is_binary(w)) && !matches!(w, "-a" | "-o")
}

/// Evaluates `[[ words ]]`: `ops[k]` is word `k`'s text when it is written as an operator
/// (unquoted, [`is_double_op`], and not the right side of `==`/`=`/`!=`). `Err(None)`: an
/// expansion failed (already reported).
pub fn double(ops: &[Option<&str>], env: &mut dyn Double) -> Result<bool, Option<String>> {
    let mut d = D {
        a: ops,
        i: 0,
        depth: 0,
        live: true,
    };
    let v = d.or(env)?;
    match d.i < ops.len() {
        false => Ok(v),
        true => {
            let w = match ops[d.i] {
                Some(t) => String::from(t),
                None => env.word(d.i, false).ok_or(None)?.0,
            };
            Err(Some(format!("{w}: unexpected word")))
        }
    }
}

struct D<'a> {
    a: &'a [Option<&'a str>],
    i: usize,
    depth: usize,
    /// Evaluating (else only parsing: the other side of `&&`/`||` decided).
    live: bool,
}

type DResult<T> = Result<T, Option<String>>;

impl D<'_> {
    fn is(&self, k: usize, op: &str) -> bool {
        self.a.get(k).is_some_and(|x| *x == Some(op))
    }

    fn text(&self, k: usize, env: &mut dyn Double) -> DResult<String> {
        if !self.live {
            return Ok(String::new());
        }
        match self.a[k] {
            Some(t) => Ok(String::from(t)),
            None => Ok(env.word(k, false).ok_or(None)?.0),
        }
    }

    /// `f` evaluated only if `live` (else parsed).
    fn side(
        &mut self,
        live: bool,
        env: &mut dyn Double,
        f: fn(&mut Self, &mut dyn Double) -> DResult<bool>,
    ) -> DResult<bool> {
        let saved = self.live;
        self.live = saved && live;
        let r = f(self, env);
        self.live = saved;
        r
    }

    fn or(&mut self, env: &mut dyn Double) -> DResult<bool> {
        let mut v = self.and(env)?;
        while self.is(self.i, "||") {
            self.i += 1;
            let r = self.side(!v, env, Self::and)?;
            v = v || r;
        }
        Ok(v)
    }

    fn and(&mut self, env: &mut dyn Double) -> DResult<bool> {
        let mut v = self.not(env)?;
        while self.is(self.i, "&&") {
            self.i += 1;
            let r = self.side(v, env, Self::not)?;
            v = v && r;
        }
        Ok(v)
    }

    fn not(&mut self, env: &mut dyn Double) -> DResult<bool> {
        let mut neg = false;
        while self.is(self.i, "!") {
            self.i += 1;
            neg = !neg;
        }
        self.primary(env).map(|v| v != neg)
    }

    fn primary(&mut self, env: &mut dyn Double) -> DResult<bool> {
        let Some(&x) = self.a.get(self.i) else {
            return Err(Some(String::from("expression expected")));
        };
        if self.is(self.i, "(") {
            self.i += 1;
            self.depth += 1;
            if self.depth > DEPTH_MAX {
                return Err(Some(String::from("too many '('")));
            }
            let v = self.or(env)?;
            self.depth -= 1;
            if !self.is(self.i, ")") {
                return Err(Some(String::from("')' expected")));
            }
            self.i += 1;
            return Ok(v);
        }
        let ends = |d: &Self, k: usize| {
            d.a.get(k).is_none() || d.is(k, "&&") || d.is(k, "||") || d.is(k, ")")
        };
        if let Some(op) = x
            && is_unary(op)
            && !ends(self, self.i + 1)
        {
            let arg = self.text(self.i + 1, env)?;
            self.i += 2;
            if !self.live {
                return Ok(false);
            }
            let mut stat = |p: &str| env.stat(p);
            let mut t = T {
                a: &[],
                i: 0,
                depth: 0,
            };
            return t.unary(op, &arg, &mut stat).map_err(Some);
        }
        if let (Some(Some(op)), Some(_)) = (self.a.get(self.i + 1), self.a.get(self.i + 2))
            && is_binary(op)
            && !matches!(*op, "-a" | "-o")
        {
            let k = self.i;
            self.i += 3;
            if !self.live {
                return Ok(false);
            }
            let left = self.text(k, env)?;
            let pattern = matches!(*op, "==" | "=" | "!=");
            let (right, pat) = match self.a[k + 2] {
                Some(t) => (String::from(t), None),
                None => env.word(k + 2, pattern).ok_or(None)?,
            };
            return match (*op, pat) {
                ("==" | "=", Some(p)) => Ok(crate::glob::matches_name(&p, &left)),
                ("!=", Some(p)) => Ok(!crate::glob::matches_name(&p, &left)),
                ("-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge", _) => {
                    let (a, b) = (env.number(&left)?, env.number(&right)?);
                    Ok(compare(op, a, b))
                }
                _ => {
                    let mut t = T {
                        a: &[],
                        i: 0,
                        depth: 0,
                    };
                    t.binary(&left, op, &right).map_err(Some)
                }
            };
        }
        if !matches!(x, Some("&&" | "||" | ")")) {
            let t = self.text(self.i, env)?;
            self.i += 1;
            return Ok(!t.is_empty());
        }
        Err(Some(format!("{}: unexpected", x.unwrap_or(""))))
    }
}

fn compare(op: &str, x: i64, y: i64) -> bool {
    match op {
        "-eq" => x == y,
        "-ne" => x != y,
        "-lt" => x < y,
        "-le" => x <= y,
        "-gt" => x > y,
        _ => x >= y,
    }
}

fn is_unary(op: &str) -> bool {
    matches!(
        op,
        "-z" | "-n" | "-e" | "-f" | "-d" | "-s" | "-r" | "-w" | "-x"
    )
}

fn is_binary(op: &str) -> bool {
    matches!(
        op,
        "=" | "==" | "!=" | "<" | ">" | "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge" | "-a" | "-o"
    )
}

/// A `test` integer: blanks around it, an optional sign, decimal digits.
pub fn integer(s: &str) -> Result<i64, String> {
    s.trim_matches([' ', '\t'])
        .parse::<i64>()
        .map_err(|_| format!("{s}: integer expected"))
}

/// Deepest `( ... )` nesting.
const DEPTH_MAX: usize = 64;

struct T<'a> {
    a: &'a [&'a str],
    i: usize,
    depth: usize,
}

impl<'a> T<'a> {
    fn unary(&mut self, op: &str, x: &str, stat: &mut Stat) -> Result<bool, String> {
        Ok(match op {
            "-z" => x.is_empty(),
            "-n" => !x.is_empty(),
            _ => {
                let s = stat(x);
                match op {
                    "-f" => s.is_some_and(|(d, _)| !d),
                    "-d" => s.is_some_and(|(d, _)| d),
                    "-s" => s.is_some_and(|(_, n)| n > 0),
                    _ => s.is_some(),
                }
            }
        })
    }

    fn binary(&mut self, a: &str, op: &str, b: &str) -> Result<bool, String> {
        Ok(match op {
            "=" | "==" => a == b,
            "!=" => a != b,
            "<" => a < b,
            ">" => a > b,
            "-a" => !a.is_empty() && !b.is_empty(),
            "-o" => !a.is_empty() || !b.is_empty(),
            _ => {
                let (x, y) = (integer(a)?, integer(b)?);
                compare(op, x, y)
            }
        })
    }

    fn peek(&self) -> Option<&'a str> {
        self.a.get(self.i).copied()
    }

    fn or(&mut self, stat: &mut Stat) -> Result<bool, String> {
        let mut v = self.and(stat)?;
        while self.peek() == Some("-o") {
            self.i += 1;
            let r = self.and(stat)?;
            v = v || r;
        }
        Ok(v)
    }

    fn and(&mut self, stat: &mut Stat) -> Result<bool, String> {
        let mut v = self.not(stat)?;
        while self.peek() == Some("-a") {
            self.i += 1;
            let r = self.not(stat)?;
            v = v && r;
        }
        Ok(v)
    }

    fn not(&mut self, stat: &mut Stat) -> Result<bool, String> {
        let mut neg = false;
        while self.peek() == Some("!") {
            self.i += 1;
            neg = !neg;
        }
        self.primary(stat).map(|v| v != neg)
    }

    fn primary(&mut self, stat: &mut Stat) -> Result<bool, String> {
        let Some(x) = self.peek() else {
            return Err(String::from("argument expected"));
        };
        if x == "(" {
            self.i += 1;
            self.depth += 1;
            if self.depth > DEPTH_MAX {
                return Err(String::from("too many '('"));
            }
            let v = self.or(stat)?;
            self.depth -= 1;
            if self.peek() != Some(")") {
                return Err(String::from("')' expected"));
            }
            self.i += 1;
            return Ok(v);
        }
        if is_unary(x) && self.i + 1 < self.a.len() {
            let arg = self.a[self.i + 1];
            self.i += 2;
            return self.unary(x, arg, stat);
        }
        if let (Some(&op), Some(&y)) = (self.a.get(self.i + 1), self.a.get(self.i + 2))
            && is_binary(op)
            && op != "-a"
            && op != "-o"
        {
            self.i += 3;
            return self.binary(x, op, y);
        }
        self.i += 1;
        Ok(!x.is_empty())
    }
}
