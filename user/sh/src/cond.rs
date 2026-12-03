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
//! never split nor matched against files. No `-a`/`-o`, no `=~`.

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

/// One word of `[[ ... ]]` after expansion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub text: String,
    /// Written unquoted as an operator (`&&`, `-f`, `==`...).
    pub op: bool,
    /// The right side of `==`, `=`, `!=`: the pattern (see [`crate::glob`]).
    pub pattern: Option<String>,
}

/// The words that are operators in `[[ ... ]]` when written unquoted.
pub fn is_double_op(w: &str) -> bool {
    matches!(w, "&&" | "||" | "!" | "(" | ")")
        || (is_unary(w) || is_binary(w)) && !matches!(w, "-a" | "-o")
}

/// Evaluates `[[ items ]]`.
pub fn double(items: &[Item], stat: &mut Stat) -> Result<bool, String> {
    let mut d = D {
        a: items,
        i: 0,
        depth: 0,
    };
    let v = d.or(stat)?;
    match items.get(d.i) {
        None => Ok(v),
        Some(x) => Err(format!("{}: unexpected word", x.text)),
    }
}

struct D<'a> {
    a: &'a [Item],
    i: usize,
    depth: usize,
}

impl D<'_> {
    fn is(&self, k: usize, op: &str) -> bool {
        self.a.get(k).is_some_and(|x| x.op && x.text == op)
    }

    fn or(&mut self, stat: &mut Stat) -> Result<bool, String> {
        let mut v = self.and(stat)?;
        while self.is(self.i, "||") {
            self.i += 1;
            let r = self.and(stat)?;
            v = v || r;
        }
        Ok(v)
    }

    fn and(&mut self, stat: &mut Stat) -> Result<bool, String> {
        let mut v = self.not(stat)?;
        while self.is(self.i, "&&") {
            self.i += 1;
            let r = self.not(stat)?;
            v = v && r;
        }
        Ok(v)
    }

    fn not(&mut self, stat: &mut Stat) -> Result<bool, String> {
        let mut neg = false;
        while self.is(self.i, "!") {
            self.i += 1;
            neg = !neg;
        }
        self.primary(stat).map(|v| v != neg)
    }

    fn primary(&mut self, stat: &mut Stat) -> Result<bool, String> {
        let Some(x) = self.a.get(self.i) else {
            return Err(String::from("expression expected"));
        };
        if self.is(self.i, "(") {
            self.i += 1;
            self.depth += 1;
            if self.depth > DEPTH_MAX {
                return Err(String::from("too many '('"));
            }
            let v = self.or(stat)?;
            self.depth -= 1;
            if !self.is(self.i, ")") {
                return Err(String::from("')' expected"));
            }
            self.i += 1;
            return Ok(v);
        }
        let ends = |d: &Self, k: usize| {
            d.a.get(k).is_none() || d.is(k, "&&") || d.is(k, "||") || d.is(k, ")")
        };
        if x.op && is_unary(&x.text) && !ends(self, self.i + 1) {
            let arg = &self.a[self.i + 1].text;
            self.i += 2;
            let mut t = T {
                a: &[],
                i: 0,
                depth: 0,
            };
            return t.unary(&x.text, arg, stat);
        }
        if let (Some(op), Some(y)) = (self.a.get(self.i + 1), self.a.get(self.i + 2))
            && op.op
            && is_binary(&op.text)
            && !matches!(op.text.as_str(), "-a" | "-o")
        {
            self.i += 3;
            return match (op.text.as_str(), &y.pattern) {
                ("==" | "=", Some(p)) => Ok(crate::glob::matches_name(p, &x.text)),
                ("!=", Some(p)) => Ok(!crate::glob::matches_name(p, &x.text)),
                _ => {
                    let mut t = T {
                        a: &[],
                        i: 0,
                        depth: 0,
                    };
                    t.binary(&x.text, &op.text, &y.text)
                }
            };
        }
        if x.op && !matches!(x.text.as_str(), "&&" | "||" | ")") || !x.op {
            self.i += 1;
            return Ok(!x.text.is_empty());
        }
        Err(format!("{}: unexpected", x.text))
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
                match op {
                    "-eq" => x == y,
                    "-ne" => x != y,
                    "-lt" => x < y,
                    "-le" => x <= y,
                    "-gt" => x > y,
                    _ => x >= y,
                }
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
