//! The parser: recursive descent over bytes, depth-limited, no panics.

use alloc::string::String;
use alloc::vec::Vec;

use crate::{Error, ErrorKind, Limits, Number, Object, Value};

/// Parses one JSON document with the default [`Limits`].
pub fn parse(input: &[u8]) -> Result<Value, Error> {
    parse_with(input, Limits::default())
}

pub fn parse_str(input: &str) -> Result<Value, Error> {
    parse(input.as_bytes())
}

/// Parses one JSON document (surrounding whitespace allowed, nothing else).
pub fn parse_with(input: &[u8], limits: Limits) -> Result<Value, Error> {
    if input.len() > limits.max_size {
        return Err(Error {
            kind: ErrorKind::TooLarge,
            offset: limits.max_size,
        });
    }
    let mut p = Parser {
        b: input,
        i: 0,
        depth_left: limits.max_depth,
    };
    p.ws();
    let v = p.value()?;
    p.ws();
    if p.i != p.b.len() {
        return Err(p.err(ErrorKind::TrailingData));
    }
    Ok(v)
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
    depth_left: usize,
}

/// Objects with more keys than this are checked for duplicates by sorting.
const LINEAR_KEYS: usize = 16;

impl Parser<'_> {
    fn err(&self, kind: ErrorKind) -> Error {
        Error {
            kind,
            offset: self.i,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn ws(&mut self) {
        while let Some(b' ' | b'\t' | b'\n' | b'\r') = self.peek() {
            self.i += 1;
        }
    }

    fn eat(&mut self, c: u8) -> Result<(), Error> {
        match self.peek() {
            Some(x) if x == c => {
                self.i += 1;
                Ok(())
            }
            Some(_) => Err(self.err(ErrorKind::UnexpectedByte)),
            None => Err(self.err(ErrorKind::UnexpectedEnd)),
        }
    }

    fn literal(&mut self, word: &[u8], v: Value) -> Result<Value, Error> {
        for &c in word {
            self.eat(c)?;
        }
        Ok(v)
    }

    fn value(&mut self) -> Result<Value, Error> {
        match self.peek() {
            None => Err(self.err(ErrorKind::UnexpectedEnd)),
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => self.string().map(Value::String),
            Some(b't') => self.literal(b"true", Value::Bool(true)),
            Some(b'f') => self.literal(b"false", Value::Bool(false)),
            Some(b'n') => self.literal(b"null", Value::Null),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(_) => Err(self.err(ErrorKind::UnexpectedByte)),
        }
    }

    fn enter(&mut self) -> Result<(), Error> {
        if self.depth_left == 0 {
            return Err(self.err(ErrorKind::TooDeep));
        }
        self.depth_left -= 1;
        Ok(())
    }

    fn array(&mut self) -> Result<Value, Error> {
        self.enter()?;
        self.i += 1;
        let mut a = Vec::new();
        self.ws();
        if self.peek() == Some(b']') {
            self.i += 1;
            self.depth_left += 1;
            return Ok(Value::Array(a));
        }
        loop {
            self.ws();
            a.push(self.value()?);
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    break;
                }
                Some(_) => return Err(self.err(ErrorKind::UnexpectedByte)),
                None => return Err(self.err(ErrorKind::UnexpectedEnd)),
            }
        }
        self.depth_left += 1;
        Ok(Value::Array(a))
    }

    fn object(&mut self) -> Result<Value, Error> {
        self.enter()?;
        let open = self.i;
        self.i += 1;
        let mut o = Object::new();
        self.ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
            self.depth_left += 1;
            return Ok(Value::Object(o));
        }
        loop {
            self.ws();
            if self.peek() != Some(b'"') {
                return Err(self.err(if self.peek().is_none() {
                    ErrorKind::UnexpectedEnd
                } else {
                    ErrorKind::UnexpectedByte
                }));
            }
            let key_at = self.i;
            let k = self.string()?;
            if o.len() < LINEAR_KEYS && o.get(&k).is_some() {
                return Err(Error {
                    kind: ErrorKind::DuplicateKey,
                    offset: key_at,
                });
            }
            self.ws();
            self.eat(b':')?;
            self.ws();
            let v = self.value()?;
            o.push_unchecked(k, v);
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    break;
                }
                Some(_) => return Err(self.err(ErrorKind::UnexpectedByte)),
                None => return Err(self.err(ErrorKind::UnexpectedEnd)),
            }
        }
        if o.len() > LINEAR_KEYS {
            let mut keys: Vec<&str> = o.keys().collect();
            keys.sort_unstable();
            if keys.windows(2).any(|w| w[0] == w[1]) {
                return Err(Error {
                    kind: ErrorKind::DuplicateKey,
                    offset: open,
                });
            }
        }
        self.depth_left += 1;
        Ok(Value::Object(o))
    }

    fn number(&mut self) -> Result<Value, Error> {
        let start = self.i;
        let n = number_len(&self.b[start..]).ok_or(Error {
            kind: ErrorKind::InvalidNumber,
            offset: start,
        })?;
        self.i += n;
        // Digits, signs, '.', 'e': ASCII, so the slice is valid UTF-8.
        let text = core::str::from_utf8(&self.b[start..self.i]).map_err(|_| Error {
            kind: ErrorKind::InvalidNumber,
            offset: start,
        })?;
        Ok(Value::Number(Number(text.into())))
    }

    fn hex4(&mut self) -> Result<u32, Error> {
        let mut v = 0u32;
        for _ in 0..4 {
            let d = match self.peek() {
                Some(c @ b'0'..=b'9') => c - b'0',
                Some(c @ b'a'..=b'f') => c - b'a' + 10,
                Some(c @ b'A'..=b'F') => c - b'A' + 10,
                Some(_) => return Err(self.err(ErrorKind::InvalidEscape)),
                None => return Err(self.err(ErrorKind::UnexpectedEnd)),
            };
            v = v << 4 | d as u32;
            self.i += 1;
        }
        Ok(v)
    }

    /// A string literal (the cursor is on its opening quote).
    fn string(&mut self) -> Result<String, Error> {
        self.i += 1;
        let mut out: Option<String> = None;
        let mut run = self.i;
        loop {
            let Some(c) = self.peek() else {
                return Err(self.err(ErrorKind::UnexpectedEnd));
            };
            match c {
                b'"' => {
                    let tail = utf8(&self.b[run..self.i], run)?;
                    self.i += 1;
                    return Ok(match out {
                        Some(mut s) => {
                            s.push_str(tail);
                            s
                        }
                        None => String::from(tail),
                    });
                }
                0..=0x1f => return Err(self.err(ErrorKind::ControlInString)),
                b'\\' => {
                    let s = out.get_or_insert_with(String::new);
                    s.push_str(utf8(&self.b[run..self.i], run)?);
                    let at = self.i;
                    self.i += 1;
                    let Some(e) = self.peek() else {
                        return Err(self.err(ErrorKind::UnexpectedEnd));
                    };
                    self.i += 1;
                    let ch = match e {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let hi = self.hex4()?;
                            let cp = if (0xD800..0xDC00).contains(&hi) {
                                // A high surrogate must be followed by `\u` + a low one.
                                if self.b.get(self.i..self.i + 2) != Some(b"\\u") {
                                    return Err(Error {
                                        kind: ErrorKind::LoneSurrogate,
                                        offset: at,
                                    });
                                }
                                self.i += 2;
                                let lo = self.hex4()?;
                                if !(0xDC00..0xE000).contains(&lo) {
                                    return Err(Error {
                                        kind: ErrorKind::LoneSurrogate,
                                        offset: at,
                                    });
                                }
                                0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                            } else if (0xDC00..0xE000).contains(&hi) {
                                return Err(Error {
                                    kind: ErrorKind::LoneSurrogate,
                                    offset: at,
                                });
                            } else {
                                hi
                            };
                            char::from_u32(cp).ok_or(Error {
                                kind: ErrorKind::InvalidEscape,
                                offset: at,
                            })?
                        }
                        _ => {
                            return Err(Error {
                                kind: ErrorKind::InvalidEscape,
                                offset: at,
                            });
                        }
                    };
                    s.push(ch);
                    run = self.i;
                }
                _ => self.i += 1,
            }
        }
    }
}

fn utf8(b: &[u8], base: usize) -> Result<&str, Error> {
    core::str::from_utf8(b).map_err(|e| Error {
        kind: ErrorKind::InvalidUtf8,
        offset: base + e.valid_up_to(),
    })
}

/// Length of the JSON number at the start of `b` (`None` if there is none, or it is
/// malformed: `-`, `01`, `1.`, `1e`, `.5`).
pub(crate) fn number_len(b: &[u8]) -> Option<usize> {
    let mut i = 0;
    let digits = |i: &mut usize| {
        let s = *i;
        while b.get(*i).is_some_and(u8::is_ascii_digit) {
            *i += 1;
        }
        *i - s
    };
    if b.first() == Some(&b'-') {
        i += 1;
    }
    match b.get(i) {
        Some(b'0') => i += 1,
        Some(b'1'..=b'9') => {
            digits(&mut i);
        }
        _ => return None,
    }
    if b.get(i) == Some(&b'.') {
        i += 1;
        if digits(&mut i) == 0 {
            return None;
        }
    }
    if let Some(b'e' | b'E') = b.get(i) {
        i += 1;
        if let Some(b'+' | b'-') = b.get(i) {
            i += 1;
        }
        if digits(&mut i) == 0 {
            return None;
        }
    }
    // "01": a digit right after a leading zero is not a continuation, it is an error.
    if b.get(i).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    Some(i)
}
