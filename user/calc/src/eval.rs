//! The expression evaluator: a recursive-descent parser that computes as it parses (no
//! syntax tree). Grammar, lowest precedence first:
//!
//! ```text
//! expr    := term (('+' | '-') term)*            a + b% means a + a·b/100
//! term    := unary (('×' | '÷') unary | implicit)*
//! unary   := ('-' | '+' | '√') unary | power
//! power   := postfix ('^' unary)?                right-associative
//! postfix := primary ('%' | '!')*
//! primary := number | '(' expr ')'? | name [operand]
//! ```

use alloc::vec::Vec;

use crate::decimal::Decimal;
use crate::math;
use crate::{Error, Syntax};

/// Unit of the arguments of `sin`, `cos`, `tan`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Angle {
    /// 360 per turn.
    Degrees,
    /// 2π per turn.
    Radians,
}

/// Evaluates `src` (see the crate docs for the syntax). `ans` is the value of the name `ans`.
pub fn evaluate(src: &str, ans: Decimal, angle: Angle) -> Result<Decimal, Error> {
    let chars: Vec<char> = src.chars().filter(|c| !c.is_whitespace()).collect();
    if chars.is_empty() {
        return Err(Error::Syntax(Syntax::Empty));
    }
    let mut p = Parser {
        s: &chars,
        i: 0,
        depth: 0,
        ans,
        angle,
    };
    let v = p.expr()?;
    match p.peek() {
        None => Ok(v),
        Some(')') => Err(Error::Syntax(Syntax::UnmatchedClose)),
        Some(c) => Err(Error::Syntax(Syntax::Unexpected(c))),
    }
}

/// Nesting limit (parentheses, unary chains) — keeps the recursion's stack use bounded.
const MAX_DEPTH: u32 = 200;

/// A value plus, for a lone `x%`, the `x` itself (percent-of-left in `a ± x%`).
#[derive(Clone, Copy)]
struct Val {
    v: Decimal,
    pct: Option<Decimal>,
}

impl Val {
    fn plain(v: Decimal) -> Val {
        Val { v, pct: None }
    }
}

struct Parser<'a> {
    s: &'a [char],
    i: usize,
    depth: u32,
    ans: Decimal,
    angle: Angle,
}

fn syntax(s: Syntax) -> Error {
    Error::Syntax(s)
}

fn hundred() -> Decimal {
    Decimal::from_i64(100)
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.s.get(self.i).copied()
    }

    fn enter(&mut self) -> Result<(), Error> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            Err(syntax(Syntax::TooDeep))
        } else {
            Ok(())
        }
    }

    fn expr(&mut self) -> Result<Decimal, Error> {
        let mut acc = self.term()?.v;
        loop {
            let sub = match self.peek() {
                Some('+') => false,
                Some('-' | '\u{2212}') => true,
                _ => return Ok(acc),
            };
            self.i += 1;
            let t = self.term()?;
            let rhs = match t.pct {
                Some(p) => acc.try_mul(p)?.try_div(hundred())?,
                None => t.v,
            };
            acc = if sub {
                acc.try_sub(rhs)?
            } else {
                acc.try_add(rhs)?
            };
        }
    }

    /// True if the next char starts an operand that multiplies implicitly (`2π`, `3(4)`).
    fn implicit_operand(&self) -> bool {
        matches!(self.peek(), Some(c) if c == '(' || c == '\u{221a}' || c == '\u{3c0}' || c.is_ascii_alphabetic())
    }

    fn term(&mut self) -> Result<Val, Error> {
        let first = self.unary()?;
        let mut acc = first.v;
        let mut single = true;
        loop {
            let div = match self.peek() {
                Some('*' | '\u{d7}' | '\u{b7}') => {
                    self.i += 1;
                    false
                }
                Some('/' | '\u{f7}') => {
                    self.i += 1;
                    true
                }
                _ if self.implicit_operand() => false,
                _ => break,
            };
            let rhs = self.unary()?.v;
            acc = if div {
                acc.try_div(rhs)?
            } else {
                acc.try_mul(rhs)?
            };
            single = false;
        }
        Ok(if single { first } else { Val::plain(acc) })
    }

    fn unary(&mut self) -> Result<Val, Error> {
        self.enter()?;
        let r = match self.peek() {
            Some('-' | '\u{2212}') => {
                self.i += 1;
                self.unary().map(|x| Val {
                    v: x.v.negate(),
                    pct: x.pct.map(Decimal::negate),
                })
            }
            Some('+') => {
                self.i += 1;
                self.unary()
            }
            Some('\u{221a}') => {
                self.i += 1;
                self.unary().and_then(|x| x.v.sqrt()).map(Val::plain)
            }
            _ => self.power(),
        };
        self.depth -= 1;
        r
    }

    fn power(&mut self) -> Result<Val, Error> {
        let base = self.postfix()?;
        if self.peek() != Some('^') {
            return Ok(base);
        }
        self.i += 1;
        let e = self.unary()?.v;
        math::pow(base.v, e).map(Val::plain)
    }

    fn postfix(&mut self) -> Result<Val, Error> {
        let mut x = Val::plain(self.primary()?);
        loop {
            match self.peek() {
                Some('%') => {
                    self.i += 1;
                    x = Val {
                        v: x.v.try_div(hundred())?,
                        pct: Some(x.v),
                    };
                }
                Some('!') => {
                    self.i += 1;
                    x = Val::plain(math::factorial(x.v)?);
                }
                _ => return Ok(x),
            }
        }
    }

    fn primary(&mut self) -> Result<Decimal, Error> {
        let Some(c) = self.peek() else {
            return Err(syntax(Syntax::Incomplete));
        };
        if c.is_ascii_digit() || c == '.' {
            let (v, n) =
                Decimal::parse_prefix(&self.s[self.i..]).ok_or(syntax(Syntax::BadNumber))?;
            self.i += n;
            if matches!(self.peek(), Some(c) if c.is_ascii_digit() || c == '.') {
                return Err(syntax(Syntax::BadNumber));
            }
            return v;
        }
        if c == '(' {
            self.i += 1;
            self.enter()?;
            let v = self.expr();
            self.depth -= 1;
            let v = v?;
            match self.peek() {
                Some(')') => self.i += 1,
                None => {} // auto-closed at the end
                Some(c) => return Err(syntax(Syntax::Unexpected(c))),
            }
            return Ok(v);
        }
        if c == '\u{3c0}' {
            self.i += 1;
            return Ok(math::PI);
        }
        if c.is_ascii_alphabetic() {
            let start = self.i;
            while matches!(self.peek(), Some(c) if c.is_ascii_alphabetic()) {
                self.i += 1;
            }
            let name: alloc::string::String = self.s[start..self.i].iter().collect();
            let name = name.to_ascii_lowercase();
            match name.as_str() {
                "pi" => return Ok(math::PI),
                "e" => return Ok(math::E),
                "ans" => return Ok(self.ans),
                _ => {}
            }
            let f: fn(Decimal, Angle) -> Result<Decimal, Error> = match name.as_str() {
                "sqrt" => |x, _| x.sqrt(),
                "sin" => math::sin,
                "cos" => math::cos,
                "tan" => math::tan,
                "ln" => |x, _| math::ln(x),
                "log" => |x, _| math::log10(x),
                "exp" => |x, _| math::exp(x),
                "abs" => |x, _| Ok(x.abs()),
                _ => return Err(syntax(Syntax::UnknownName)),
            };
            if self.peek().is_none() {
                return Err(syntax(Syntax::Incomplete));
            }
            // `sin(30)^2` squares the sine; `sin 30^2` takes the sine of 900.
            let arg = if self.peek() == Some('(') {
                self.primary()?
            } else {
                self.unary()?.v
            };
            return f(arg, self.angle);
        }
        Err(match c {
            ')' => syntax(Syntax::MissingOperand),
            '+' | '-' | '\u{2212}' | '*' | '\u{d7}' | '/' | '\u{f7}' | '^' | '%' | '!' => {
                syntax(Syntax::MissingOperand)
            }
            c => syntax(Syntax::Unexpected(c)),
        })
    }
}
