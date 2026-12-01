//! The shell language: tokenizer and parser (pure: no I/O, no allocation beyond the result).
//!
//! ```text
//! list      := and_or { (';' | '&' | newline) and_or } [';' | '&']
//! and_or    := pipeline { ('&&' | '||') pipeline }
//! pipeline  := command { '|' command }                  (at most PIPELINE_MAX commands)
//! command   := { NAME=word } { word | redirection }    (at least one of them)
//! redirection := ('>' | '>>' | '<') word
//! word      := { plain | 'single' | "double" | \c | $NAME | ${NAME} | $? }
//! ```
//!
//! * Quoting is the shell's historical one: `'...'` is literal, `"..."` groups and expands
//!   `$`, `\` takes the next character literally (outside single quotes).
//! * `#` at the start of a word starts a comment to the end of the line.
//! * `&` runs the and-or list before it in the background; newlines separate like `;`, and
//!   blank lines are fine.
//! * There is one output stream per program: `2>` is refused with an explanation rather than
//!   being read as the word `2` and a redirection.
//! * Deliberately absent: `if`/`for`/`while`, functions, subshells `( )`, command
//!   substitution, here-documents, field splitting of `$VAR` (a variable is one word).
//!
//! Errors are values; hostile input (unbalanced quotes, operators in a row, megabytes of
//! text, thousands of `|`) gives an [`Error`], never a panic, in time linear in its length.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

/// Most commands in one pipeline (each is a process with two streams).
pub const PIPELINE_MAX: usize = 16;
/// Longest text parsed at once (a line, a `-c` argument or a script).
pub const TEXT_MAX: usize = 1 << 20;

/// A piece of a word.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Part {
    /// Text; `quoted` when it came from quotes or a `\` escape (no globbing, never removed).
    Lit { text: String, quoted: bool },
    /// `$NAME`, `${NAME}`; `quoted` inside double quotes.
    Var { name: String, quoted: bool },
    /// `$?`.
    Status,
}

/// A word before expansion.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Word {
    pub parts: Vec<Part>,
}

impl Word {
    fn push_char(&mut self, c: char, quoted: bool) {
        if let Some(Part::Lit { text, quoted: q }) = self.parts.last_mut()
            && *q == quoted
        {
            text.push(c);
            return;
        }
        let mut text = String::new();
        text.push(c);
        self.parts.push(Part::Lit { text, quoted });
    }

    /// A quoted empty part (`""`, `''`): the word exists even if empty.
    fn mark_quoted(&mut self) {
        if !matches!(self.parts.last(), Some(Part::Lit { quoted: true, .. })) {
            self.parts.push(Part::Lit {
                text: String::new(),
                quoted: true,
            });
        }
    }

    /// The text when the word has no expansions and no quoting (for keywords, assignments).
    pub fn plain(&self) -> Option<&str> {
        match self.parts.as_slice() {
            [
                Part::Lit {
                    text,
                    quoted: false,
                },
            ] => Some(text),
            _ => None,
        }
    }

    /// Expands variables (`lookup`) and `$?` (`status`). Returns the text, the glob pattern
    /// (the text with quoted `*?[\` escaped by `\`) when an unquoted `*` or `?` occurs, and
    /// whether the word vanishes (nothing quoted and it expanded to nothing, like an unset
    /// `$X`).
    pub fn expand(&self, lookup: &mut dyn FnMut(&str) -> Option<String>, status: i32) -> Expanded {
        let mut e = Expanded::default();
        let mut pattern = String::new();
        let mut glob = false;
        let mut any_quoted = false;
        for p in &self.parts {
            match p {
                Part::Lit { text, quoted } => {
                    any_quoted |= *quoted;
                    e.text.push_str(text);
                    if *quoted {
                        escape_into(text, &mut pattern);
                    } else {
                        glob |= text.contains(['*', '?']);
                        // `[` is not special here; escape it and `\` so the matcher does not
                        // read them as syntax.
                        for c in text.chars() {
                            if matches!(c, '\\' | '[') {
                                pattern.push('\\');
                            }
                            pattern.push(c);
                        }
                    }
                }
                Part::Var { name, quoted } => {
                    any_quoted |= *quoted;
                    let v = lookup(name).unwrap_or_default();
                    // A variable's value is never a pattern.
                    escape_into(&v, &mut pattern);
                    e.text.push_str(&v);
                }
                Part::Status => {
                    let mut b = [0u8; 12];
                    let s = fmt_i32(status, &mut b);
                    pattern.push_str(s);
                    e.text.push_str(s);
                }
            }
        }
        e.vanishes = !any_quoted && e.text.is_empty();
        if glob {
            e.pattern = Some(pattern);
        }
        e
    }
}

fn escape_into(s: &str, out: &mut String) {
    for c in s.chars() {
        if matches!(c, '*' | '?' | '\\' | '[') {
            out.push('\\');
        }
        out.push(c);
    }
}

fn fmt_i32(v: i32, b: &mut [u8; 12]) -> &str {
    let mut i = b.len();
    let mut n = (v as i64).unsigned_abs();
    loop {
        i -= 1;
        b[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    if v < 0 {
        i -= 1;
        b[i] = b'-';
    }
    core::str::from_utf8(&b[i..]).unwrap_or("0")
}

/// A word after expansion.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Expanded {
    pub text: String,
    /// Set when the word holds an unquoted `*` or `?` (see [`crate::glob`]).
    pub pattern: Option<String>,
    pub vanishes: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RedirKind {
    /// `> file`: create or truncate.
    Out,
    /// `>> file`: create or append.
    Append,
    /// `< file`: read.
    In,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Redir {
    pub kind: RedirKind,
    pub target: Word,
}

/// One simple command.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Command {
    /// `NAME=value` words before the command name.
    pub assigns: Vec<(String, Word)>,
    pub words: Vec<Word>,
    pub redirs: Vec<Redir>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pipeline {
    /// One or more (at most [`PIPELINE_MAX`]).
    pub commands: Vec<Command>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Connector {
    /// `&&`: run if the previous status is 0.
    And,
    /// `||`: run if it is not.
    Or,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AndOr {
    pub first: Pipeline,
    pub rest: Vec<(Connector, Pipeline)>,
    /// Ended by `&`.
    pub background: bool,
}

/// What [`parse`] found wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// A `'` or `"` is not closed.
    UnterminatedQuote,
    /// `${` without `}` or with something other than a name inside.
    BadSubstitution,
    /// An operator with no command on one side (the operator).
    Missing(&'static str),
    /// A redirection without a file name (the operator).
    NoTarget(&'static str),
    /// `2>`, `2>>`, `1<`...: there is one output stream.
    NumberedRedirection,
    /// More than [`PIPELINE_MAX`] commands in a pipeline.
    PipelineTooLong,
    /// More than [`TEXT_MAX`] bytes.
    TooLong,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::UnterminatedQuote => f.write_str("unterminated quote"),
            Error::BadSubstitution => f.write_str("bad ${...} substitution"),
            Error::Missing(op) => write!(f, "syntax error: missing command around '{op}'"),
            Error::NoTarget(op) => write!(f, "syntax error: '{op}' needs a file name"),
            Error::NumberedRedirection => f.write_str(
                "numbered redirections (2>) are not supported: programs have one output stream",
            ),
            Error::PipelineTooLong => write!(f, "pipeline longer than {PIPELINE_MAX} commands"),
            Error::TooLong => write!(f, "input longer than {TEXT_MAX} bytes"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Pipe,
    And,
    Or,
    Amp,
    Semi,
    Newline,
    Out,
    Append,
    In,
}

impl Op {
    fn text(self) -> &'static str {
        match self {
            Op::Pipe => "|",
            Op::And => "&&",
            Op::Or => "||",
            Op::Amp => "&",
            Op::Semi => ";",
            Op::Newline => "newline",
            Op::Out => ">",
            Op::Append => ">>",
            Op::In => "<",
        }
    }
}

#[derive(Debug)]
enum Tok {
    Word(Word),
    Op(Op),
}

fn is_name_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn is_name(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// A valid variable name.
pub fn valid_name(s: &str) -> bool {
    let mut it = s.chars();
    it.next().is_some_and(is_name_start) && it.all(is_name)
}

fn tokenize(text: &str) -> Result<Vec<Tok>, Error> {
    let mut toks = Vec::new();
    let mut cur: Option<Word> = None;
    let mut it = text.char_indices().peekable();
    let flush = |cur: &mut Option<Word>, toks: &mut Vec<Tok>| {
        if let Some(w) = cur.take() {
            toks.push(Tok::Word(w));
        }
    };
    while let Some((_, c)) = it.next() {
        match c {
            ' ' | '\t' | '\r' => flush(&mut cur, &mut toks),
            '\n' => {
                flush(&mut cur, &mut toks);
                toks.push(Tok::Op(Op::Newline));
            }
            '#' if cur.is_none() => {
                // Comment: to the end of the line.
                while it.next_if(|&(_, c)| c != '\n').is_some() {}
            }
            '\'' => {
                let w = cur.get_or_insert_with(Word::default);
                w.mark_quoted();
                loop {
                    match it.next() {
                        Some((_, '\'')) => break,
                        Some((_, c)) => w.push_char(c, true),
                        None => return Err(Error::UnterminatedQuote),
                    }
                }
            }
            '"' => {
                let w = cur.get_or_insert_with(Word::default);
                w.mark_quoted();
                loop {
                    match it.next() {
                        Some((_, '"')) => break,
                        Some((_, '\\')) => match it.next() {
                            Some((_, c)) => w.push_char(c, true),
                            None => return Err(Error::UnterminatedQuote),
                        },
                        Some((_, '$')) => dollar(&mut it, w, true)?,
                        Some((_, c)) => w.push_char(c, true),
                        None => return Err(Error::UnterminatedQuote),
                    }
                }
            }
            '\\' => {
                let w = cur.get_or_insert_with(Word::default);
                match it.next() {
                    Some((_, c)) => w.push_char(c, true),
                    // A trailing backslash: nothing (as the shell always did).
                    None => w.mark_quoted(),
                }
            }
            '$' => dollar(&mut it, cur.get_or_insert_with(Word::default), false)?,
            '|' | '&' | ';' | '>' | '<' => {
                if matches!(c, '>' | '<')
                    && let Some(w) = &cur
                    && w.plain()
                        .is_some_and(|t| t.bytes().all(|b| b.is_ascii_digit()))
                {
                    return Err(Error::NumberedRedirection);
                }
                flush(&mut cur, &mut toks);
                let op = match c {
                    '|' if it.next_if(|&(_, c)| c == '|').is_some() => Op::Or,
                    '|' => Op::Pipe,
                    '&' if it.next_if(|&(_, c)| c == '&').is_some() => Op::And,
                    '&' => Op::Amp,
                    ';' => Op::Semi,
                    '>' if it.next_if(|&(_, c)| c == '>').is_some() => Op::Append,
                    '>' => Op::Out,
                    _ => Op::In,
                };
                toks.push(Tok::Op(op));
            }
            c => cur.get_or_insert_with(Word::default).push_char(c, false),
        }
    }
    flush(&mut cur, &mut toks);
    Ok(toks)
}

/// After a `$`: `?`, `{NAME}`, `NAME`, or a literal `$`.
fn dollar(
    it: &mut core::iter::Peekable<core::str::CharIndices>,
    w: &mut Word,
    quoted: bool,
) -> Result<(), Error> {
    match it.peek().map(|&(_, c)| c) {
        Some('?') => {
            it.next();
            w.parts.push(Part::Status);
        }
        Some('{') => {
            it.next();
            let mut name = String::new();
            loop {
                match it.next() {
                    Some((_, '}')) => break,
                    Some((_, c)) if is_name(c) && name.len() < 256 => name.push(c),
                    _ => return Err(Error::BadSubstitution),
                }
            }
            if !valid_name(&name) {
                return Err(Error::BadSubstitution);
            }
            w.parts.push(Part::Var { name, quoted });
        }
        Some(c) if is_name_start(c) => {
            let mut name = String::new();
            while let Some((_, c)) = it.next_if(|&(_, c)| is_name(c)) {
                name.push(c);
            }
            w.parts.push(Part::Var { name, quoted });
        }
        _ => w.push_char('$', quoted),
    }
    Ok(())
}

/// Splits `NAME=value` off a word: the first part must be unquoted text with a valid name
/// before its first `=`.
fn assignment(w: &Word) -> Option<(String, Word)> {
    let Some(Part::Lit {
        text,
        quoted: false,
    }) = w.parts.first()
    else {
        return None;
    };
    let (name, rest) = text.split_once('=')?;
    if !valid_name(name) {
        return None;
    }
    let mut value = Word::default();
    if !rest.is_empty() {
        value.parts.push(Part::Lit {
            text: String::from(rest),
            quoted: false,
        });
    }
    value.parts.extend(w.parts[1..].iter().cloned());
    Some((String::from(name), value))
}

/// Parses a line, a `-c` argument or a whole script.
pub fn parse(text: &str) -> Result<Vec<AndOr>, Error> {
    if text.len() > TEXT_MAX {
        return Err(Error::TooLong);
    }
    let toks = tokenize(text)?;
    let mut list = Vec::new();
    let mut i = 0;
    loop {
        // Blank lines and stray newlines between commands are fine.
        while matches!(toks.get(i), Some(Tok::Op(Op::Newline))) {
            i += 1;
        }
        let Some(t) = toks.get(i) else { break };
        if let Tok::Op(op) = t
            && matches!(op, Op::Semi | Op::Amp | Op::Pipe | Op::And | Op::Or)
        {
            return Err(Error::Missing(op.text()));
        }
        let first = pipeline(&toks, &mut i)?;
        let mut a = AndOr {
            first,
            rest: Vec::new(),
            background: false,
        };
        loop {
            let c = match toks.get(i) {
                Some(Tok::Op(Op::And)) => Connector::And,
                Some(Tok::Op(Op::Or)) => Connector::Or,
                _ => break,
            };
            i += 1;
            // A newline may follow `&&` / `||`.
            while matches!(toks.get(i), Some(Tok::Op(Op::Newline))) {
                i += 1;
            }
            let op = if c == Connector::And { "&&" } else { "||" };
            if !starts_command(toks.get(i)) {
                return Err(Error::Missing(op));
            }
            a.rest.push((c, pipeline(&toks, &mut i)?));
        }
        match toks.get(i) {
            None => {}
            Some(Tok::Op(Op::Semi | Op::Newline)) => i += 1,
            Some(Tok::Op(Op::Amp)) => {
                a.background = true;
                i += 1;
            }
            Some(Tok::Op(op)) => return Err(Error::Missing(op.text())),
            // `pipeline` stops only at an operator or the end.
            Some(Tok::Word(_)) => return Err(Error::Missing(";")),
        }
        list.push(a);
    }
    Ok(list)
}

fn starts_command(t: Option<&Tok>) -> bool {
    matches!(
        t,
        Some(Tok::Word(_) | Tok::Op(Op::Out | Op::Append | Op::In))
    )
}

fn pipeline(toks: &[Tok], i: &mut usize) -> Result<Pipeline, Error> {
    let mut p = Pipeline::default();
    loop {
        if !starts_command(toks.get(*i)) {
            return Err(Error::Missing("|"));
        }
        p.commands.push(command(toks, i)?);
        if p.commands.len() > PIPELINE_MAX {
            return Err(Error::PipelineTooLong);
        }
        if matches!(toks.get(*i), Some(Tok::Op(Op::Pipe))) {
            *i += 1;
        } else {
            return Ok(p);
        }
    }
}

fn command(toks: &[Tok], i: &mut usize) -> Result<Command, Error> {
    let mut c = Command::default();
    while let Some(t) = toks.get(*i) {
        match t {
            Tok::Word(w) => {
                match (c.words.is_empty(), assignment(w)) {
                    (true, Some(a)) => c.assigns.push(a),
                    _ => c.words.push(w.clone()),
                }
                *i += 1;
            }
            Tok::Op(op @ (Op::Out | Op::Append | Op::In)) => {
                let kind = match op {
                    Op::Out => RedirKind::Out,
                    Op::Append => RedirKind::Append,
                    _ => RedirKind::In,
                };
                match toks.get(*i + 1) {
                    Some(Tok::Word(w)) => c.redirs.push(Redir {
                        kind,
                        target: w.clone(),
                    }),
                    _ => return Err(Error::NoTarget(op.text())),
                }
                *i += 2;
            }
            Tok::Op(_) => break,
        }
    }
    Ok(c)
}
