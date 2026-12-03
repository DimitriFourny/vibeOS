//! Arithmetic expansion `$((...))`: the tree [`crate::syntax`] parses and its evaluation.
//!
//! 64-bit signed integers, C's operators and precedence: `+ - * / % ** << >> & | ^ ~ ! && ||
//! == != < <= > >= ?: ,`, parentheses, assignments `= += -= *= /= %= <<= >>= &= |= ^=`,
//! `++`/`--` before or after a name. `**` binds tighter than `*` and to the right; unary
//! operators bind tighter still (`-2**2` is 4).
//!
//! * Overflow wraps (two's complement), like C on every machine the shell runs on:
//!   `9223372036854775807 + 1` is `-9223372036854775808`. Shift counts are taken modulo 64.
//! * Division or remainder by zero, and a negative exponent, are errors.
//! * Constants: decimal, `0x` hexadecimal, a leading `0` octal (`010` is 8), `BASE#DIGITS`
//!   for bases 2 to 64 (`16#ff`, `2#1010`, `10#08`; digits `0-9 a-z A-Z @ _`, letters of
//!   either case the same up to base 36), also `10#$n`.
//! * A name is a variable: unset or empty is 0 (an error under `set -u`), a number is that
//!   number, and anything else is evaluated as an expression of its own (`x=2+3; $((x*2))` is
//!   10), at most [`VALUE_DEPTH`] levels deep. A `$...` expansion's text is taken the same
//!   way (bash pastes it into the expression's text instead: `$x*2` would be 8 there).
//! * `&&`, `||` and `?:` evaluate only the side they need (assignments in the other do not
//!   happen).
//! * The tree stays shallow whatever the length of the expression: a run of operators of one
//!   precedence level (`1+1+...+1`, `a,b,c...`) is one node with a list, evaluated in a loop
//!   (and dropped without recursion); only parentheses, `**`, `?:`, assignments and unary
//!   operators nest, and the parser bounds them.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::expand::{Env, ExpError, expand_word};
use crate::syntax::Word;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Arith {
    Num(i64),
    /// A variable by name.
    Var(String),
    /// `$x`, `${x}`, `$(...)`...: its text is a number or an expression.
    Word(Word),
    /// `BASE#` followed by an expansion (`10#$n`): its text holds the digits.
    Based(u32, Word),
    Unary(UnOp, Box<Arith>),
    /// `a op b op c ...`, operators of one precedence level, from the left.
    Chain(Box<Arith>, Vec<(BinOp, Arith)>),
    /// `a ** b` (to the right: `b` may be another one).
    Pow(Box<Arith>, Box<Arith>),
    /// `a && b && ...`, `a || b || ...`.
    And(Vec<Arith>),
    Or(Vec<Arith>),
    Cond(Box<Arith>, Box<Arith>, Box<Arith>),
    /// `name = e`, `name op= e`.
    Assign(String, Option<BinOp>, Box<Arith>),
    /// `++name`, `name--`...
    Step {
        name: String,
        delta: i64,
        post: bool,
    },
    /// `a, b, c`.
    Comma(Vec<Arith>),
}

/// Deepest evaluation of variables whose values are expressions (`a=b`, `b=c`...).
pub const VALUE_DEPTH: u32 = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Plus,
    Not,
    BitNot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Pow,
    Shl,
    Shr,
    BitAnd,
    BitOr,
    BitXor,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl BinOp {
    pub fn parse(op: &str) -> Option<BinOp> {
        Some(match op {
            "+" => BinOp::Add,
            "-" => BinOp::Sub,
            "*" => BinOp::Mul,
            "/" => BinOp::Div,
            "%" => BinOp::Rem,
            "**" => BinOp::Pow,
            "<<" => BinOp::Shl,
            ">>" => BinOp::Shr,
            "&" => BinOp::BitAnd,
            "|" => BinOp::BitOr,
            "^" => BinOp::BitXor,
            "==" => BinOp::Eq,
            "!=" => BinOp::Ne,
            "<" => BinOp::Lt,
            "<=" => BinOp::Le,
            ">" => BinOp::Gt,
            ">=" => BinOp::Ge,
            _ => return None,
        })
    }

    pub fn apply(self, a: i64, b: i64) -> Result<i64, ExpError> {
        Ok(match self {
            BinOp::Add => a.wrapping_add(b),
            BinOp::Sub => a.wrapping_sub(b),
            BinOp::Mul => a.wrapping_mul(b),
            BinOp::Div | BinOp::Rem if b == 0 => {
                return Err(ExpError::Arith(String::from(
                    "arithmetic: division by zero",
                )));
            }
            BinOp::Div => a.wrapping_div(b),
            BinOp::Rem => a.wrapping_rem(b),
            BinOp::Pow => {
                if b < 0 {
                    return Err(ExpError::Arith(String::from(
                        "arithmetic: negative exponent",
                    )));
                }
                let (mut base, mut e, mut r) = (a, b as u64, 1i64);
                while e > 0 {
                    if e & 1 == 1 {
                        r = r.wrapping_mul(base);
                    }
                    base = base.wrapping_mul(base);
                    e >>= 1;
                }
                r
            }
            BinOp::Shl => a.wrapping_shl(b as u32),
            BinOp::Shr => a.wrapping_shr(b as u32),
            BinOp::BitAnd => a & b,
            BinOp::BitOr => a | b,
            BinOp::BitXor => a ^ b,
            BinOp::Eq => (a == b) as i64,
            BinOp::Ne => (a != b) as i64,
            BinOp::Lt => (a < b) as i64,
            BinOp::Le => (a <= b) as i64,
            BinOp::Gt => (a > b) as i64,
            BinOp::Ge => (a >= b) as i64,
        })
    }
}

/// An integer constant: decimal, `0x`/`0X` hexadecimal, octal with a leading `0`, or
/// `BASE#DIGITS`. `None` if it is not one or does not fit in 64 bits.
pub fn parse_number(t: &str) -> Option<i64> {
    if let Some((base, digits)) = t.split_once('#') {
        return based(base.parse().ok()?, digits);
    }
    let (digits, radix) = if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        (h, 16)
    } else if t.len() > 1 && t.starts_with('0') {
        (&t[1..], 8)
    } else {
        (t, 10)
    };
    // A bare `0x` is 0, as in bash.
    if digits.is_empty() && radix == 16 {
        return Some(0);
    }
    if digits.is_empty() || !digits.bytes().all(|b| (b as char).is_digit(radix)) {
        return None;
    }
    // Hexadecimal and octal may spell the bits of a negative number.
    if radix != 10 {
        return u64::from_str_radix(digits, radix).ok().map(|v| v as i64);
    }
    digits.parse::<i64>().ok()
}

/// `digits` in `base` (2..=64; bash's digits: `0-9`, `a-z`, `A-Z`, `@`, `_`, letters of
/// either case being the same up to base 36). Wraps past 64 bits, like bash.
pub fn based(base: u32, digits: &str) -> Option<i64> {
    if !(2..=64).contains(&base) || digits.is_empty() {
        return None;
    }
    let mut v: i64 = 0;
    for c in digits.bytes() {
        let d = match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'z' => c - b'a' + 10,
            b'A'..=b'Z' if base <= 36 => c - b'A' + 10,
            b'A'..=b'Z' => c - b'A' + 36,
            b'@' => 62,
            b'_' => 63,
            _ => return None,
        } as u32;
        if d >= base {
            return None;
        }
        v = v.wrapping_mul(base as i64).wrapping_add(d as i64);
    }
    Some(v)
}

/// The number a variable's or an expansion's text holds: blanks around it, an optional
/// sign; empty is 0. `None` when it is not a number (it may still be an expression).
pub fn value_number(text: &str) -> Option<i64> {
    let t = text.trim_matches([' ', '\t', '\n']);
    if t.is_empty() {
        return Some(0);
    }
    let (neg, digits) = match t.as_bytes()[0] {
        b'-' => (true, &t[1..]),
        b'+' => (false, &t[1..]),
        _ => (false, t),
    };
    let n = parse_number(digits)?;
    Some(if neg { n.wrapping_neg() } else { n })
}

/// A value that is not a plain number, evaluated as an expression.
fn value_expr(env: &mut dyn Env, text: &str, depth: u32, what: &str) -> Result<i64, ExpError> {
    let bad = || ExpError::Arith(format!("{what}: not a number: '{text}'"));
    if depth >= VALUE_DEPTH {
        return Err(ExpError::Arith(format!(
            "{what}: expression nested too deeply (at most {VALUE_DEPTH} levels)"
        )));
    }
    match crate::syntax::parse_arith(text) {
        Ok(e) => e.ev(env, depth + 1),
        Err(_) => Err(bad()),
    }
}

/// `text` (an expanded word: `[[ A -eq B ]]`'s operands) as a number, else evaluated as an
/// expression (`what` names it in errors).
pub fn eval_text(env: &mut dyn Env, text: &str, what: &str) -> Result<i64, ExpError> {
    match value_number(text) {
        Some(n) => Ok(n),
        None => value_expr(env, text, 0, what),
    }
}

fn var(env: &mut dyn Env, name: &str, depth: u32) -> Result<i64, ExpError> {
    let strict = env.nounset();
    let Some(v) = env.var(name) else {
        if strict {
            return Err(ExpError::Msg(format!("{name}: unbound variable")));
        }
        return Ok(0);
    };
    if let Some(n) = value_number(v) {
        return Ok(n);
    }
    let v = String::from(v);
    value_expr(env, &v, depth, name)
}

impl Arith {
    pub fn eval(&self, env: &mut dyn Env) -> Result<i64, ExpError> {
        self.ev(env, 0)
    }

    fn ev(&self, env: &mut dyn Env, depth: u32) -> Result<i64, ExpError> {
        Ok(match self {
            Arith::Num(n) => *n,
            Arith::Var(name) => var(env, name, depth)?,
            Arith::Word(w) => {
                let t = expand_word(w, env)?.text;
                match value_number(&t) {
                    Some(n) => n,
                    None => value_expr(env, &t, depth, "arithmetic")?,
                }
            }
            Arith::Based(base, w) => {
                let t = expand_word(w, env)?.text;
                based(*base, t.trim()).ok_or_else(|| {
                    ExpError::Arith(format!("arithmetic: not a base-{base} number: '{t}'"))
                })?
            }
            Arith::Unary(op, e) => {
                let v = e.ev(env, depth)?;
                match op {
                    UnOp::Neg => v.wrapping_neg(),
                    UnOp::Plus => v,
                    UnOp::Not => (v == 0) as i64,
                    UnOp::BitNot => !v,
                }
            }
            Arith::Chain(first, rest) => {
                let mut v = first.ev(env, depth)?;
                for (op, e) in rest {
                    let r = e.ev(env, depth)?;
                    v = op.apply(v, r)?;
                }
                v
            }
            Arith::Pow(a, b) => {
                let a = a.ev(env, depth)?;
                let b = b.ev(env, depth)?;
                BinOp::Pow.apply(a, b)?
            }
            Arith::And(es) => {
                for e in es {
                    if e.ev(env, depth)? == 0 {
                        return Ok(0);
                    }
                }
                1
            }
            Arith::Or(es) => {
                for e in es {
                    if e.ev(env, depth)? != 0 {
                        return Ok(1);
                    }
                }
                0
            }
            Arith::Cond(c, t, f) => {
                if c.ev(env, depth)? != 0 {
                    t.ev(env, depth)?
                } else {
                    f.ev(env, depth)?
                }
            }
            Arith::Assign(name, op, e) => {
                let r = e.ev(env, depth)?;
                let v = match op {
                    Some(op) => op.apply(var(env, name, depth)?, r)?,
                    None => r,
                };
                set(env, name, v)?;
                v
            }
            Arith::Step { name, delta, post } => {
                let old = var(env, name, depth)?;
                let new = old.wrapping_add(*delta);
                set(env, name, new)?;
                if *post { old } else { new }
            }
            Arith::Comma(es) => {
                let mut v = 0;
                for e in es {
                    v = e.ev(env, depth)?;
                }
                v
            }
        })
    }
}

fn set(env: &mut dyn Env, name: &str, v: i64) -> Result<(), ExpError> {
    let mut s = String::new();
    crate::expand::push_i64(&mut s, v);
    env.set_var(name, &s)
}
