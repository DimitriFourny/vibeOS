//! A tolerant HTML tokenizer in the spirit of the WHATWG rules, fed decoded text in pieces.
//!
//! It produces text runs and tags (start or end, lower-cased names, attributes with
//! character references decoded) and drops comments, doctypes, `<?...>` and `<![CDATA[...]]>`
//! (bogus comments). `script`, `style`, `xmp`, `iframe`, `noembed`, `noframes` and
//! `noscript` hold raw text up to their end tag; `title` and `textarea` hold text with
//! character references; `plaintext` takes the rest of the document. Every state is a
//! character-level state machine, so a piece may end anywhere (in a tag, a reference, an end
//! tag of raw text) and the result does not depend on where the input was cut.
//!
//! Limits: tag and attribute names keep their first [`MAX_NAME`] characters, a value its first
//! [`MAX_VALUE`] (then flagged `truncated`), a tag its first [`MAX_ATTRS`] attributes; the
//! rest is consumed and ignored. Work is linear in the input.

use alloc::string::String;
use alloc::vec::Vec;

use crate::entities;

pub const MAX_NAME: usize = 64;
pub const MAX_VALUE: usize = 8192;
pub const MAX_ATTRS: usize = 32;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Attr {
    pub name: String,
    pub value: String,
    /// The value was longer than [`MAX_VALUE`] (a cut URL is not a URL).
    pub truncated: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tag {
    pub end: bool,
    pub name: String,
    pub attrs: Vec<Attr>,
    pub self_closing: bool,
}

impl Tag {
    /// The first attribute of that name (later duplicates are ignored, as in browsers).
    pub fn attr(&self, name: &str) -> Option<&Attr> {
        self.attrs.iter().find(|a| a.name == name)
    }

    pub fn value(&self, name: &str) -> Option<&str> {
        self.attr(name).map(|a| a.value.as_str())
    }
}

/// Where tokens go.
pub trait Sink {
    fn text(&mut self, s: &str);
    fn tag(&mut self, t: &Tag);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Data,
    TagOpen,
    EndTagOpen,
    TagName,
    BeforeAttrName,
    AttrName,
    AfterAttrName,
    BeforeAttrValue,
    /// Quote byte, or 0 for unquoted.
    AttrValue(u8),
    AfterAttrValueQuoted,
    SelfClosing,
    MarkupOpen,
    MarkupDash,
    Comment,
    Bogus,
    Raw,
    RawLt,
    RawEnd,
    Plain,
    CharRef,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ret {
    Data,
    Raw,
    Attr,
}

pub struct Tokenizer {
    state: State,
    tag: Tag,
    /// Attributes past the limit, or a name past its limit: characters are dropped.
    skip_attr: bool,
    text: String,
    /// Raw-text element being read: its name, and whether references are decoded.
    raw: String,
    rcdata: bool,
    /// `</` + the part of the raw element's name matched so far.
    raw_end: String,
    matched: usize,
    /// Consecutive `-` in a comment (starts at 2: `<!-->` ends at once), and a `!` after them.
    dashes: u8,
    bang: bool,
    /// The reference being read (without `&`) and where its result goes.
    cref: String,
    cref_ret: Ret,
    /// The quote of the attribute value a reference interrupted (0: unquoted).
    attr_q: u8,
}

impl Default for Tokenizer {
    fn default() -> Self {
        Self::new()
    }
}

fn ws(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\x0c' | '\r')
}

fn raw_kind(name: &str) -> Option<bool> {
    match name {
        "script" | "style" | "xmp" | "iframe" | "noembed" | "noframes" | "noscript" => Some(false),
        "title" | "textarea" => Some(true),
        _ => None,
    }
}

impl Tokenizer {
    pub fn new() -> Tokenizer {
        Tokenizer {
            state: State::Data,
            tag: Tag::default(),
            skip_attr: false,
            text: String::new(),
            raw: String::new(),
            rcdata: false,
            raw_end: String::new(),
            matched: 0,
            dashes: 0,
            bang: false,
            cref: String::new(),
            cref_ret: Ret::Data,
            attr_q: 0,
        }
    }

    fn flush(&mut self, sink: &mut dyn Sink) {
        if !self.text.is_empty() {
            sink.text(&self.text);
            self.text.clear();
        }
    }

    fn new_tag(&mut self, end: bool) {
        self.tag.end = end;
        self.tag.name.clear();
        self.tag.attrs.clear();
        self.tag.self_closing = false;
        self.skip_attr = false;
    }

    fn new_attr(&mut self) {
        if self.tag.attrs.len() < MAX_ATTRS {
            self.tag.attrs.push(Attr::default());
            self.skip_attr = false;
        } else {
            self.skip_attr = true;
        }
    }

    fn attr_name(&mut self, c: char) {
        if self.skip_attr {
            return;
        }
        if let Some(a) = self.tag.attrs.last_mut()
            && a.name.len() < MAX_NAME
        {
            a.name.push(c.to_ascii_lowercase());
        }
    }

    fn attr_value(&mut self, c: char) {
        if self.skip_attr {
            return;
        }
        if let Some(a) = self.tag.attrs.last_mut() {
            if a.value.len() + c.len_utf8() <= MAX_VALUE {
                a.value.push(c);
            } else {
                a.truncated = true;
            }
        }
    }

    fn emit_tag(&mut self, sink: &mut dyn Sink) {
        self.flush(sink);
        self.state = State::Data;
        if self.tag.end {
            // Attributes of end tags mean nothing.
            self.tag.attrs.clear();
        }
        sink.tag(&self.tag);
        if !self.tag.end {
            if self.tag.name == "plaintext" {
                self.state = State::Plain;
            } else if let Some(rc) = raw_kind(&self.tag.name) {
                self.raw.clear();
                self.raw.push_str(&self.tag.name);
                self.rcdata = rc;
                self.state = State::Raw;
            }
        }
    }

    /// Feeds a piece of decoded text.
    pub fn feed(&mut self, s: &str, sink: &mut dyn Sink) {
        let mut pos = 0;
        while pos < s.len() {
            let rest = &s[pos..];
            // Fast paths: runs of plain text.
            let stop: Option<&[char]> = match self.state {
                State::Data => Some(&['<', '&']),
                State::Raw if self.rcdata => Some(&['<', '&']),
                State::Raw => Some(&['<']),
                State::Plain => Some(&[]),
                _ => None,
            };
            if let Some(stop) = stop {
                let k = rest.find(stop).unwrap_or(rest.len());
                if k > 0 {
                    self.text.push_str(&rest[..k]);
                    pos += k;
                    if self.text.len() > 16 * 1024 {
                        self.flush(sink);
                    }
                    continue;
                }
            }
            let c = rest.chars().next().unwrap_or('\u{FFFD}');
            if self.step(c, sink) {
                pos += c.len_utf8();
            }
        }
        if matches!(self.state, State::Data | State::Raw | State::Plain) {
            self.flush(sink);
        }
    }

    /// The end of the input.
    pub fn finish(&mut self, sink: &mut dyn Sink) {
        match self.state {
            State::CharRef => {
                self.end_ref(None);
            }
            State::TagOpen => self.text.push('<'),
            State::RawLt => self.text.push('<'),
            State::RawEnd => {
                let b = core::mem::take(&mut self.raw_end);
                self.text.push_str(&b);
            }
            _ => {}
        }
        // An unfinished tag or comment is dropped (as the WHATWG rules do at EOF).
        self.flush(sink);
        self.state = State::Data;
    }

    /// One character; `false` = reconsume it in the new state.
    fn step(&mut self, c: char, sink: &mut dyn Sink) -> bool {
        match self.state {
            State::Data => match c {
                '<' => self.state = State::TagOpen,
                '&' => self.start_ref(Ret::Data),
                c => self.text.push(c),
            },
            State::Plain => self.text.push(c),
            State::TagOpen => match c {
                c if c.is_ascii_alphabetic() => {
                    self.new_tag(false);
                    self.state = State::TagName;
                    return false;
                }
                '!' => self.state = State::MarkupOpen,
                '/' => self.state = State::EndTagOpen,
                '?' => self.state = State::Bogus,
                _ => {
                    self.text.push('<');
                    self.state = State::Data;
                    return false;
                }
            },
            State::EndTagOpen => match c {
                c if c.is_ascii_alphabetic() => {
                    self.new_tag(true);
                    self.state = State::TagName;
                    return false;
                }
                '>' => self.state = State::Data,
                _ => self.state = State::Bogus,
            },
            State::TagName => match c {
                c if ws(c) => self.state = State::BeforeAttrName,
                '/' => self.state = State::SelfClosing,
                '>' => self.emit_tag(sink),
                c => {
                    if self.tag.name.len() < MAX_NAME {
                        self.tag.name.push(c.to_ascii_lowercase());
                    }
                }
            },
            State::BeforeAttrName => match c {
                c if ws(c) => {}
                '/' | '>' => {
                    self.state = State::AfterAttrName;
                    return false;
                }
                '=' => {
                    self.new_attr();
                    self.attr_name('=');
                    self.state = State::AttrName;
                }
                _ => {
                    self.new_attr();
                    self.state = State::AttrName;
                    return false;
                }
            },
            State::AttrName => match c {
                c if ws(c) || c == '/' || c == '>' => {
                    self.state = State::AfterAttrName;
                    return false;
                }
                '=' => self.state = State::BeforeAttrValue,
                c => self.attr_name(c),
            },
            State::AfterAttrName => match c {
                c if ws(c) => {}
                '/' => self.state = State::SelfClosing,
                '=' => self.state = State::BeforeAttrValue,
                '>' => self.emit_tag(sink),
                _ => {
                    self.new_attr();
                    self.state = State::AttrName;
                    return false;
                }
            },
            State::BeforeAttrValue => match c {
                c if ws(c) => {}
                '"' => self.state = State::AttrValue(b'"'),
                '\'' => self.state = State::AttrValue(b'\''),
                '>' => self.emit_tag(sink),
                _ => {
                    self.state = State::AttrValue(0);
                    return false;
                }
            },
            State::AttrValue(q) => match c {
                '&' => {
                    self.attr_q = q;
                    self.start_ref(Ret::Attr);
                }
                c if q != 0 && c as u32 == q as u32 => self.state = State::AfterAttrValueQuoted,
                c if q == 0 && ws(c) => self.state = State::BeforeAttrName,
                '>' if q == 0 => self.emit_tag(sink),
                c => self.attr_value(c),
            },
            State::AfterAttrValueQuoted => match c {
                c if ws(c) => self.state = State::BeforeAttrName,
                '/' => self.state = State::SelfClosing,
                '>' => self.emit_tag(sink),
                _ => {
                    self.state = State::BeforeAttrName;
                    return false;
                }
            },
            State::SelfClosing => match c {
                '>' => {
                    self.tag.self_closing = true;
                    self.emit_tag(sink);
                }
                _ => {
                    self.state = State::BeforeAttrName;
                    return false;
                }
            },
            State::MarkupOpen => match c {
                '-' => self.state = State::MarkupDash,
                '>' => self.state = State::Data,
                _ => self.state = State::Bogus,
            },
            State::MarkupDash => match c {
                '-' => {
                    self.dashes = 2;
                    self.bang = false;
                    self.state = State::Comment;
                }
                '>' => self.state = State::Data,
                _ => self.state = State::Bogus,
            },
            State::Comment => match c {
                '>' if self.dashes >= 2 || self.bang => self.state = State::Data,
                '-' => {
                    self.dashes = (self.dashes + 1).min(2);
                    self.bang = false;
                }
                '!' if self.dashes >= 2 => {
                    self.bang = true;
                    self.dashes = 0;
                }
                _ => {
                    self.dashes = 0;
                    self.bang = false;
                }
            },
            State::Bogus => {
                if c == '>' {
                    self.state = State::Data;
                }
            }
            State::Raw => match c {
                '<' => self.state = State::RawLt,
                '&' if self.rcdata => self.start_ref(Ret::Raw),
                c => self.text.push(c),
            },
            State::RawLt => {
                if c == '/' {
                    self.raw_end.clear();
                    self.raw_end.push_str("</");
                    self.matched = 0;
                    self.state = State::RawEnd;
                } else {
                    self.text.push('<');
                    self.state = State::Raw;
                    return false;
                }
            }
            State::RawEnd => {
                let want = self.raw.as_bytes().get(self.matched).copied();
                if c.is_ascii_alphabetic() && want == Some(c.to_ascii_lowercase() as u8) {
                    self.matched += 1;
                    self.raw_end.push(c);
                } else if self.matched == self.raw.len() && (ws(c) || c == '/' || c == '>') {
                    self.new_tag(true);
                    self.tag.name.push_str(&self.raw);
                    self.state = State::BeforeAttrName;
                    return false;
                } else {
                    let b = core::mem::take(&mut self.raw_end);
                    self.text.push_str(&b);
                    self.raw_end = b;
                    self.state = State::Raw;
                    return false;
                }
            }
            State::CharRef => return self.ref_char(c),
        }
        true
    }

    fn start_ref(&mut self, ret: Ret) {
        self.cref.clear();
        self.cref_ret = ret;
        self.state = State::CharRef;
    }

    fn out(&mut self, s: &str) {
        if self.cref_ret == Ret::Attr {
            for c in s.chars() {
                self.attr_value(c);
            }
        } else {
            self.text.push_str(s);
        }
    }

    fn out_char(&mut self, c: char) {
        let mut b = [0u8; 4];
        self.out(c.encode_utf8(&mut b));
    }

    /// A character of a reference; `false` = reconsume it after the reference.
    fn ref_char(&mut self, c: char) -> bool {
        let numeric = self.cref.starts_with('#');
        let take = if numeric {
            let hex = self.cref.starts_with("#x") || self.cref.starts_with("#X");
            if self.cref.len() == 1 && (c == 'x' || c == 'X') {
                true
            } else if hex {
                c.is_ascii_hexdigit()
            } else {
                c.is_ascii_digit()
            }
        } else if self.cref.is_empty() && c == '#' {
            true
        } else {
            c.is_ascii_alphanumeric() && self.cref.len() < entities::MAX_NAME
        };
        if take {
            // Long digit runs: keep consuming, the value saturates.
            if !(numeric && self.cref.len() > 24) {
                self.cref.push(c);
            }
            return true;
        }
        let consumed = self.end_ref(Some(c));
        self.state = self.resume_state();
        consumed
    }

    /// The state after a reference: the one it came from.
    fn resume_state(&self) -> State {
        match self.cref_ret {
            Ret::Attr => State::AttrValue(self.attr_q),
            Ret::Raw => State::Raw,
            Ret::Data => State::Data,
        }
    }

    /// Resolves the reference before `next` (`None` at the end of the input). Returns whether
    /// `next` was consumed (the `;`).
    fn end_ref(&mut self, next: Option<char>) -> bool {
        let r = core::mem::take(&mut self.cref);
        if let Some(digits) = r.strip_prefix('#') {
            let (hex, digits) = match digits.strip_prefix(['x', 'X']) {
                Some(d) => (true, d),
                None => (false, digits),
            };
            if digits.is_empty() {
                self.out("&");
                self.out(&r);
                return false;
            }
            let radix = if hex { 16 } else { 10 };
            let mut v: u32 = 0;
            for d in digits.chars() {
                v = v
                    .saturating_mul(radix)
                    .saturating_add(d.to_digit(radix).unwrap_or(0));
            }
            self.out_char(entities::numeric(v.min(0x110000)));
            return next == Some(';');
        }
        if r.is_empty() {
            self.out("&");
            return false;
        }
        if next == Some(';')
            && let Some(ch) = entities::lookup(&r)
        {
            self.out_char(ch);
            return true;
        }
        if let Some((len, ch)) = entities::longest_legacy_prefix(&r) {
            let after = r[len..].chars().next().or(next);
            let in_attr = self.cref_ret == Ret::Attr;
            if in_attr && after.is_some_and(|a| a.is_ascii_alphanumeric() || a == '=') {
                self.out("&");
                self.out(&r);
                return false;
            }
            self.out_char(ch);
            self.out(&r[len..]);
            return false;
        }
        self.out("&");
        self.out(&r);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;
    use alloc::vec;

    #[derive(Default)]
    struct Rec(Vec<String>);

    impl Sink for Rec {
        fn text(&mut self, s: &str) {
            match self.0.last_mut() {
                Some(l) if l.starts_with('"') => {
                    l.pop();
                    l.push_str(s);
                    l.push('"');
                }
                _ => self.0.push(format!("\"{s}\"")),
            }
        }
        fn tag(&mut self, t: &Tag) {
            let mut s = format!("<{}{}", if t.end { "/" } else { "" }, t.name);
            for a in &t.attrs {
                s.push_str(&format!(" {}={:?}", a.name, a.value));
            }
            if t.self_closing {
                s.push('/');
            }
            s.push('>');
            self.0.push(s);
        }
    }

    fn toks(pieces: &[&str]) -> Vec<String> {
        let mut t = Tokenizer::new();
        let mut r = Rec::default();
        for p in pieces {
            t.feed(p, &mut r);
        }
        t.finish(&mut r);
        r.0
    }

    /// Same tokens whatever the cut: every split point of `s`, and one character at a time.
    fn all_cuts(s: &str) -> Vec<String> {
        let whole = toks(&[s]);
        for (i, _) in s.char_indices().skip(1) {
            assert_eq!(toks(&[&s[..i], &s[i..]]), whole, "cut at {i} of {s:?}");
        }
        let chars: Vec<String> = s.chars().map(String::from).collect();
        let refs: Vec<&str> = chars.iter().map(String::as_str).collect();
        assert_eq!(toks(&refs), whole, "char by char: {s:?}");
        whole
    }

    #[test]
    fn tags_and_attributes() {
        assert_eq!(
            all_cuts("<P Class=x id='a b' data-x=\"1>2\" hidden>Hi</p >"),
            vec![
                "<p class=\"x\" id=\"a b\" data-x=\"1>2\" hidden=\"\">",
                "\"Hi\"",
                "</p>"
            ]
        );
        assert_eq!(
            all_cuts("<br/><img src=a.png />"),
            vec!["<br/>", "<img src=\"a.png\"/>"]
        );
        assert_eq!(all_cuts("a < b <3 </ x>"), vec!["\"a < b <3 \""]);
        assert_eq!(
            all_cuts("<a href=x?a=1&amp;b=2&copy=3>"),
            vec!["<a href=\"x?a=1&b=2&copy=3\">"]
        );
        assert_eq!(
            all_cuts("<a title=\"&copy 2024\">"),
            vec!["<a title=\"© 2024\">"]
        );
    }

    #[test]
    fn comments_and_doctype() {
        assert_eq!(
            all_cuts(
                "<!DOCTYPE html>a<!-- x <b> -->b<!-->c<!--->d<!-- y --!>e<?php x ?>f<![CDATA[g]]>h"
            ),
            vec!["\"abcdefh\""]
        );
        assert_eq!(all_cuts("x<!-- never closed <p>"), vec!["\"x\""]);
    }

    #[test]
    fn raw_text() {
        assert_eq!(
            all_cuts("<script>if (a<b && c) document.write('</scr'+'ipt>')</script >x"),
            vec![
                "<script>",
                "\"if (a<b && c) document.write('</scr'+'ipt>')\"",
                "</script>",
                "\"x\""
            ]
        );
        assert_eq!(
            all_cuts("<title>A &amp; B <i>c</i></TITLE>"),
            vec!["<title>", "\"A & B <i>c</i>\"", "</title>"]
        );
        assert_eq!(
            all_cuts("<style>p{}</styl"),
            vec!["<style>", "\"p{}</styl\""]
        );
        assert_eq!(
            all_cuts("<plaintext><b>x</plaintext>"),
            vec!["<plaintext>", "\"<b>x</plaintext>\""]
        );
    }

    #[test]
    fn references() {
        assert_eq!(
            all_cuts(
                "&lt;&gt;&amp;&eacute;&#233;&#xE9;&#X20ac;&#128;&#0;&#x110000;&nosuch;&;&#;&#x;&notit;&copy2"
            ),
            vec!["\"<>&ééé€€\u{FFFD}\u{FFFD}&nosuch;&;&#;&#x;¬it;©2\""]
        );
        assert_eq!(all_cuts("a &amp"), vec!["\"a &\""]);
        assert_eq!(all_cuts("&#99999999999999999999999;"), vec!["\"\u{FFFD}\""]);
    }

    #[test]
    fn limits() {
        let long = "x".repeat(MAX_VALUE + 10);
        let mut t = Tokenizer::new();
        struct L(Vec<Tag>);
        impl Sink for L {
            fn text(&mut self, _: &str) {}
            fn tag(&mut self, t: &Tag) {
                self.0.push(t.clone());
            }
        }
        let mut l = L(Vec::new());
        let attrs: String = (0..100).map(|i| format!(" a{i}=1")).collect();
        t.feed(
            &format!("<a href=\"{long}\"{attrs}><{}>", "q".repeat(500)),
            &mut l,
        );
        assert_eq!(l.0[0].attrs.len(), MAX_ATTRS);
        assert!(l.0[0].attrs[0].truncated);
        assert_eq!(l.0[0].attrs[0].value.len(), MAX_VALUE);
        assert_eq!(l.0[1].name.len(), MAX_NAME);
    }
}
