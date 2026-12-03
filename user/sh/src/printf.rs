//! `printf FORMAT [ARGUMENTS...]` (POSIX), pure.
//!
//! * Conversions `%s %b %c %d %i %u %x %X %o %%`, with flags `- 0 + space #`, a width and a
//!   precision (digits or `*`, taken from the arguments). `%b` is a string whose `\` escapes
//!   are interpreted (`\c` stops all output).
//! * Escapes in the format: `\\ \a \b \e \f \n \r \t \v \" \'`, `\NNN` (octal, 1 to 3 digits),
//!   `\xHH` (1 or 2 hex digits).
//! * The format is reused while arguments remain; missing arguments are empty strings / 0.
//! * Numbers: decimal, `0x` hex, leading-`0` octal, a sign, or `'c` (the code of `c`). An
//!   argument that is not a number prints as the number its valid start spells (0 if none)
//!   and makes the status 1, with a message.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// Formats into `out`; returns the first error message (the status is then 1).
pub fn printf(format: &str, args: &[&str], out: &mut Vec<u8>) -> Option<String> {
    let mut err = None;
    let mut i = 0;
    loop {
        let start = i;
        if !once(format.as_bytes(), args, &mut i, out, &mut err) {
            // `\c`: stop.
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
                        let s = arg.unwrap_or("").as_bytes();
                        let mut j = 0;
                        let mut stop = false;
                        while j < s.len() {
                            if s[j] == b'\\' {
                                j += 1;
                                if escape(s, &mut j, &mut v, true) {
                                    stop = true;
                                    break;
                                }
                            } else {
                                v.push(s[j]);
                                j += 1;
                            }
                        }
                        spec.pad(&v, true, out);
                        if stop {
                            return false;
                        }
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
