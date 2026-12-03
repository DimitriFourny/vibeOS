//! `printf FORMAT [ARGUMENTS...]` (POSIX), pure.
//!
//! * Conversions `%s %b %q %c %d %i %u %x %X %o %f %F %e %E %g %G %%`, with flags
//!   `- 0 + space #`, a width and a precision (digits or `*`, taken from the arguments); length
//!   modifiers (`%ld`, `%lld`, `%hd`, `%Lf`...) are accepted and mean nothing (numbers are 64-bit
//!   integers or doubles). `%b` is a string whose `\` escapes are interpreted (`\c` stops all
//!   output); `%q` quotes it for the shell (`a\ b`, `''`, `$'\t'`).
//! * Floating point: rounded to nearest, ties to even, from the exact binary value (as C
//!   libraries do; the digits come from `core`'s exact formatting). Reading a number is exact
//!   (correctly rounded) up to 15 significant digits and powers of ten up to 22, else within an
//!   ulp or two. `inf`, `nan`, hex integers (`0x1f`) and `'c` are accepted.
//! * Escapes in the format: `\\ \a \b \e \f \n \r \t \v \" \'`, `\NNN` (octal, 1 to 3 digits),
//!   `\xHH` (1 or 2 hex digits).
//! * The format is reused while arguments remain; missing arguments are empty strings / 0.
//! * Bounds: widths and precisions above 4096 count as 4096; the output stops with an error
//!   past [`OUT_MAX`] (16 MiB).
//! * Numbers: decimal, `0x` hex, leading-`0` octal, a sign, or `'c` (the code of `c`). An
//!   argument that is not a number prints as the number its valid start spells (0 if none)
//!   and makes the status 1, with a message.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// Most bytes one `printf` produces.
pub const OUT_MAX: usize = 16 << 20;

/// Formats into `out`; returns the first error message (the status is then 1).
pub fn printf(format: &str, args: &[&str], out: &mut Vec<u8>) -> Option<String> {
    let mut err = None;
    let mut i = 0;
    let base = out.len();
    loop {
        let start = i;
        let more = once(
            format.as_bytes(),
            args,
            &mut i,
            out,
            &mut err,
            base + OUT_MAX,
        );
        if out.len() > base + OUT_MAX {
            out.truncate(base + OUT_MAX);
            return Some(String::from("printf: output longer than 16 MiB"));
        }
        if !more {
            // `\c` (or the bound): stop.
            break;
        }
        // Reuse the format only while it takes arguments.
        if i >= args.len() || i == start {
            break;
        }
    }
    err
}

/// One pass over the format; `false` if `\c` stopped the output.
fn once(
    f: &[u8],
    args: &[&str],
    ai: &mut usize,
    out: &mut Vec<u8>,
    err: &mut Option<String>,
    max: usize,
) -> bool {
    let next_arg = |ai: &mut usize| -> Option<&str> {
        let a = args.get(*ai).copied();
        if a.is_some() {
            *ai += 1;
        }
        a
    };
    let mut k = 0;
    while k < f.len() {
        if out.len() > max {
            return false;
        }
        match f[k] {
            b'\\' => {
                k += 1;
                if escape(f, &mut k, out, false) {
                    return false;
                }
            }
            b'%' => {
                k += 1;
                if f.get(k) == Some(&b'%') {
                    out.push(b'%');
                    k += 1;
                    continue;
                }
                let mut spec = Spec::default();
                while let Some(&c) = f.get(k) {
                    match c {
                        b'-' => spec.left = true,
                        b'0' => spec.zero = true,
                        b'+' => spec.plus = true,
                        b' ' => spec.space = true,
                        b'#' => spec.alt = true,
                        _ => break,
                    }
                    k += 1;
                }
                if f.get(k) == Some(&b'*') {
                    k += 1;
                    let w = number(next_arg(ai).unwrap_or(""), err);
                    if w < 0 {
                        spec.left = true;
                    }
                    spec.width = w.unsigned_abs().min(4096) as usize;
                } else {
                    spec.width = digits(f, &mut k);
                }
                if f.get(k) == Some(&b'.') {
                    k += 1;
                    if f.get(k) == Some(&b'*') {
                        k += 1;
                        let p = number(next_arg(ai).unwrap_or(""), err);
                        spec.prec = (p >= 0).then(|| p.min(4096) as usize);
                    } else {
                        spec.prec = Some(digits(f, &mut k));
                    }
                }
                while matches!(f.get(k), Some(b'h' | b'l' | b'L' | b'j' | b'z' | b't')) {
                    k += 1;
                }
                let Some(&conv) = f.get(k) else {
                    *err = err
                        .take()
                        .or(Some(String::from("printf: % at the end of the format")));
                    out.push(b'%');
                    break;
                };
                k += 1;
                let arg = next_arg(ai);
                match conv {
                    b's' => spec.pad(arg.unwrap_or("").as_bytes(), true, out),
                    b'b' => {
                        let mut v = Vec::new();
                        let stop = escapes(arg.unwrap_or("").as_bytes(), &mut v);
                        spec.pad(&v, true, out);
                        if stop {
                            return false;
                        }
                    }
                    b'q' => spec.pad(quote(arg.unwrap_or("")).as_bytes(), false, out),
                    b'f' | b'F' | b'e' | b'E' | b'g' | b'G' => {
                        let x = float(arg.unwrap_or(""), err);
                        spec.float(x, conv, out);
                    }
                    b'c' => {
                        let s = arg.unwrap_or("");
                        let c = s.chars().next().map_or(0, char::len_utf8);
                        spec.pad(&s.as_bytes()[..c], false, out);
                    }
                    b'd' | b'i' | b'u' | b'x' | b'X' | b'o' => {
                        let n = number(arg.unwrap_or(""), err);
                        spec.integer(n, conv, out);
                    }
                    c => {
                        *err = err
                            .take()
                            .or(Some(format!("printf: %{}: unknown conversion", c as char)));
                        out.push(b'%');
                        out.push(c);
                    }
                }
            }
            c => {
                out.push(c);
                k += 1;
            }
        }
    }
    true
}

/// `s` with its `\` escapes interpreted as `%b` (and `echo -e`) do; `true` when a `\c`
/// stopped it (nothing more may be written).
pub fn escapes(s: &[u8], out: &mut Vec<u8>) -> bool {
    let mut j = 0;
    while j < s.len() {
        if s[j] == b'\\' {
            j += 1;
            if escape(s, &mut j, out, true) {
                return true;
            }
        } else {
            out.push(s[j]);
            j += 1;
        }
    }
    false
}

fn digits(f: &[u8], k: &mut usize) -> usize {
    let mut n = 0usize;
    while let Some(&c) = f.get(*k).filter(|c| c.is_ascii_digit()) {
        n = (n * 10 + (c - b'0') as usize).min(4096);
        *k += 1;
    }
    n
}

/// After a `\` at `s[*k - 1]`: writes what it means. `true` for `\c` (only in `%b`).
fn escape(s: &[u8], k: &mut usize, out: &mut Vec<u8>, b: bool) -> bool {
    let Some(&c) = s.get(*k) else {
        out.push(b'\\');
        return false;
    };
    *k += 1;
    let simple = match c {
        b'\\' => Some(b'\\'),
        b'a' => Some(7),
        b'b' => Some(8),
        b'e' => Some(0x1b),
        b'f' => Some(12),
        b'n' => Some(b'\n'),
        b'r' => Some(b'\r'),
        b't' => Some(b'\t'),
        b'v' => Some(11),
        b'"' => Some(b'"'),
        b'\'' => Some(b'\''),
        _ => None,
    };
    if let Some(v) = simple {
        out.push(v);
        return false;
    }
    match c {
        b'c' if b => return true,
        b'0'..=b'7' => {
            // `%b` writes octal as `\0NNN`; the format as `\NNN`.
            let mut v = (c - b'0') as u32;
            let max = if b && c == b'0' { 3 } else { 2 };
            for _ in 0..max {
                match s.get(*k) {
                    Some(&d @ b'0'..=b'7') => {
                        v = v * 8 + (d - b'0') as u32;
                        *k += 1;
                    }
                    _ => break,
                }
            }
            out.push(v as u8);
        }
        b'x' => {
            let mut v = 0u32;
            let mut n = 0;
            while n < 2 {
                match s.get(*k).and_then(|&d| (d as char).to_digit(16)) {
                    Some(d) => {
                        v = v * 16 + d;
                        *k += 1;
                        n += 1;
                    }
                    None => break,
                }
            }
            if n == 0 {
                out.extend_from_slice(b"\\x");
            } else {
                out.push(v as u8);
            }
        }
        c => {
            out.push(b'\\');
            out.push(c);
        }
    }
    false
}

/// A numeric argument (see the module docs); records an error for one that is not.
fn number(a: &str, err: &mut Option<String>) -> i64 {
    let t = a.trim_start_matches([' ', '\t']);
    if let Some(rest) = t.strip_prefix(['\'', '"']) {
        return rest.chars().next().map_or(0, |c| c as i64);
    }
    if t.is_empty() {
        return 0;
    }
    let (neg, body) = match t.as_bytes()[0] {
        b'-' => (true, &t[1..]),
        b'+' => (false, &t[1..]),
        _ => (false, t),
    };
    let (digits, radix) = if let Some(h) = body.strip_prefix("0x").or(body.strip_prefix("0X")) {
        (h, 16)
    } else if body.len() > 1 && body.starts_with('0') {
        (&body[1..], 8)
    } else {
        (body, 10)
    };
    let mut v: u64 = 0;
    let mut used = 0;
    let mut overflow = false;
    for c in digits.chars() {
        let Some(d) = c.to_digit(radix) else { break };
        match v
            .checked_mul(radix as u64)
            .and_then(|x| x.checked_add(d as u64))
        {
            Some(x) => v = x,
            None => overflow = true,
        }
        used += 1;
    }
    let complete = used == digits.chars().count() && (used > 0 || radix == 8);
    if !complete || overflow {
        *err = err.take().or(Some(format!(
            "printf: {a}: {}",
            if overflow {
                "too large"
            } else {
                "not a number"
            }
        )));
    }
    let v = v as i64;
    if neg { v.wrapping_neg() } else { v }
}

/// `%q`: `s` quoted so that the shell reads it back as one word.
fn quote(s: &str) -> String {
    if s.is_empty() {
        return String::from("''");
    }
    let mut q = String::with_capacity(s.len() + 2);
    if s.chars().any(|c| c.is_control()) {
        q.push_str("$'");
        for c in s.chars() {
            match c {
                '\n' => q.push_str("\\n"),
                '\t' => q.push_str("\\t"),
                '\r' => q.push_str("\\r"),
                '\x1b' => q.push_str("\\E"),
                '\'' | '\\' => {
                    q.push('\\');
                    q.push(c);
                }
                c if c.is_control() => q.push_str(&format!("\\{:03o}", c as u32 & 0xff)),
                c => q.push(c),
            }
        }
        q.push('\'');
        return q;
    }
    for (i, c) in s.chars().enumerate() {
        if " '\"\\$`!*?[]{}()<>|&;,^".contains(c) || i == 0 && matches!(c, '#' | '~') {
            q.push('\\');
        }
        q.push(c);
    }
    q
}

/// A floating-point argument (see the module docs); records an error for one that is not.
fn float(a: &str, err: &mut Option<String>) -> f64 {
    let t = a.trim_start_matches([' ', '\t']);
    if t.starts_with(['\'', '"']) || t.starts_with("0x") || t.starts_with("0X") {
        return number(a, err) as f64;
    }
    let b = t.as_bytes();
    let mut k = 0;
    let neg = match b.first() {
        Some(b'-') => {
            k += 1;
            true
        }
        Some(b'+') => {
            k += 1;
            false
        }
        _ => false,
    };
    let word = t[k..].to_ascii_lowercase();
    let special = match word.as_str() {
        "inf" | "infinity" => Some(f64::INFINITY),
        "nan" => Some(f64::NAN),
        _ => None,
    };
    if let Some(v) = special {
        return if neg { -v } else { v };
    }
    // Up to 19 significant digits, exactly; the others only move the point.
    let (mut mant, mut exp, mut digits, mut kept) = (0u64, 0i32, 0, 0);
    let mut point = false;
    while let Some(&c) = b.get(k) {
        match c {
            b'0'..=b'9' => {
                digits += 1;
                if kept < 19 {
                    if mant > 0 || c != b'0' {
                        kept += 1;
                    }
                    mant = mant * 10 + (c - b'0') as u64;
                    if point {
                        exp -= 1;
                    }
                } else if !point {
                    exp += 1;
                }
            }
            b'.' if !point => point = true,
            _ => break,
        }
        k += 1;
    }
    if digits > 0
        && matches!(b.get(k), Some(b'e' | b'E'))
        && let Some(n) = exponent(&t[k + 1..])
    {
        exp = exp.saturating_add(n.0);
        k += 1 + n.1;
    }
    if digits == 0 || k < b.len() {
        *err = err.take().or(Some(format!("printf: {a}: not a number")));
    }
    let v = scale(mant, exp);
    if neg { -v } else { v }
}

/// An exponent's value and length in bytes.
fn exponent(s: &str) -> Option<(i32, usize)> {
    let b = s.as_bytes();
    let k = usize::from(matches!(b.first(), Some(b'+' | b'-')));
    let n = b[k..].iter().take_while(|c| c.is_ascii_digit()).count();
    if n == 0 {
        return None;
    }
    let v = s[k..k + n].bytes().fold(0i32, |v, c| {
        v.saturating_mul(10).saturating_add((c - b'0') as i32)
    });
    Some((if b[0] == b'-' { -v } else { v }, k + n))
}

/// `mant × 10^exp`; exact (one rounding) when `mant < 2^53` and `|exp| <= 22`.
fn scale(mant: u64, exp: i32) -> f64 {
    const POW: [f64; 23] = [
        1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
        1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
    ];
    let mut v = mant as f64;
    if mant == 0 {
        return 0.0;
    }
    let mut e = exp.clamp(-800, 800);
    while e > 22 {
        v *= 1e22;
        e -= 22;
    }
    while e < -22 {
        v /= 1e22;
        e += 22;
    }
    if e >= 0 {
        v * POW[e as usize]
    } else {
        v / POW[-e as usize]
    }
}

/// The exact decimal digits of a finite `x >= 0` and how many of them are before the point
/// (`core`'s formatting with as many decimals as the binary value has: nothing is rounded).
fn exact(x: f64) -> (Vec<u8>, usize) {
    let bits = x.to_bits();
    let biased = ((bits >> 52) & 0x7ff) as i32;
    let frac = bits & ((1 << 52) - 1);
    let (m, e2) = if biased == 0 {
        (frac, -1074)
    } else {
        (frac | 1 << 52, biased - 1075)
    };
    let decimals = if m == 0 {
        0
    } else {
        (-(e2 + m.trailing_zeros() as i32)).max(0) as usize
    };
    let s = format!("{:.*}", decimals, x);
    let point = s.find('.').unwrap_or(s.len());
    let digits = s.bytes().filter(|&c| c != b'.').collect();
    (digits, point)
}

/// Keeps the first `keep` digits, rounded to nearest, ties to even (`digits` is exact); a
/// carry out of the first digit adds a digit in front (`point` moves).
fn round(d: &mut Vec<u8>, point: &mut usize, keep: usize) {
    if d.len() <= keep {
        d.resize(keep, b'0');
        return;
    }
    let up = match d[keep] {
        b'6'..=b'9' => true,
        b'5' => {
            d[keep + 1..].iter().any(|&c| c != b'0') || keep > 0 && (d[keep - 1] - b'0') % 2 == 1
        }
        _ => false,
    };
    d.truncate(keep);
    if up {
        let mut i = keep;
        loop {
            if i == 0 {
                d.insert(0, b'1');
                *point += 1;
                break;
            }
            i -= 1;
            if d[i] == b'9' {
                d[i] = b'0';
            } else {
                d[i] += 1;
                break;
            }
        }
    }
}

/// `x >= 0` (finite) with `prec` decimals.
fn fixed(x: f64, prec: usize) -> String {
    let (mut d, mut point) = exact(x);
    let keep = point + prec;
    round(&mut d, &mut point, keep);
    let int = d[..point].iter().skip_while(|&&c| c == b'0').count().max(1);
    let mut s = String::with_capacity(point + prec + 1);
    s.extend(d[point - int..point].iter().map(|&c| c as char));
    if prec > 0 {
        s.push('.');
        s.extend(d[point..point + prec].iter().map(|&c| c as char));
    }
    s
}

/// `x >= 0` (finite) as `d.ddd` with `prec` decimals, and its power of ten.
fn scientific(x: f64, prec: usize) -> (String, i32) {
    let (mut d, mut point) = exact(x);
    let Some(z) = d.iter().position(|&c| c != b'0') else {
        let mut s = String::from("0");
        if prec > 0 {
            s.push('.');
            s.extend(core::iter::repeat_n('0', prec));
        }
        return (s, 0);
    };
    round(&mut d, &mut point, z + prec + 1);
    let z = d.iter().position(|&c| c != b'0').unwrap_or(0);
    let mut s = String::with_capacity(prec + 2);
    s.push(d[z] as char);
    if prec > 0 {
        s.push('.');
        s.extend(d[z + 1..z + 1 + prec].iter().map(|&c| c as char));
    }
    (s, point as i32 - z as i32 - 1)
}

fn push_exp(s: &mut String, e: i32, upper: bool) {
    s.push(if upper { 'E' } else { 'e' });
    s.push(if e < 0 { '-' } else { '+' });
    if e.abs() < 10 {
        s.push('0');
    }
    s.push_str(&format!("{}", e.abs()));
}

#[derive(Default)]
struct Spec {
    left: bool,
    zero: bool,
    plus: bool,
    space: bool,
    alt: bool,
    width: usize,
    prec: Option<usize>,
}

impl Spec {
    /// Writes `s` padded to the width; `text`: the precision cuts it (characters).
    fn pad(&self, s: &[u8], text: bool, out: &mut Vec<u8>) {
        let s = match (text, self.prec) {
            (true, Some(p)) => {
                let st = core::str::from_utf8(s).unwrap_or("");
                match st.char_indices().nth(p) {
                    Some((i, _)) => &s[..i],
                    None => s,
                }
            }
            _ => s,
        };
        let w = core::str::from_utf8(s).map_or(s.len(), |t| t.chars().count());
        let fill = self.width.saturating_sub(w);
        if !self.left {
            out.extend(core::iter::repeat_n(b' ', fill));
        }
        out.extend_from_slice(s);
        if self.left {
            out.extend(core::iter::repeat_n(b' ', fill));
        }
    }

    fn float(&self, x: f64, conv: u8, out: &mut Vec<u8>) {
        let upper = conv.is_ascii_uppercase();
        let sign = if x.is_sign_negative() && !x.is_nan() {
            "-"
        } else if self.plus {
            "+"
        } else if self.space {
            " "
        } else {
            ""
        };
        let a = x.abs();
        let prec = self.prec.unwrap_or(6);
        let mut body = if !a.is_finite() {
            String::from(match (a.is_nan(), upper) {
                (true, false) => "nan",
                (true, true) => "NAN",
                (false, false) => "inf",
                (false, true) => "INF",
            })
        } else {
            match conv {
                b'f' | b'F' => fixed(a, prec),
                b'e' | b'E' => {
                    let (mut s, e) = scientific(a, prec);
                    push_exp(&mut s, e, upper);
                    s
                }
                _ => {
                    let p = prec.max(1);
                    let (_, e) = scientific(a, p - 1);
                    let mut s;
                    let mut tail = String::new();
                    if e < -4 || e >= p as i32 {
                        (s, _) = scientific(a, p - 1);
                        push_exp(&mut tail, e, upper);
                    } else {
                        s = fixed(a, (p as i32 - 1 - e) as usize);
                    }
                    if !self.alt && s.contains('.') {
                        s.truncate(s.trim_end_matches('0').trim_end_matches('.').len());
                    }
                    s.push_str(&tail);
                    s
                }
            }
        };
        if self.alt && !body.contains('.') && a.is_finite() {
            // `%#.0f`: the point stays.
            let at = body.find(['e', 'E']).unwrap_or(body.len());
            body.insert(at, '.');
        }
        let len = sign.len() + body.len();
        let fill = self.width.saturating_sub(len);
        if self.left {
            out.extend_from_slice(sign.as_bytes());
            out.extend_from_slice(body.as_bytes());
            out.extend(core::iter::repeat_n(b' ', fill));
        } else if self.zero && a.is_finite() {
            out.extend_from_slice(sign.as_bytes());
            out.extend(core::iter::repeat_n(b'0', fill));
            out.extend_from_slice(body.as_bytes());
        } else {
            out.extend(core::iter::repeat_n(b' ', fill));
            out.extend_from_slice(sign.as_bytes());
            out.extend_from_slice(body.as_bytes());
        }
    }

    fn integer(&self, n: i64, conv: u8, out: &mut Vec<u8>) {
        let mut body;
        let mut sign = "";
        match conv {
            b'd' | b'i' => {
                if n < 0 {
                    sign = "-";
                } else if self.plus {
                    sign = "+";
                } else if self.space {
                    sign = " ";
                }
                body = format!("{}", n.unsigned_abs());
            }
            b'u' => body = format!("{}", n as u64),
            b'x' => body = format!("{:x}", n as u64),
            b'X' => body = format!("{:X}", n as u64),
            _ => body = format!("{:o}", n as u64),
        }
        if let Some(p) = self.prec {
            if p == 0 && n == 0 {
                body.clear();
            }
            while body.len() < p {
                body.insert(0, '0');
            }
        }
        let prefix = match (self.alt, conv) {
            (true, b'x') if n != 0 => "0x",
            (true, b'X') if n != 0 => "0X",
            (true, b'o') if !body.starts_with('0') => "0",
            _ => "",
        };
        let len = sign.len() + prefix.len() + body.len();
        let fill = self.width.saturating_sub(len);
        if self.left {
            out.extend_from_slice(sign.as_bytes());
            out.extend_from_slice(prefix.as_bytes());
            out.extend_from_slice(body.as_bytes());
            out.extend(core::iter::repeat_n(b' ', fill));
        } else if self.zero && self.prec.is_none() {
            out.extend_from_slice(sign.as_bytes());
            out.extend_from_slice(prefix.as_bytes());
            out.extend(core::iter::repeat_n(b'0', fill));
            out.extend_from_slice(body.as_bytes());
        } else {
            out.extend(core::iter::repeat_n(b' ', fill));
            out.extend_from_slice(sign.as_bytes());
            out.extend_from_slice(prefix.as_bytes());
            out.extend_from_slice(body.as_bytes());
        }
    }
}
