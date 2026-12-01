//! The calculator's arithmetic, independent of any window: a decimal number type
//! ([`Decimal`]) and an expression evaluator ([`evaluate`]). `no_std` + `alloc`; tested on
//! the host with `cargo test -p calc`.
//!
//! ## Numbers
//!
//! Decimal floating point with **19 significant digits**, every operation rounded once,
//! half to even; exponents up to ±9999. Decimal fractions are exact (`0.1 + 0.2 = 0.3`).
//! Results are shown with at most [`DISPLAY_DIGITS`] (16) significant digits, rounded half
//! away from zero, so the three guard digits absorb the rounding of intermediate steps
//! (`1 ÷ 3 × 3` shows `1`, `√2 × √2` shows `2`).
//!
//! ## Syntax
//!
//! * numbers `12`, `0.5`, `.5`, `1.5e-3`, `2E+10`; constants `π`/`pi`, `e`, `ans`;
//! * `+`, `-`/`−`, `*`/`×`, `/`/`÷`, `^` (right-associative, binds tighter than unary
//!   minus: `-2^2 = -4`), parentheses (missing closing ones are added at the end);
//! * postfix `%` and `!`: `x%` is `x/100`, except as the right operand of `+`/`-`, where it
//!   is a percentage of the left operand (`200 + 10% = 220`, `50 - 20% = 40`, `50 × 10% = 5`);
//!   `n!` for whole numbers up to 3248;
//! * functions `sqrt`/`√`, `sin`, `cos`, `tan` (degrees or radians, [`Angle`]), `ln`, `log`
//!   (base 10), `exp`, `abs`; a function applies to the operand that follows it (`sin 30`,
//!   `√2`, `sqrt(2)`);
//! * implicit multiplication before `(`, a name or `√`: `2π`, `3(4+5)`, `(1+2)(3+4)`.
//!
//! ## Precision of functions
//!
//! `√` is correctly rounded. `x^n` for whole `n` multiplies exactly-rounded squares (error
//! below 10^-17 relative for any `n`). `ln`, `log`, `exp`, `x^y` (fractional `y`), `sin`, `cos`
//! and `tan` use series on reduced arguments and are good to about 17 significant digits
//! (more than the 16 shown) for moderate arguments; arguments of large magnitude lose about
//! `log10(|x|)` digits to the argument reduction, and trigonometric functions refuse
//! `|x| > 10^9`. Exact cases are exact: `log(1000) = 3`, `sin 180° = 0`, `cos 60° = 0.5`,
//! `tan 45° = 1`, `tan 90°` is an error, and in radians a sine or cosine whose reduced
//! argument is below the noise of the reduction (`sin π`) is 0.

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

mod decimal;
mod eval;
mod math;

pub use decimal::{Decimal, MAX_EXP, MIN_EXP, PRECISION};
pub use eval::{Angle, evaluate};

/// Significant digits shown for results.
pub const DISPLAY_DIGITS: u32 = 16;

/// Why an expression has no value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Division by zero (also `0^-1`).
    DivisionByZero,
    /// The result's magnitude reaches 10^10000.
    Overflow,
    /// An argument outside a function's domain (with a human-readable reason).
    Domain(&'static str),
    /// The expression is not well-formed.
    Syntax(Syntax),
}

/// Kinds of malformed expressions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Syntax {
    /// Nothing to evaluate.
    Empty,
    /// The expression ends where an operand is needed (`2 +`).
    Incomplete,
    /// An operand is missing before an operator (`× 3`, `(+)`).
    MissingOperand,
    /// A `)` without a matching `(`.
    UnmatchedClose,
    /// A character that cannot appear here.
    Unexpected(char),
    /// An unknown function or constant name.
    UnknownName,
    /// A malformed number (`1.2.3`).
    BadNumber,
    /// Nesting deeper than the evaluator allows.
    TooDeep,
}

impl Error {
    /// A short message for the result line.
    pub fn message(&self) -> &'static str {
        match self {
            Error::DivisionByZero => "Can\u{2019}t divide by zero",
            Error::Overflow => "Result too large",
            Error::Domain(why) => why,
            Error::Syntax(s) => match s {
                Syntax::Empty => "",
                Syntax::Incomplete => "Incomplete expression",
                Syntax::MissingOperand => "Missing number",
                Syntax::UnmatchedClose => "Unmatched \u{201c})\u{201d}",
                Syntax::Unexpected(_) => "Invalid character",
                Syntax::UnknownName => "Unknown function",
                Syntax::BadNumber => "Invalid number",
                Syntax::TooDeep => "Too many nested parentheses",
            },
        }
    }
}

/// Formats a result for the display: [`DISPLAY_DIGITS`] significant digits, thousands
/// separated with `,` in the integer part of plain numbers, and a real minus sign.
pub fn display_text(v: &Decimal) -> alloc::string::String {
    group_thousands(&v.to_text(DISPLAY_DIGITS)).replace('-', "\u{2212}")
}

/// Inserts `,` every three digits in the integer part (`1234567.5` → `1,234,567.5`); text in
/// scientific notation is left alone.
pub fn group_thousands(s: &str) -> alloc::string::String {
    if s.contains('E') {
        return alloc::string::String::from(s);
    }
    let (sign, body) = match s.strip_prefix('-') {
        Some(b) => ("-", b),
        None => ("", s),
    };
    let (int, frac) = match body.find('.') {
        Some(k) => body.split_at(k),
        None => (body, ""),
    };
    let mut out = alloc::string::String::from(sign);
    for (k, ch) in int.chars().enumerate() {
        if k > 0 && (int.len() - k) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.push_str(frac);
    out
}

#[cfg(test)]
mod tests;
