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
//! * A name is a variable: unset or empty is 0, otherwise its value must be an integer
//!   constant (blanks around it and a sign allowed), else it is an error. The same holds for a
//!   `$...` expansion inside the expression. Values are not themselves evaluated as
//!   expressions (`x='1+2'` is an error, not 3).
//! * Constants: decimal, `0x` hexadecimal, a leading `0` octal (`010` is 8).
//! * `&&`, `||` and `?:` evaluate only the side they need (assignments in the other do not
//!   happen).

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;

use crate::expand::{Env, ExpError, expand_word};
use crate::syntax::Word;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Arith {
    Num(i64),
    /// A variable by name.
    Var(String),
    /// `$x`, `${x}`, `$(...)`...: its text must be a number.
    Word(Word),
    Unary(UnOp, Box<Arith>),
    Binary(BinOp, Box<Arith>, Box<Arith>),
    And(Box<Arith>, Box<Arith>),
    Or(Box<Arith>, Box<Arith>),
    Cond(Box<Arith>, Box<Arith>, Box<Arith>),
    /// `name = e`, `name op= e`.
    Assign(String, Option<BinOp>, Box<Arith>),
    /// `++name`, `name--`...
    Step {
        name: String,
        delta: i64,
        post: bool,
    },
    Comma(Box<Arith>, Box<Arith>),
}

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
                return Err(ExpError::msg("arithmetic: division by zero"));
            }
            BinOp::Div => a.wrapping_div(b),
            BinOp::Rem => a.wrapping_rem(b),
            BinOp::Pow => {
                if b < 0 {
                    return Err(ExpError::msg("arithmetic: negative exponent"));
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

/// An integer constant: decimal, `0x`/`0X` hexadecimal, or octal with a leading `0`.
/// `None` if it is not one or does not fit in 64 bits.
pub fn parse_number(t: &str) -> Option<i64> {
    let (digits, radix) = if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        (h, 16)
    } else if t.len() > 1 && t.starts_with('0') {
        (&t[1..], 8)
    } else {
        (t, 10)
    };
    if digits.is_empty() || !digits.bytes().all(|b| (b as char).is_digit(radix)) {
        return None;
    }
    // Hexadecimal and octal may spell the bits of a negative number.
    if radix != 10 {
        return u64::from_str_radix(digits, radix).ok().map(|v| v as i64);
    }
    digits.parse::<i64>().ok()
}

/// The number a variable's or an expansion's text holds: blanks around it, an optional
/// sign; empty is 0.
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

fn var(env: &mut dyn Env, name: &str) -> Result<i64, ExpError> {
    let v = env.var(name).unwrap_or("");
    value_number(v).ok_or_else(|| ExpError::Msg(format!("{name}: not a number: '{v}'")))
}

impl Arith {
    pub fn eval(&self, env: &mut dyn Env) -> Result<i64, ExpError> {
        Ok(match self {
            Arith::Num(n) => *n,
            Arith::Var(name) => var(env, name)?,
            Arith::Word(w) => {
                let t = expand_word(w, env)?.text;
                value_number(&t)
                    .ok_or_else(|| ExpError::Msg(format!("arithmetic: not a number: '{t}'")))?
            }
            Arith::Unary(op, e) => {
                let v = e.eval(env)?;
                match op {
                    UnOp::Neg => v.wrapping_neg(),
                    UnOp::Plus => v,
                    UnOp::Not => (v == 0) as i64,
                    UnOp::BitNot => !v,
                }
            }
            Arith::Binary(op, a, b) => {
                let a = a.eval(env)?;
                let b = b.eval(env)?;
                op.apply(a, b)?
            }
            Arith::And(a, b) => (a.eval(env)? != 0 && b.eval(env)? != 0) as i64,
            Arith::Or(a, b) => (a.eval(env)? != 0 || b.eval(env)? != 0) as i64,
            Arith::Cond(c, t, f) => {
                if c.eval(env)? != 0 {
                    t.eval(env)?
                } else {
                    f.eval(env)?
                }
            }
            Arith::Assign(name, op, e) => {
                let r = e.eval(env)?;
                let v = match op {
                    Some(op) => op.apply(var(env, name)?, r)?,
                    None => r,
                };
                set(env, name, v)?;
                v
            }
            Arith::Step { name, delta, post } => {
                let old = var(env, name)?;
                let new = old.wrapping_add(*delta);
                set(env, name, new)?;
                if *post { old } else { new }
            }
            Arith::Comma(a, b) => {
                a.eval(env)?;
                b.eval(env)?
            }
        })
    }
}

fn set(env: &mut dyn Env, name: &str, v: i64) -> Result<(), ExpError> {
    let mut s = String::new();
    crate::expand::push_i64(&mut s, v);
    env.set_var(name, &s)
}
