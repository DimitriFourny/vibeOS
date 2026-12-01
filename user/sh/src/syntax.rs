//! The shell language: tokenizer and parser (pure: no I/O, no allocation beyond the result).
//!
//! ```text
//! list      := and_or { (';' | '&' | newline) and_or } [';' | '&']
//! and_or    := pipeline { ('&&' | '||') pipeline }
//! pipeline  := command { '|' command }                  (at most PIPELINE_MAX commands)
//! command   := { NAME=word } { word | redirection }    (at least one of them)
//! redirection := ('>' | '>>' | '<') word
//! word      := { plain | 'single' | "double" | \c | $NAME | ${NAME} | $? | param }
//! param     := $DIGIT | ${DIGITS} | $# | $@ | $*
//! ```
//!
//! * Quoting is the shell's historical one: `'...'` is literal, `"..."` groups and expands
//!   `$`, `\` takes the next character literally (outside single quotes).
//! * `#` at the start of a word starts a comment to the end of the line.
//! * `&` runs the and-or list before it in the background; newlines separate like `;`, and
//!   blank lines are fine.
//! * There is one output stream per program: `2>` is refused with an explanation rather than
//!   being read as the word `2` and a redirection.
//! * Positional parameters (the list is an input of expansion: `$0`, then the arguments):
//!   `$0`..`$9` (one digit: `$10` is `$1` then `0`), `${10}` and up, `$#` their count. Like a
//!   variable, `$1` is one word, never split nor a pattern, and vanishes unquoted when empty
//!   (or unset). `$@` (quoted or not) is the one expansion that makes several words: one per
//!   argument, exactly as given (empty ones too), text around it joining the first and the
//!   last; no arguments, no word (`"$@"` included). `$*` and `"$*"` are the arguments joined
//!   by single spaces, one word. Where one word is needed (`NAME=$@`, `> $@`), `$@` is `$*`.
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
    /// `$0`..`$9`, `${N}`: positional parameter `n` (`$0` is the script's name).
    Arg { n: usize, quoted: bool },
    /// `$#`.
    ArgCount,
    /// `$@`: one word per argument.
    Args,
    /// `$*`: the arguments joined by spaces.
    ArgsJoined { quoted: bool },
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

    /// Expands variables (`lookup`), `$?` (`status`) and the positional parameters
    /// (`params`: `$0` first) into one word: `$@` is joined like `$*` (assignments,
    /// redirections). Returns the text, the glob pattern (the text with quoted `*?[\`
    /// escaped by `\`) when an unquoted `*` or `?` occurs, and whether the word vanishes
    /// (nothing quoted and it expanded to nothing, like an unset `$X`).
    pub fn expand(
        &self,
        lookup: &mut dyn FnMut(&str) -> Option<String>,
        status: i32,
        params: &[String],
    ) -> Expanded {
        let mut out = Vec::new();
        self.expand_into(lookup, status, params, false, &mut out);
        out.pop().unwrap_or_default()
    }

    /// Like [`Word::expand`], but `$@` makes one word per argument: pushes zero or more
    /// words to `out` (vanishing ones included; the caller drops them).
    pub fn fields(
        &self,
        lookup: &mut dyn FnMut(&str) -> Option<String>,
        status: i32,
        params: &[String],
        out: &mut Vec<Expanded>,
    ) {
        self.expand_into(lookup, status, params, true, out);
    }

    // One copy for both (the binary stays small).
    #[inline(never)]
    fn expand_into(
        &self,
        lookup: &mut dyn FnMut(&str) -> Option<String>,
        status: i32,
        params: &[String],
        split: bool,
        out: &mut Vec<Expanded>,
    ) {
        let mut b = Builder::default();
        let args = params.get(1..).unwrap_or_default();
        for p in &self.parts {
            match p {
                Part::Lit { text, quoted } => b.lit(text, *quoted),
                Part::Var { name, quoted } => b.value(&lookup(name).unwrap_or_default(), *quoted),
                Part::Status => b.number(status as i64),
                Part::Arg { n, quoted } => {
                    b.value(params.get(*n).map_or("", String::as_str), *quoted);
                }
                Part::ArgCount => b.number(args.len() as i64),
                Part::Args if split => {
                    for (i, a) in args.iter().enumerate() {
                        if i > 0 {
                            out.push(core::mem::take(&mut b).finish());
                        }
                        // Present even when empty: "exactly as given".
                        b.value(a, true);
                    }
                }
                Part::Args => b.joined(args, false),
                Part::ArgsJoined { quoted } => b.joined(args, *quoted),
            }
        }
        out.push(b.finish());
    }
}

/// One word being expanded.
#[derive(Default)]
struct Builder {
    text: String,
    pattern: String,
    glob: bool,
    quoted: bool,
}

impl Builder {
    fn lit(&mut self, text: &str, quoted: bool) {
        self.quoted |= quoted;
        self.text.push_str(text);
        if quoted {
            escape_into(text, &mut self.pattern);
        } else {
            self.glob |= text.contains(['*', '?']);
            // `[` is not special here; escape it and `\` so the matcher does not read them
            // as syntax.
            for c in text.chars() {
                if matches!(c, '\\' | '[') {
                    self.pattern.push('\\');
                }
                self.pattern.push(c);
            }
        }
    }

    /// A value is never a pattern.
    fn value(&mut self, v: &str, quoted: bool) {
        self.quoted |= quoted;
        escape_into(v, &mut self.pattern);
        self.text.push_str(v);
    }

    fn number(&mut self, n: i64) {
        let start = self.text.len();
        let _ = fmt::Write::write_fmt(&mut self.text, format_args!("{n}"));
        self.pattern.push_str(&self.text[start..]);
    }

    fn joined(&mut self, args: &[String], quoted: bool) {
        self.quoted |= quoted;
        for (i, a) in args.iter().enumerate() {
            if i > 0 {
                self.value(" ", false);
            }
            self.value(a, false);
        }
    }

    fn finish(self) -> Expanded {
        Expanded {
            vanishes: !self.quoted && self.text.is_empty(),
            pattern: self.glob.then_some(self.pattern),
            text: self.text,
        }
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
                let start = w.parts.len();
                w.mark_quoted();
                loop {
                    match it.next() {
                        Some((_, '"')) => {
                            // `"$@"` alone in its quotes: with no arguments it makes no word,
                            // so the empty quoted text that marks the quotes goes.
                            if let [Part::Lit { text, .. }, Part::Args] = &w.parts[start..]
                                && text.is_empty()
                            {
                                w.parts.remove(start);
                            }
                            break;
                        }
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

/// After a `$`: `?`, `#`, `@`, `*`, a digit, `{NAME}`, `{DIGITS}`, `NAME`, or a literal `$`.
fn dollar(
    it: &mut core::iter::Peekable<core::str::CharIndices>,
    w: &mut Word,
    quoted: bool,
) -> Result<(), Error> {
    let Some(&(_, c)) = it.peek() else {
        w.push_char('$', quoted);
        return Ok(());
    };
    let special = match c {
        '?' => Some(Part::Status),
        '#' => Some(Part::ArgCount),
        '@' => Some(Part::Args),
        '*' => Some(Part::ArgsJoined { quoted }),
        // One digit: `$10` is `$1` then `0`.
        '0'..='9' => Some(Part::Arg {
            n: (c as u8 - b'0') as usize,
            quoted,
        }),
        _ => None,
    };
    if let Some(p) = special {
        it.next();
        w.parts.push(p);
        return Ok(());
    }
    match c {
        '{' => {
            it.next();
            let mut name = String::new();
            loop {
                match it.next() {
                    Some((_, '}')) => break,
                    Some((_, c)) if is_name(c) && name.len() < 256 => name.push(c),
                    _ => return Err(Error::BadSubstitution),
                }
            }
            if !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()) {
                // Past any real count: unset.
                let n = name.parse().unwrap_or(usize::MAX);
                w.parts.push(Part::Arg { n, quoted });
            } else if valid_name(&name) {
                w.parts.push(Part::Var { name, quoted });
            } else {
                return Err(Error::BadSubstitution);
            }
        }
        c if is_name_start(c) => {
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
