//! Named character classes (`[:alpha:]`, `\w`, ...), shared by regular expressions and `tr`.
//!
//! Two flavours: `unicode` (regular expressions: letters, digits of every script for
//! `alpha`/`alnum`/`upper`/`lower`/`word`, Unicode white space for `space`) and ASCII (`tr`,
//! the C locale, like the classic byte-oriented tool). `digit`, `xdigit`, `punct`, `blank`
//! and `cntrl` are ASCII in both. Invalid bytes belong to no class.

use crate::utf8::INVALID;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Named {
    Alpha,
    Digit,
    Alnum,
    Upper,
    Lower,
    Space,
    Blank,
    Punct,
    Print,
    Graph,
    Cntrl,
    Xdigit,
    /// `\w`: alphanumeric or `_`.
    Word,
}

const ALL: [Named; 13] = [
    Named::Alpha,
    Named::Digit,
    Named::Alnum,
    Named::Upper,
    Named::Lower,
    Named::Space,
    Named::Blank,
    Named::Punct,
    Named::Print,
    Named::Graph,
    Named::Cntrl,
    Named::Xdigit,
    Named::Word,
];

impl Named {
    /// The class called `name` in `[:name:]`.
    pub fn parse(name: &[u8]) -> Option<Named> {
        Some(match name {
            b"alpha" => Named::Alpha,
            b"digit" => Named::Digit,
            b"alnum" => Named::Alnum,
            b"upper" => Named::Upper,
            b"lower" => Named::Lower,
            b"space" => Named::Space,
            b"blank" => Named::Blank,
            b"punct" => Named::Punct,
            b"print" => Named::Print,
            b"graph" => Named::Graph,
            b"cntrl" => Named::Cntrl,
            b"xdigit" => Named::Xdigit,
            _ => return None,
        })
    }

    pub fn bit(self) -> u16 {
        1 << self as u8
    }

    /// The classes whose bits are set in `bits`.
    pub fn from_bits(bits: u16) -> impl Iterator<Item = Named> {
        ALL.into_iter().filter(move |n| bits & n.bit() != 0)
    }

    /// Whether the class can hold non-ASCII characters in the Unicode flavour.
    pub fn has_non_ascii(self) -> bool {
        matches!(
            self,
            Named::Alpha
                | Named::Alnum
                | Named::Upper
                | Named::Lower
                | Named::Space
                | Named::Print
                | Named::Graph
                | Named::Word
        )
    }

    pub fn matches(self, u: u32, unicode: bool) -> bool {
        if u >= INVALID {
            return false;
        }
        if u < 0x80 {
            let b = u as u8;
            return match self {
                Named::Alpha => b.is_ascii_alphabetic(),
                Named::Digit => b.is_ascii_digit(),
                Named::Alnum => b.is_ascii_alphanumeric(),
                Named::Upper => b.is_ascii_uppercase(),
                Named::Lower => b.is_ascii_lowercase(),
                Named::Space => matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0B | 0x0C),
                Named::Blank => b == b' ' || b == b'\t',
                Named::Punct => b.is_ascii_punctuation(),
                Named::Print => (0x20..0x7F).contains(&b),
                Named::Graph => b.is_ascii_graphic(),
                Named::Cntrl => b.is_ascii_control(),
                Named::Xdigit => b.is_ascii_hexdigit(),
                Named::Word => b.is_ascii_alphanumeric() || b == b'_',
            };
        }
        if !unicode {
            return false;
        }
        let Some(c) = char::from_u32(u) else {
            return false;
        };
        match self {
            Named::Alpha => c.is_alphabetic(),
            Named::Alnum | Named::Word => c.is_alphanumeric(),
            Named::Upper => c.is_uppercase(),
            Named::Lower => c.is_lowercase(),
            Named::Space => c.is_whitespace(),
            Named::Print => !c.is_control(),
            Named::Graph => !c.is_control() && !c.is_whitespace(),
            Named::Digit | Named::Blank | Named::Punct | Named::Cntrl | Named::Xdigit => false,
        }
    }
}

/// `\w` in the Unicode flavour (word boundaries).
#[inline]
pub fn is_word(u: u32) -> bool {
    Named::Word.matches(u, true)
}
